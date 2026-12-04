//! Ports of the Payment Accounts context (RPITIT static dispatch).

use std::future::Future;

use chrono::{DateTime, Utc};

use super::{account_balance_snapshot::AccountBalanceSnapshot, payment_account::PaymentAccount};
use crate::errors::DomainError;
use crate::events::DomainEvent;
use crate::shared_kernel::{
    ids::{AccountId, FamilyId},
    ports::Updated,
    positive_money::PositiveMoney,
    year_month::YearMonth,
};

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

/// Read-only ledger movement projection consumed by `accounts_service` to derive balances and
/// rebuild snapshots. `created_at` / `deleted_at` drive the snapshot watermark (ADR-0006).
///
/// Owned by `accounts` (the shape this context requires); infrastructure fills it from the
/// ledger tables.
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

/// Inputs of [`derive_current_balance`](super::derive_current_balance), read in **one** read-only
/// transaction so the snapshot and the movements come from one consistent database snapshot
/// (`R10`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BalanceInputs {
    pub latest_snapshot: Option<AccountBalanceSnapshot>,
    /// Movements the watermark formula may need (ADR-0006): with no snapshot, every active row;
    /// otherwise rows dated after the snapshot month, plus rows created or deleted after `as_of`.
    pub movements: Vec<LedgerMovement>,
}

/// Which months a [`AccountSnapshotRepository::rebuild_forward`] call covers (ADR-0006, `D6`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebuildScope {
    /// Month-end close: create or rebuild `month`, then every later existing snapshot.
    CloseMonth(YearMonth),
    /// Event or sweep rebuild: rebuild existing snapshots from `max(month, earliest snapshot)`
    /// through the latest snapshot. Never creates months before the account's first snapshot.
    FromMonth(YearMonth),
}

/// Data handed to the `build` closure of [`AccountSnapshotRepository::rebuild_forward`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RebuildInputs {
    pub from_month: YearMonth,
    pub through_month: YearMonth,
    /// Every row touching the account dated `<= EOM(through_month)` that was visible at `as_of`
    /// (`created_at <= as_of AND (deleted_at IS NULL OR deleted_at > as_of)`).
    pub movements: Vec<LedgerMovement>,
    pub as_of: DateTime<Utc>,
}

/// An account whose latest snapshot no longer reflects the ledger (found by the nightly sweep).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaleSnapshotAccount {
    pub family_id: FamilyId,
    pub account_id: AccountId,
    /// Earliest business month among the rows the latest snapshot has not absorbed yet.
    pub from_month: YearMonth,
}

/// Persistence port for watermarked month-end [`AccountBalanceSnapshot`]s and the balance read
/// that depends on them (ADR-0006, SNAP-W).
pub trait AccountSnapshotRepository: Send + Sync {
    /// Reads the latest snapshot and the movements needed by the watermark formula in one
    /// read-only transaction (`R10`).
    fn read_balance_inputs(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
    ) -> impl Future<Output = Result<BalanceInputs, DomainError>> + Send;

    /// Lists snapshots for `account_id` ordered by `year_month DESC`, optionally keyset-paginated
    /// strictly before `before_month`, up to `fetch_limit` rows.
    fn list_for_account(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
        before_month: Option<YearMonth>,
        fetch_limit: u32,
    ) -> impl Future<Output = Result<Vec<AccountBalanceSnapshot>, DomainError>> + Send;

    /// Rebuilds snapshots from the full ledger inside one OCC-retried transaction (`D4`, `D6`):
    /// picks the months for `scope`, sets `as_of = now - WATERMARK_LAG`, reads the rows visible at
    /// `as_of`, calls `build`, and upserts every returned snapshot. Returns the **persisted** rows
    /// (existing ids kept, `R6`). Returns an empty `Vec` when `scope` selects no month.
    ///
    /// `build` may run more than once on OCC retry, so it must be pure.
    fn rebuild_forward<F>(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
        scope: RebuildScope,
        now: DateTime<Utc>,
        build: F,
    ) -> impl Future<Output = Result<Vec<AccountBalanceSnapshot>, DomainError>> + Send
    where
        F: Fn(&RebuildInputs) -> Result<Vec<AccountBalanceSnapshot>, DomainError> + Send + Sync;

    /// Nightly sweep: accounts whose latest snapshot has rows created or deleted after its
    /// `as_of` and dated on or before its month end (formula terms (b) and (c)).
    fn find_stale_accounts(
        &self,
        now: DateTime<Utc>,
    ) -> impl Future<Output = Result<Vec<StaleSnapshotAccount>, DomainError>> + Send;

    /// Month-end close: `(family_id, account_id)` of every active account in an active family.
    fn list_active_account_keys(
        &self,
    ) -> impl Future<Output = Result<Vec<(FamilyId, AccountId)>, DomainError>> + Send;
}
