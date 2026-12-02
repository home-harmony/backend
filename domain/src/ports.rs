//! Pure domain repository and event-publishing ports (RPITIT static dispatch).

use std::future::Future;

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use uuid::Uuid;

pub use crate::entities::AmendedPair;

use crate::entities::{
    AccountBalanceSnapshot, Category, Family, PaymentAccount, Transaction,
    TransactionIdempotencyPayload,
};
use crate::errors::DomainError;
use crate::events::DomainEvent;
use crate::value_objects::{
    AccountId, AccountKind, CategoryId, CategoryKind, CurrencyCode, FamilyId, FamilyName,
    InviteTokenId, MemberDisplayName, MemberId, Permission, PositiveMoney, Role, TransactionId,
    TransactionKind, UserId, YearMonth,
};

/// Resolved active membership permissions for an authenticated caller in a family.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberAccess {
    pub member_id: MemberId,
    pub role: Role,
    pub permissions: Vec<Permission>,
}

/// Summary of a family workspace in a [`UserFamilySummary`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FamilySummary {
    pub id: FamilyId,
    pub name: FamilyName,
    pub home_currency: CurrencyCode,
}

/// Summary of the caller's active membership in a [`UserFamilySummary`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberSummary {
    pub member_id: MemberId,
    pub role: Role,
    pub permissions: Vec<Permission>,
    pub display_name: MemberDisplayName,
}

/// Summary row returned when listing all active families a user belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserFamilySummary {
    pub family: FamilySummary,
    pub membership: MemberSummary,
}

/// Read-only port resolving active (`deleted_at IS NULL`) membership for a family.
pub trait MembershipReader: Send + Sync {
    /// Looks up the caller's active role and permissions within `family_id`.
    fn find_active_membership(
        &self,
        family_id: FamilyId,
        user_id: UserId,
    ) -> impl Future<Output = Result<Option<MemberAccess>, DomainError>> + Send;

    /// Returns `true` if `member_id` is an active (`deleted_at IS NULL`) member of `family_id`.
    fn is_active_member(
        &self,
        family_id: FamilyId,
        member_id: MemberId,
    ) -> impl Future<Output = Result<bool, DomainError>> + Send;
}

/// Which invite tokens an atomic [`FamilyRepository::update`] loads into the aggregate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenScope {
    /// No invite tokens are loaded (newly created tokens are still persisted).
    None,
    /// Only the given token (scoped to the family) is loaded, if it exists.
    One(InviteTokenId),
}

/// Result of a committed [`FamilyRepository::update`]: the closure's value plus its events.
#[derive(Debug, Clone, PartialEq)]
pub struct Updated<T> {
    pub value: T,
    pub events: Vec<DomainEvent>,
}

/// Persistence port for the [`Family`] aggregate root.
pub trait FamilyRepository: Send + Sync {
    /// Read-only load of a `Family` aggregate (including `deleted_at` and all
    /// active/soft-deleted members, but **no invite tokens**) by `family_id`.
    ///
    /// Returns `Ok(None)` only when no `family_families` row exists (`DomainError::FamilyNotFound`),
    /// allowing aggregate methods to surface `DomainError::FamilyDeleted` (`410 Gone`) when
    /// `deleted_at` is set and reactivate soft-deleted members (`FM-16`).
    fn find_by_id(
        &self,
        family_id: FamilyId,
    ) -> impl Future<Output = Result<Option<Family>, DomainError>> + Send;

    /// Lists all active (`deleted_at IS NULL`) family workspaces where `user_id` holds an active membership.
    fn list_for_user(
        &self,
        user_id: UserId,
    ) -> impl Future<Output = Result<Vec<UserFamilySummary>, DomainError>> + Send;

    /// Inserts a brand-new aggregate (family, members, tokens) in one transaction.
    /// Insert-only: never upserts, never overwrites an existing family.
    fn insert_new(&self, family: &Family) -> impl Future<Output = Result<(), DomainError>> + Send;

