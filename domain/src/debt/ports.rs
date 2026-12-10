//! Ports of the Debt Planner context (RPITIT static dispatch).

use std::future::Future;

use chrono::{DateTime, NaiveDate, Utc};
use uuid::Uuid;

use super::{
    loan::Loan,
    loan_kind::LoanKind,
    loan_payment::{LoanPayment, LoanPaymentIdempotencyPayload},
    value_objects::{LoanKindName, LoanName},
};
use crate::errors::DomainError;
use crate::events::DomainEvent;
use crate::ledger::AccountAccess;
use crate::shared_kernel::{
    currency_code::CurrencyCode,
    ids::{AccountId, FamilyId, LoanId, LoanKindId, LoanPaymentId, TransactionId},
    money::NonNegativeMoney,
    ports::Updated,
};

/// Read projection pairing a [`Loan`] aggregate with its joined [`LoanKindName`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoanWithKind {
    pub loan: Loan,
    pub loan_kind_name: LoanKindName,
}

/// Outcome of an idempotent [`LoanRepository::record_payment`] call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordLoanPaymentOutcome {
    /// A brand-new loan payment was persisted (`201 Created`).
    Created(LoanPayment),
    /// An existing payment matched `(family_id, idempotency_key)` and normalized payload (`200 OK`).
    Replayed(LoanPayment),
}

/// Keyset pagination filter for [`LoanRepository::list_payments_keyset`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LoanPaymentListFilter {
    pub cursor: Option<(NaiveDate, LoanPaymentId)>,
    pub fetch_limit: u32,
}

/// Unlinked [`LoanPayment`] paired with its parent [`LoanName`] for reconciliation sweeps (`LN-21`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingLedgerizationPayment {
    pub payment: LoanPayment,
    pub loan_name: LoanName,
}

/// Result of one bounded reconciliation-sweep claim (`LN-21`, `LN-31`, `LN-51`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LedgerSweepClaim<T> {
    /// Candidates to republish; their `ledger_attempts` was incremented and
    /// `last_republished_at` set to `now` before this claim returned.
    pub republish: Vec<T>,
    /// Payments that reached [`super::MAX_LEDGER_ATTEMPTS`] and were marked
    /// `ledger_failed_at = now` by this claim (not republished).
    pub newly_failed: Vec<LoanPaymentId>,
}

/// Persistence port for the [`Loan`] aggregate root (`debt_loans`).
pub trait LoanRepository: Send + Sync {
    /// Read-only lookup of a [`Loan`] in `family_id` with its joined `LoanKindName`
    /// (includes soft-deleted loans so handlers can surface `410 LOAN_DELETED`).
    fn find_by_id(
        &self,
        family_id: FamilyId,
        loan_id: LoanId,
    ) -> impl Future<Output = Result<Option<LoanWithKind>, DomainError>> + Send;

    /// Lists loans belonging to `family_id`, excluding soft-deleted rows unless `include_deleted`
    /// is `true`.
    fn list_for_family(
        &self,
        family_id: FamilyId,
        include_deleted: bool,
    ) -> impl Future<Output = Result<Vec<LoanWithKind>, DomainError>> + Send;

    /// Inserts a newly registered [`Loan`].
    fn insert_new(&self, loan: &Loan) -> impl Future<Output = Result<(), DomainError>> + Send;

    /// Atomic read -> mutate -> write of one [`Loan`] inside an OCC-retried transaction.
    fn update<T, F>(
        &self,
        family_id: FamilyId,
        loan_id: LoanId,
        op: F,
    ) -> impl Future<Output = Result<Updated<T>, DomainError>> + Send
    where
        T: Send,
        F: Fn(&mut Loan) -> Result<(T, Vec<DomainEvent>), DomainError> + Send + Sync;

