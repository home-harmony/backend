//! Ports owned by the Recurring Payments context (RPITIT static dispatch).

use std::future::Future;

use chrono::{DateTime, Utc};
use uuid::Uuid;

use super::{
    record::{RecordIdempotencyPayload, RecurringPaymentRecord},
    recurring_payment::RecurringPayment,
    value_objects::RecurringName,
};
use crate::errors::DomainError;
use crate::events::DomainEvent;
use crate::ledger::{AccountAccess, Category};
use crate::shared_kernel::{
    CurrencyCode, FamilyId, LoanId, RecurringPaymentId, RecurringPaymentRecordId, TransactionId,
    ports::Updated,
};

/// Loan status as `recurring` sees it for an insurance link (`RC-18`). `recurring`'s own enum,
/// so the context never imports `debt::LoanStatus`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkedLoanStatus {
    /// The loan is being repaid.
    Active,
    /// Repayment is paused; the insurance still runs.
    Paused,
    /// The loan is paid off; it can no longer take an insurance link.
    PaidOff,
}

/// The loan passed to `register_at` / `update_at` when `linked_loan_id` is set (`RC-17..21`).
/// Never `domain::debt::Loan`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedLoanView {
    /// The loan's id.
    pub loan_id: LoanId,
    /// The family that owns the loan.
    pub family_id: FamilyId,
    /// The loan's currency; the insurance must use the same one.
    pub currency: CurrencyCode,
    /// The loan's status.
    pub status: LinkedLoanStatus,
    /// `true` when the loan is soft-deleted.
    pub is_deleted: bool,
}

/// Read port for the insurance link (ADR-0023 amendment 2026-12-14), implemented in
/// `infrastructure` over `debt_loans`. Real implementation lands in Sprint 6 B2.
pub trait LoanLinkReader: Send + Sync {
    /// The loan `loan_id` of `family_id`, or `None` when no loan has that id in the family.
    fn linked_loan(
        &self,
        family_id: FamilyId,
        loan_id: LoanId,
    ) -> impl Future<Output = Result<Option<LinkedLoanView>, DomainError>> + Send;
}

/// Filter of `GET /recurring` (`RC-15`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecurringListFilter {
    /// `true` adds inactive items; soft-deleted items are never listed.
    pub include_inactive: bool,
    /// Only items linked to this loan (another family's loan simply matches nothing).
    pub linked_loan_id: Option<LoanId>,
}

/// Whether `record_payment` stored a new record or found an exact replay (`RC-27`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordPaymentOutcome {
    Created(RecurringPaymentRecord),
    Replayed(RecurringPaymentRecord),
}

/// Keyset page request of `GET /recurring/{id}/records`, newest first by id (`RC-31`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecordListFilter {
    /// Return records with `id < cursor`.
    pub cursor: Option<RecurringPaymentRecordId>,
    /// Rows to fetch (the page size plus one to detect `has_more`).
    pub fetch_limit: u32,
}

/// A record that still needs its `expense` row, with the item's current name for the event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingRecordLedgerization {
    pub record: RecurringPaymentRecord,
    pub recurring_payment_name: RecurringName,
}

/// What one sweep run claimed (`RC-34`). Each republished record had `ledger_attempts += 1`,
/// `last_republished_at = now`; `newly_failed` got `ledger_failed_at = now`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RecordSweepClaim {
    /// Unlinked records (reversed ones included): republish `RecurringPaymentRecorded`.
    pub recorded: Vec<PendingRecordLedgerization>,
    /// Linked, reversed records without a reversal row: republish `RecurringPaymentRecordReversed`.
    pub reversed: Vec<RecurringPaymentRecord>,
    /// Records that reached `MAX_LEDGER_ATTEMPTS` in this run.
    pub newly_failed: Vec<RecurringPaymentRecordId>,
}

/// Persistence of recurring items and their records (`RC-14`, `RC-15`, `RC-22..34`).
pub trait RecurringPaymentRepository: Send + Sync {
    /// The item `id` of `family_id`, soft-deleted included; `None` for another family's item.
    fn find_by_id(
        &self,
        family_id: FamilyId,
        id: RecurringPaymentId,
    ) -> impl Future<Output = Result<Option<RecurringPayment>, DomainError>> + Send;