    /// Atomic read → mutate → write of one family.
    ///
    /// Locks the family, loads it (tokens per `scope`), runs `op`, and persists only the
    /// rows `op` changed, all inside one transaction. `op` may run more than once (OCC
    /// retry re-reads and re-runs it), so it must be pure with respect to anything
    /// outside `&mut Family`. A returned `Err` rolls back and is never retried. Events in
    /// the result come from the committed attempt only.
    ///
    /// Returns `DomainError::FamilyNotFound` when the family row does not exist.
    fn update<T, F>(
        &self,
        family_id: FamilyId,
        scope: TokenScope,
        op: F,
    ) -> impl Future<Output = Result<Updated<T>, DomainError>> + Send
    where
        T: Send,
        F: Fn(&mut Family) -> Result<(T, Vec<DomainEvent>), DomainError> + Send + Sync;
}

/// Persistence port for the [`PaymentAccount`] aggregate root.
pub trait PaymentAccountRepository: Send + Sync {
    /// Read-only load of a [`PaymentAccount`] (including soft-deleted rows so callers can
    /// distinguish `404 AccountNotFound` from `410 AccountDeleted`) scoped to `family_id`.
    fn find_by_id(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
    ) -> impl Future<Output = Result<Option<PaymentAccount>, DomainError>> + Send;

    /// Lists accounts belonging to `family_id`, filtering out soft-deleted rows unless
    /// `include_deleted` is `true`.
    fn list_for_family(
        &self,
        family_id: FamilyId,
        include_deleted: bool,
    ) -> impl Future<Output = Result<Vec<PaymentAccount>, DomainError>> + Send;

    /// Inserts a newly registered [`PaymentAccount`] after verifying active owner membership.
    fn insert_new(
        &self,
        account: &PaymentAccount,
    ) -> impl Future<Output = Result<(), DomainError>> + Send;

    /// Atomic read -> mutate -> write of one [`PaymentAccount`] inside an OCC-retried transaction.
    ///
    /// Returns [`DomainError::AccountNotFound`] when no matching row exists in `family_id`.
    fn update<T, F>(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
        op: F,
    ) -> impl Future<Output = Result<Updated<T>, DomainError>> + Send
    where
        T: Send,
        F: Fn(&mut PaymentAccount) -> Result<(T, Vec<DomainEvent>), DomainError> + Send + Sync;
}

/// Controls which months [`AccountSnapshotRepository::rebuild_forward`] targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebuildScope {
    /// Rebuild existing snapshots `>= from_month` only (no-op if none exist).
    ExistingOnly,
    /// Rebuild existing snapshots `>= from_month` and also create/update `from_month` itself.
    CloseMonth,
}

/// Persistence port for watermarked month-end [`AccountBalanceSnapshot`] projections.
pub trait AccountSnapshotRepository: Send + Sync {
    /// Returns the most recent snapshot for `account_id` in `family_id`, if any.
    fn find_latest(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
    ) -> impl Future<Output = Result<Option<AccountBalanceSnapshot>, DomainError>> + Send;

    /// Returns the most recent snapshot strictly before `before_month`
    /// (`year_month < before_month`), if any.
    fn find_latest_before(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
        before_month: YearMonth,
    ) -> impl Future<Output = Result<Option<AccountBalanceSnapshot>, DomainError>> + Send;

    /// Lists snapshots for `account_id` ordered by `year_month DESC`, optionally keyset-paginated
    /// strictly before `before_month`, up to `fetch_limit` rows.
    fn list_for_account(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
        before_month: Option<YearMonth>,
        fetch_limit: u32,
    ) -> impl Future<Output = Result<Vec<AccountBalanceSnapshot>, DomainError>> + Send;

    /// Persists a month-end [`AccountBalanceSnapshot`] idempotently (upserting on
    /// `(account_id, year_month)`), returning the persisted row with its stored `id`.
    fn upsert(
        &self,
        snapshot: &AccountBalanceSnapshot,
    ) -> impl Future<Output = Result<AccountBalanceSnapshot, DomainError>> + Send;