    /// Atomically verifies idempotency, locks the [`Loan`] (`FOR UPDATE`) and payer account
    /// (`FOR KEY SHARE`), loads the latest **non-reversed** payment's `paid_date` (`LN-50`),
    /// invokes `op(&mut loan, &payer_account, latest_paid_date)`, updates the loan row, and
    /// inserts the child [`LoanPayment`] inside an OCC-retried transaction.
    fn record_payment<F>(
        &self,
        family_id: FamilyId,
        loan_id: LoanId,
        source_account_id: AccountId,
        idempotency_key: Uuid,
        expected: &LoanPaymentIdempotencyPayload,
        op: F,
    ) -> impl Future<Output = Result<(RecordLoanPaymentOutcome, Vec<DomainEvent>), DomainError>> + Send
    where
        F: Fn(
                &mut Loan,
                &AccountAccess,
                Option<NaiveDate>,
            ) -> Result<(LoanPayment, Vec<DomainEvent>), DomainError>
            + Send
            + Sync;

    /// Read-only keyset listing of payments for `loan_id` in `family_id`, ordered by
    /// `(paid_date DESC, id DESC)`.
    fn list_payments_keyset(
        &self,
        family_id: FamilyId,
        loan_id: LoanId,
        filter: &LoanPaymentListFilter,
    ) -> impl Future<Output = Result<Vec<LoanPayment>, DomainError>> + Send;

    /// Idempotently links a ledgerized [`TransactionId`] to `payment_id` when
    /// `linked_transaction_id IS NULL` (`LN-48`), resetting the ledger sync bookkeeping
    /// (`ledger_attempts = 0`, `last_republished_at = NULL`, `ledger_failed_at = NULL`, `LN-51`).
    fn link_payment_transaction(
        &self,
        family_id: FamilyId,
        payment_id: LoanPaymentId,
        transaction_id: TransactionId,
    ) -> impl Future<Output = Result<(), DomainError>> + Send;

    /// Bounded sweep claim of payments awaiting ledgerization (`linked_transaction_id IS NULL`,
    /// `ledger_failed_at IS NULL`, created at or before `created_before`; `LN-21`, `LN-51`).
    ///
    /// Marks up to `limit` candidates with `ledger_attempts >= MAX_LEDGER_ATTEMPTS` as failed
    /// (`ledger_failed_at = now`), then claims up to `limit` others ordered by
    /// `last_republished_at ASC NULLS FIRST, created_at, id`, incrementing `ledger_attempts` and
    /// setting `last_republished_at = now` (tenant-qualified updates).
    fn claim_pending_ledgerization(
        &self,
        now: DateTime<Utc>,
        created_before: DateTime<Utc>,
        limit: u32,
    ) -> impl Future<Output = Result<LedgerSweepClaim<PendingLedgerizationPayment>, DomainError>> + Send;

    /// Atomically locks the [`Loan`] (`FOR UPDATE`), target [`LoanPayment`], latest non-reversed
    /// payment ID (`ORDER BY created_at DESC, id DESC LIMIT 1`), and payer account (`FOR KEY SHARE`),
    /// invokes `op`, and persists the reversed payment and restored loan balance inside an OCC tx.
    fn reverse_payment<F>(
        &self,
        family_id: FamilyId,
        loan_id: LoanId,
        payment_id: LoanPaymentId,
        op: F,
    ) -> impl Future<Output = Result<(LoanPayment, Vec<DomainEvent>), DomainError>> + Send
    where
        F: Fn(
                &mut Loan,
                &mut LoanPayment,
                Option<LoanPaymentId>,
                &AccountAccess,
            ) -> Result<Vec<DomainEvent>, DomainError>
            + Send
            + Sync;

    /// Idempotently links a standalone reversal [`TransactionId`] to `payment_id` when
    /// `reversal_transaction_id IS NULL` (`LN-31`), resetting the ledger sync bookkeeping (`LN-51`).
    fn link_payment_reversal_transaction(
        &self,
        family_id: FamilyId,
        payment_id: LoanPaymentId,
        reversal_transaction_id: TransactionId,
    ) -> impl Future<Output = Result<(), DomainError>> + Send;

    /// Bounded sweep claim of reversed payments awaiting reversal ledgerization
    /// (`reversed_at <= reversed_before`, `linked_transaction_id IS NOT NULL`,
    /// `reversal_transaction_id IS NULL`, `ledger_failed_at IS NULL`; `LN-31`, `LN-51`), with
    /// the same failure marking, ordering and bookkeeping as
    /// [`Self::claim_pending_ledgerization`].
    fn claim_pending_reversal_ledgerization(
        &self,
        now: DateTime<Utc>,
        reversed_before: DateTime<Utc>,
        limit: u32,
    ) -> impl Future<Output = Result<LedgerSweepClaim<LoanPayment>, DomainError>> + Send;
}