    /// Non-deleted items ordered by `next_due_date ASC NULLS LAST, name, id` (`RC-15`).
    fn list_for_family(
        &self,
        family_id: FamilyId,
        filter: RecurringListFilter,
    ) -> impl Future<Output = Result<Vec<RecurringPayment>, DomainError>> + Send;

    /// Stores a newly registered item.
    fn insert_new(
        &self,
        item: &RecurringPayment,
    ) -> impl Future<Output = Result<(), DomainError>> + Send;

    /// Loads the item (soft-deleted included) in a write transaction, applies `op` and saves it.
    /// `RecurringPaymentNotFound` when the family has no such item.
    fn update<T, F>(
        &self,
        family_id: FamilyId,
        id: RecurringPaymentId,
        op: F,
    ) -> impl Future<Output = Result<Updated<T>, DomainError>> + Send
    where
        T: Send,
        F: Fn(&mut RecurringPayment) -> Result<(T, Vec<DomainEvent>), DomainError> + Send + Sync;

    /// Records a payment in one write transaction: a stored record under
    /// `(family_id, idempotency_key)` is returned as `Replayed` after
    /// [`RecurringPaymentRecord::verify_idempotent_replay`] against `expected` (no `op`, no
    /// event); otherwise `op` gets the item and its payment account and category (soft-deleted
    /// included) and its record is inserted with the updated item.
    fn record_payment<F>(
        &self,
        family_id: FamilyId,
        id: RecurringPaymentId,
        idempotency_key: Uuid,
        expected: &RecordIdempotencyPayload,
        op: F,
    ) -> impl Future<Output = Result<(RecordPaymentOutcome, Vec<DomainEvent>), DomainError>> + Send
    where
        F: Fn(
                &mut RecurringPayment,
                &AccountAccess,
                &Category,
            ) -> Result<(RecurringPaymentRecord, Vec<DomainEvent>), DomainError>
            + Send
            + Sync;

    /// Reverses a record in one write transaction: `op` gets the item, the record, the id of the
    /// item's latest non-reversed record and the record's payment account. A `record_id` of
    /// another item is `RecurringPaymentNotFound` (`RC-29`).
    fn reverse_record<F>(
        &self,
        family_id: FamilyId,
        id: RecurringPaymentId,
        record_id: RecurringPaymentRecordId,
        op: F,
    ) -> impl Future<Output = Result<(RecurringPaymentRecord, Vec<DomainEvent>), DomainError>> + Send
    where
        F: Fn(
                &mut RecurringPayment,
                &mut RecurringPaymentRecord,
                Option<RecurringPaymentRecordId>,
                &AccountAccess,
            ) -> Result<Vec<DomainEvent>, DomainError>
            + Send
            + Sync;

    /// Records of one item, newest first (`RC-31`).
    fn list_records_keyset(
        &self,
        family_id: FamilyId,
        id: RecurringPaymentId,
        filter: RecordListFilter,
    ) -> impl Future<Output = Result<Vec<RecurringPaymentRecord>, DomainError>> + Send;

    /// Stores the `expense` row id once; later calls leave it unchanged. The first store resets
    /// the sweep bookkeeping (`RC-33`).
    fn link_record_transaction(
        &self,
        family_id: FamilyId,
        record_id: RecurringPaymentRecordId,
        transaction_id: TransactionId,
    ) -> impl Future<Output = Result<(), DomainError>> + Send;

    /// Stores the `Reversal` row id once, as [`Self::link_record_transaction`] (`RC-33`).
    fn link_record_reversal_transaction(
        &self,
        family_id: FamilyId,
        record_id: RecurringPaymentRecordId,
        reversal_transaction_id: TransactionId,
    ) -> impl Future<Output = Result<(), DomainError>> + Send;

    /// Claims records the sweep must republish (`RC-34`): created or reversed before
    /// `older_than`, not failed, ordered by `last_republished_at ASC NULLS FIRST, created_at, id`,
    /// at most `limit`; records at `MAX_LEDGER_ATTEMPTS` are marked failed instead.
    fn claim_pending_ledgerization(
        &self,
        now: DateTime<Utc>,
        older_than: DateTime<Utc>,
        limit: u32,
    ) -> impl Future<Output = Result<RecordSweepClaim, DomainError>> + Send;
}