    /// Rebuilds snapshots forward in one OCC-retried transaction from the full ledger visible at
    /// `as_of = now - WATERMARK_LAG`, returning the persisted snapshots in chronological order.
    fn rebuild_forward<F>(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
        from_month: YearMonth,
        scope: RebuildScope,
        now: DateTime<Utc>,
        build: F,
    ) -> impl Future<Output = Result<Vec<AccountBalanceSnapshot>, DomainError>> + Send
    where
        F: Fn(
                &PaymentAccount,
                YearMonth,
                YearMonth,
                &[LedgerMovement],
                DateTime<Utc>,
                DateTime<Utc>,
            ) -> Result<(Vec<AccountBalanceSnapshot>, Vec<DomainEvent>), DomainError>
            + Send
            + Sync;
}

/// Outbound port for publishing committed [`DomainEvent`]s to EventBridge (ADR-0017).
pub trait EventPublisher: Send + Sync {
    /// Publishes a batch of domain events after database persistence commits.
    fn publish(
        &self,
        events: &[DomainEvent],
    ) -> impl Future<Output = Result<(), DomainError>> + Send;
}

/// Read-only account metadata projection consumed by `ledger_service` when validating transactions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountAccess {
    pub account_id: AccountId,
    pub owner_member_id: MemberId,
    pub kind: AccountKind,
    pub currency: CurrencyCode,
    pub is_deleted: bool,
}

/// Read-only ledger movement projection consumed by balance derivation and snapshot computation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerMovement {
    pub occurred_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub deleted_at: Option<DateTime<Utc>>,
    pub source_account_id: Option<AccountId>,
    pub destination_account_id: Option<AccountId>,
    pub amount: PositiveMoney,
    pub destination_amount: Option<PositiveMoney>,
}

/// Consistent single-transaction read of an account's latest snapshot and adjustment movements.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BalanceInputs {
    pub latest_snapshot: Option<AccountBalanceSnapshot>,
    pub movements: Vec<LedgerMovement>,
}

/// Account whose latest snapshot has unabsorbed rows under watermark terms (b) or (c).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleSnapshotAccount {
    pub family_id: FamilyId,
    pub account_id: AccountId,
    pub earliest_affected_occurred_at: DateTime<Utc>,
}

/// Active account target returned for scheduled month-end snapshot close.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveAccountTarget {
    pub family_id: FamilyId,
    pub account_id: AccountId,
}

/// Read-only port verifying account existence, ownership, kind, currency, and soft-delete state.
pub trait AccountAccessReader: Send + Sync {
    /// Looks up account metadata within `family_id`.
    fn find_account_access(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
    ) -> impl Future<Output = Result<Option<AccountAccess>, DomainError>> + Send;
}

/// Read-only port fetching the latest snapshot and movements in one consistent `BEGIN READ ONLY` tx.
pub trait AccountBalanceReader: Send + Sync {
    /// Reads the latest snapshot and all movements needed by the watermark balance formula (`R10`).
    fn read_balance_inputs(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
    ) -> impl Future<Output = Result<BalanceInputs, DomainError>> + Send;
}

/// Read-only port supporting `snapshot_worker` nightly sweep and month-end close schedules.
pub trait SnapshotMaintenanceReader: Send + Sync {
    /// Finds accounts whose latest snapshot has non-empty watermark terms (b) or (c).
    fn find_stale_snapshot_accounts(
        &self,
    ) -> impl Future<Output = Result<Vec<StaleSnapshotAccount>, DomainError>> + Send;

    /// Lists every active account in every active family for scheduled month-end close.
    fn list_active_accounts_for_close(
        &self,
    ) -> impl Future<Output = Result<Vec<ActiveAccountTarget>, DomainError>> + Send;
}

/// Read-only port listing ledger movements affecting an account.
pub trait AccountLedgerDeltaReader: Send + Sync {
    /// Returns active movements referencing `account_id` where
    /// `occurred_at > after_exclusive` (if `Some`) and `occurred_at <= through_inclusive` (if `Some`).
    fn list_active_movements_after(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
        after_exclusive: Option<DateTime<Utc>>,
        through_inclusive: Option<DateTime<Utc>>,
    ) -> impl Future<Output = Result<Vec<LedgerMovement>, DomainError>> + Send;

