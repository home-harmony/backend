//! Ports of the Ledger Core context (RPITIT static dispatch).
//!
//! `AccountAccess` and `AccountAccessReader` are consumer-owned: they describe what the ledger
//! needs to know about accounts, expressed with `accounts` types (`ledger → accounts`).

use std::future::Future;

use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use uuid::Uuid;

pub use super::transaction::AmendedPair;

use super::{
    category::Category,
    transaction::{
        Transaction, TransactionIdempotencyPayload, derive_loan_payment_idempotency_key,
        derive_reversal_idempotency_key,
    },
    value_objects::{CategoryKind, TransactionKind},
};
use crate::accounts::value_objects::AccountKind;
use crate::errors::DomainError;
use crate::events::DomainEvent;
use crate::shared_kernel::{
    currency_code::CurrencyCode,
    ids::{AccountId, CategoryId, FamilyId, LoanPaymentId, MemberId, TransactionId},
    ports::Updated,
};

/// Read-only account metadata projection consumed by `ledger_service` when validating transactions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountAccess {
    pub account_id: AccountId,
    pub owner_member_id: MemberId,
    pub kind: AccountKind,
    pub currency: CurrencyCode,
    pub is_deleted: bool,
}

/// Facts about an existing transaction that decide whether it may be amended or deleted
/// (`LD-15`–`LD-17`, `LD-21`, `LD-25`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MutationTargetState {
    /// An active (`deleted_at IS NULL`) row has `amendment_of_id == target.id`.
    pub is_already_amended: bool,
    /// Accounts the target touches (source/destination), soft-deleted ones included.
    pub touched_accounts: Vec<AccountAccess>,
}

/// One row of a ledger listing plus the facts needed to compute caller capabilities (`LD-25`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedTransaction {
    pub transaction: Transaction,
    pub state: MutationTargetState,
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

/// An official rate `1 quote = rate base` with the date it is valid for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DatedRate {
    pub rate: Decimal,
    /// Official date of the rate (may be before the requested date; `FX-04`).
    pub rate_date: NaiveDate,
}

/// Read-only port for official exchange rates (`1 quote = rate base`), looked up by date with
/// the `FX-04` rule (direct, inverse, cross via MDL).
pub trait ExchangeRateReader: Send + Sync {
    /// Returns the rate converting `quote_currency` to `base_currency` valid on `on_date` (the
    /// latest official date on or before it), if any.
    fn find_rate(
        &self,
        base_currency: &CurrencyCode,
        quote_currency: &CurrencyCode,
        on_date: NaiveDate,
    ) -> impl Future<Output = Result<Option<DatedRate>, DomainError>> + Send;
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
    /// methods surface
    /// [`LedgerError::CannotModifySystemCategory`](super::LedgerError::CannotModifySystemCategory)
    /// (`409`) for system rows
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

/// Outcome of an idempotent [`TransactionRepository::reverse_loan_payment`] or
/// [`TransactionRepository::reverse_by_idempotency_key`] call (`LD-32`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReverseLoanPaymentOutcome {
    /// A standalone `Reversal` transaction was persisted.
    Created(Transaction),
    /// A standalone `Reversal` for `payment_id` already exists and is returned idempotently.
    Replayed(Transaction),
    /// The original `loan_payment` transaction has not been ledgerized yet (ack & wait for sweep).
    OriginalNotLedgerized,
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
    /// pagination and optional filters in `filter`. Each row carries its [`MutationTargetState`]
    /// so callers can project per-caller capabilities (`LD-25`).
    fn list_keyset(
        &self,
        family_id: FamilyId,
        filter: &TransactionListFilter,
    ) -> impl Future<Output = Result<Vec<ListedTransaction>, DomainError>> + Send;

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

    /// Atomically verifies idempotency, locks the target transaction (`FOR UPDATE`), the accounts
    /// the original touches and the corrected entry's accounts/category (`FOR KEY SHARE`),
    /// invokes `build(original, state, ctx)`, and inserts both the `Reversal` and `Corrected` rows
    /// inside an OCC-retried transaction.
    ///
    /// Returns [`LedgerError::TransactionNotFound`](super::LedgerError::TransactionNotFound) when
    /// `target_id` does not exist in `family_id`.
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
                &MutationTargetState,
                &RecordTransactionContext,
            ) -> Result<(AmendedPair, Vec<DomainEvent>), DomainError>
            + Send
            + Sync;

    /// Atomically locks the target transaction (`FOR UPDATE`) and the accounts it touches
    /// (`FOR KEY SHARE`, soft-deleted included), checks whether it has already been amended,
    /// invokes `op(&mut tx, &state)`, and persists `deleted_at` inside an OCC-retried transaction.
    ///
    /// Returns [`LedgerError::TransactionNotFound`](super::LedgerError::TransactionNotFound) when
    /// `target_id` does not exist in `family_id`.
    /// `op` may execute more than once on OCC retry, so it must be pure with respect to external
    /// state. Returning `Err` rolls back without retry.
    fn soft_delete<F>(
        &self,
        family_id: FamilyId,
        target_id: TransactionId,
        op: F,
    ) -> impl Future<Output = Result<Vec<DomainEvent>, DomainError>> + Send
    where
        F: Fn(&mut Transaction, &MutationTargetState) -> Result<Vec<DomainEvent>, DomainError>
            + Send
            + Sync;

    /// Atomically creates a standalone `Reversal` row for a reversed loan payment (`LD-31`, `LD-32`).
    fn reverse_loan_payment<F>(
        &self,
        family_id: FamilyId,
        payment_id: LoanPaymentId,
        build: F,
    ) -> impl Future<Output = Result<(ReverseLoanPaymentOutcome, Vec<DomainEvent>), DomainError>> + Send
    where
        F: Fn(&Transaction, bool) -> Result<(Transaction, Vec<DomainEvent>), DomainError>
            + Send
            + Sync,
    {
        self.reverse_by_idempotency_key(
            family_id,
            derive_loan_payment_idempotency_key(family_id, payment_id),
            derive_reversal_idempotency_key(family_id, payment_id.into_inner()),
            build,
        )
    }

    /// Atomically creates the standalone `Reversal` row keyed `reversal_key` for the row stored
    /// under `original_key` (loan payments `LD-32`, recurring payment records `LD-39`).
    ///
    /// Returns [`ReverseLoanPaymentOutcome::Replayed`] when a row with `reversal_key` already
    /// exists, and [`ReverseLoanPaymentOutcome::OriginalNotLedgerized`] when no row has
    /// `original_key`. Otherwise locks the original (`FOR UPDATE`), checks whether it has an
    /// active amendment, invokes `build(original, is_already_amended)` and inserts the result
    /// inside an OCC-retried transaction. `build` may execute more than once on OCC retry.
    fn reverse_by_idempotency_key<F>(
        &self,
        family_id: FamilyId,
        original_key: Uuid,
        reversal_key: Uuid,
        build: F,
    ) -> impl Future<Output = Result<(ReverseLoanPaymentOutcome, Vec<DomainEvent>), DomainError>> + Send
    where
        F: Fn(&Transaction, bool) -> Result<(Transaction, Vec<DomainEvent>), DomainError>
            + Send
            + Sync;
}