/// Persistence port for the [`LoanKind`] entity (global system + family custom loan kinds).
pub trait LoanKindRepository: Send + Sync {
    /// Read-only load of a [`LoanKind`] visible to `family_id` (custom row for `family_id` or
    /// global system row where `family_id IS NULL`), including soft-deleted custom rows.
    fn find_visible_by_id(
        &self,
        family_id: FamilyId,
        loan_kind_id: LoanKindId,
    ) -> impl Future<Output = Result<Option<LoanKind>, DomainError>> + Send;

    /// Lists global system loan kinds and `family_id`'s custom loan kinds, excluding soft-deleted
    /// rows unless `include_deleted` is `true`.
    fn list_for_family(
        &self,
        family_id: FamilyId,
        include_deleted: bool,
    ) -> impl Future<Output = Result<Vec<LoanKind>, DomainError>> + Send;

    /// Inserts a newly created family-scoped custom [`LoanKind`].
    fn insert_new(
        &self,
        loan_kind: &LoanKind,
    ) -> impl Future<Output = Result<(), DomainError>> + Send;

    /// Atomic read -> mutate -> write of one [`LoanKind`] inside an OCC-retried transaction.
    ///
    /// Loads both custom (`family_id = $2`) and system (`family_id IS NULL`) rows so domain
    /// methods surface [`DomainError::CannotModifySystemLoanKind`] (`409`) for system rows
    /// and [`DomainError::LoanKindNotFound`] (`404`) when missing or owned by another family.
    fn update<T, F>(
        &self,
        family_id: FamilyId,
        loan_kind_id: LoanKindId,
        op: F,
    ) -> impl Future<Output = Result<Updated<T>, DomainError>> + Send
    where
        T: Send,
        F: Fn(&mut LoanKind) -> Result<(T, Vec<DomainEvent>), DomainError> + Send + Sync;
}

/// Consumer-owned read port summing recurring obligations linked to a loan (`ADR-0010`).
///
/// Used to compute `DebtServiceCost(loan) = monthly_payment + sum(linked obligations)`.
/// In Sprint 4 (`Recurring Payments` lands in Sprint 5), [`ZeroLinkedObligationsReader`]
/// returns `0` in the loan's currency.
pub trait LinkedObligationsReader: Send + Sync {
    /// Returns the monthly total of active recurring obligations linked to `loan_id`.
    fn sum_monthly_obligations(
        &self,
        family_id: FamilyId,
        loan_id: LoanId,
        currency: &CurrencyCode,
    ) -> impl Future<Output = Result<NonNegativeMoney, DomainError>> + Send;
}

/// Sprint 4 stub [`LinkedObligationsReader`] returning `0` until Recurring Payments ships in Sprint 5.
#[derive(Debug, Clone, Copy, Default)]
pub struct ZeroLinkedObligationsReader;

impl PendingLedgerizationPayment {
    /// Builds the `LoanPaymentRecorded` domain event needed by `ledger_events` to repair a missing
    /// or dropped ledgerization publish (`LN-21`).
    #[must_use]
    pub fn to_recorded_event(&self) -> DomainEvent {
        DomainEvent::LoanPaymentRecorded {
            family_id: self.payment.family_id(),
            loan_id: self.payment.loan_id(),
            loan_name: self.loan_name.clone(),
            payment_id: self.payment.id(),
            recorded_by: self.payment.recorded_by(),
            source_account_id: self.payment.source_account_id(),
            destination_account_id: None,
            paid_date: self.payment.paid_date(),
            amount: self.payment.amount().clone(),
            principal_portion: self.payment.principal_portion().clone(),
            interest_portion: self.payment.interest_portion().clone(),
            remaining_balance: self.payment.remaining_balance().clone(),
            occurred_at: self.payment.created_at(),
        }
    }
}

impl LinkedObligationsReader for ZeroLinkedObligationsReader {
    async fn sum_monthly_obligations(
        &self,
        _family_id: FamilyId,
        _loan_id: LoanId,
        currency: &CurrencyCode,
    ) -> Result<NonNegativeMoney, DomainError> {
        Ok(NonNegativeMoney::zero(currency.clone()))
    }
}