    /// Returns movements referencing `account_id` with `occurred_at <= through_inclusive` that are
    /// visible at watermark `as_of` (`created_at <= as_of AND (deleted_at IS NULL OR deleted_at > as_of)`).
    fn list_movements_visible_at(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
        through_inclusive: DateTime<Utc>,
        as_of: DateTime<Utc>,
    ) -> impl Future<Output = Result<Vec<LedgerMovement>, DomainError>> + Send;
}

/// Read-only port fetching the latest daily exchange rate (`1 quote = rate base`).
pub trait ExchangeRateReader: Send + Sync {
    /// Returns the latest rate converting `quote_currency` to `base_currency`, if available.
    fn find_latest_rate(
        &self,
        base_currency: &CurrencyCode,
        quote_currency: &CurrencyCode,
    ) -> impl Future<Output = Result<Option<Decimal>, DomainError>> + Send;
}

/// Read-only port resolving a family workspace's `HomeDisplayCurrency`.
pub trait FamilyCurrencyReader: Send + Sync {
    /// Returns the active family's `home_currency` (`None` if missing).
    fn find_home_currency(
        &self,
        family_id: FamilyId,
    ) -> impl Future<Output = Result<Option<CurrencyCode>, DomainError>> + Send;
}

/// Persistence port for the [`Category`] aggregate root (global system + family custom categories).
pub trait CategoryRepository: Send + Sync {
    /// Read-only load of a [`Category`] visible to `family_id` (custom row for `family_id` or
    /// global system row where `family_id IS NULL`), including soft-deleted custom rows.
    fn find_visible_by_id(
        &self,
        family_id: FamilyId,
        category_id: CategoryId,
    ) -> impl Future<Output = Result<Option<Category>, DomainError>> + Send;

    /// Lists global system categories and `family_id`'s custom categories, optionally filtered by
    /// `kind`, excluding soft-deleted rows unless `include_deleted` is `true`.
    fn list_for_family(
        &self,
        family_id: FamilyId,
        kind: Option<CategoryKind>,
        include_deleted: bool,
    ) -> impl Future<Output = Result<Vec<Category>, DomainError>> + Send;

    /// Inserts a newly created family-scoped custom [`Category`].
    fn insert_new(
        &self,
        category: &Category,
    ) -> impl Future<Output = Result<(), DomainError>> + Send;

    /// Atomic read -> mutate -> write of one [`Category`] inside an OCC-retried transaction.
    ///
    /// Loads both custom (`family_id = $2`) and system (`family_id IS NULL`) rows so domain
    /// methods surface [`DomainError::CannotModifySystemCategory`] (`409`) for system rows
    /// and [`DomainError::CategoryNotFound`] (`404`) when missing or owned by another family.
    fn update<T, F>(
        &self,
        family_id: FamilyId,
        category_id: CategoryId,
        op: F,
    ) -> impl Future<Output = Result<Updated<T>, DomainError>> + Send
    where
        T: Send,
        F: Fn(&mut Category) -> Result<(T, Vec<DomainEvent>), DomainError> + Send + Sync;
}

/// Verified account and category snapshot loaded inside [`TransactionRepository::record`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordTransactionContext {
    pub source_account: Option<AccountAccess>,
    pub destination_account: Option<AccountAccess>,
    pub category: Option<Category>,
}

/// Outcome of an idempotent [`TransactionRepository::record`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordOutcome {
    /// A brand-new transaction was persisted (`201 Created`).
    Created(Transaction),
    /// An existing transaction matched `(family_id, idempotency_key)` and normalized payload (`200 OK`).
    Replayed(Transaction),
}

/// Outcome of an idempotent [`TransactionRepository::amend`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AmendOutcome {
    /// A brand-new `Reversal` + `Corrected` pair was persisted (`201 Created`).
    Created(AmendedPair),
    /// An existing amendment pair matched `(family_id, idempotency_key)` and normalized payload (`200 OK`).
    Replayed(AmendedPair),
}

/// Filter and keyset pagination parameters for [`TransactionRepository::list_keyset`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TransactionListFilter {
    pub cursor: Option<(DateTime<Utc>, TransactionId)>,
    pub fetch_limit: u32,
    pub category_id: Option<CategoryId>,
    pub account_id: Option<AccountId>,
    pub kind: Option<TransactionKind>,
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
    pub include_audit: bool,
    pub scoped_to_member_id: Option<MemberId>,
}

/// Persistence port for the immutable [`Transaction`] aggregate root.
pub trait TransactionRepository: Send + Sync {
    /// Read-only load of a [`Transaction`] scoped to `family_id`.
    fn find_by_id(
        &self,
        family_id: FamilyId,
        transaction_id: TransactionId,
    ) -> impl Future<Output = Result<Option<Transaction>, DomainError>> + Send;

    /// Lists transactions in `family_id` ordered by `(occurred_at DESC, id DESC)` using keyset
    /// pagination and optional filters in `filter`.
    fn list_keyset(
        &self,
        family_id: FamilyId,
        filter: &TransactionListFilter,
    ) -> impl Future<Output = Result<Vec<Transaction>, DomainError>> + Send;

    /// Atomically verifies idempotency, locks and loads referenced accounts/category, invokes
    /// `build`, and inserts the new [`Transaction`] inside an OCC-retried transaction.
    ///
    /// `build` may execute more than once on OCC retry, so it must be pure with respect to
    /// external state. Returning `Err` rolls back without retry.
    #[allow(clippy::too_many_arguments)]
    fn record<F>(
        &self,
        family_id: FamilyId,
        idempotency_key: Uuid,
        expected: &TransactionIdempotencyPayload,
        source_account_id: Option<AccountId>,
        destination_account_id: Option<AccountId>,
        category_id: Option<CategoryId>,
        build: F,
    ) -> impl Future<Output = Result<(RecordOutcome, Vec<DomainEvent>), DomainError>> + Send
    where
        F: Fn(&RecordTransactionContext) -> Result<(Transaction, Vec<DomainEvent>), DomainError>
            + Send
            + Sync;

    /// Atomically verifies idempotency, locks the target transaction (`FOR UPDATE`), original
    /// accounts, and corrected accounts/category (`FOR KEY SHARE`), invokes `build`, and inserts
    /// both the `Reversal` and `Corrected` rows inside an OCC-retried transaction.
    ///
    /// Returns [`DomainError::TransactionNotFound`] when `target_id` does not exist in `family_id`.
    /// `build` may execute more than once on OCC retry, so it must be pure with respect to
    /// external state. Returning `Err` rolls back without retry.
    #[allow(clippy::too_many_arguments)]
    fn amend<F>(
        &self,
        family_id: FamilyId,
        target_id: TransactionId,
        idempotency_key: Uuid,
        expected: &TransactionIdempotencyPayload,
        source_account_id: Option<AccountId>,
        destination_account_id: Option<AccountId>,
        category_id: Option<CategoryId>,
        build: F,
    ) -> impl Future<Output = Result<(AmendOutcome, Vec<DomainEvent>), DomainError>> + Send
    where
        F: Fn(
                &Transaction,
                bool,
                &[AccountAccess],
                &RecordTransactionContext,
            ) -> Result<(AmendedPair, Vec<DomainEvent>), DomainError>
            + Send
            + Sync;

    /// Atomically locks the target transaction (`FOR UPDATE`) and its touched accounts
    /// (`FOR KEY SHARE`), checks whether it has already been amended, invokes
    /// `op(&mut tx, is_already_amended, &original_accounts)`, and persists `deleted_at` inside an
    /// OCC-retried transaction.
    ///
    /// Returns [`DomainError::TransactionNotFound`] when `target_id` does not exist in `family_id`.
    /// `op` may execute more than once on OCC retry, so it must be pure with respect to external
    /// state. Returning `Err` rolls back without retry.
    fn soft_delete<F>(
        &self,
        family_id: FamilyId,
        target_id: TransactionId,
        op: F,
    ) -> impl Future<Output = Result<Vec<DomainEvent>, DomainError>> + Send
    where
        F: Fn(&mut Transaction, bool, &[AccountAccess]) -> Result<Vec<DomainEvent>, DomainError>
            + Send
            + Sync;
}
