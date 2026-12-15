//! Ports of the Debt Planner context (RPITIT static dispatch).

use std::collections::HashMap;
use std::future::Future;

use chrono::{DateTime, NaiveDate, Utc};
use uuid::Uuid;

use super::{
    loan::{LinkedCard, Loan},
    loan_kind::LoanKind,
    loan_payment::{LoanPayment, LoanPaymentIdempotencyPayload},
    repayment::Strategy,
    repayment_plan::RepaymentPlan,
    value_objects::{LoanKindName, LoanName},
};
use crate::errors::DomainError;
use crate::events::DomainEvent;
use crate::ledger::AccountAccess;
use crate::shared_kernel::{
    ids::{AccountId, FamilyId, LoanId, LoanKindId, LoanPaymentId, TransactionId},
    money::{NonNegativeMoney, SignedMoney},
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

    /// Registers a loan linked to `account_id` in one OCC-retried transaction (`LN-57`): locks
    /// the card's `payment_accounts` row (`FOR UPDATE`, [`DomainError::AccountNotFound`] if it
    /// is not in `family_id`), calls `op(&card)`, then fails with
    /// [`DebtError::AccountAlreadyLinked`](super::DebtError::AccountAlreadyLinked) if another
    /// non-deleted loan links the card (`LN-23`), else inserts the loan.
    fn register_linked<F>(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
        op: F,
    ) -> impl Future<Output = Result<(Loan, Vec<DomainEvent>), DomainError>> + Send
    where
        F: Fn(&AccountAccess) -> Result<(Loan, Vec<DomainEvent>), DomainError> + Send + Sync;

    /// Links `loan_id` to `account_id` in one OCC-retried transaction (`LN-22`, `LN-23`): locks
    /// the card row (`FOR UPDATE`) and the loan row, calls `op(&mut loan, &card)`, then fails
    /// with [`DebtError::AccountAlreadyLinked`](super::DebtError::AccountAlreadyLinked) if
    /// another non-deleted loan links the card, else writes the loan. Returns the updated loan.
    fn link_account<F>(
        &self,
        family_id: FamilyId,
        loan_id: LoanId,
        account_id: AccountId,
        op: F,
    ) -> impl Future<Output = Result<Updated<Loan>, DomainError>> + Send
    where
        F: Fn(&mut Loan, &AccountAccess) -> Result<Vec<DomainEvent>, DomainError> + Send + Sync;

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
    /// invokes `op(&mut loan, &payer_account, linked_card, latest_paid_date)`, updates the loan
    /// row, and inserts the child [`LoanPayment`] inside an OCC-retried transaction.
    ///
    /// `linked_card` is `Some` when the loan is linked (`LN-26`): the card row is locked
    /// `FOR KEY SHARE` and its ledger-derived balance is read in the same transaction.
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
                Option<&LinkedCard>,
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
    /// methods surface
    /// [`DebtError::CannotModifySystemLoanKind`](super::DebtError::CannotModifySystemLoanKind)
    /// (`409`) for system rows and
    /// [`DebtError::LoanKindNotFound`](super::DebtError::LoanKindNotFound) (`404`) when missing
    /// or owned by another family.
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

/// Consumer-owned read port for the ledger-derived balances of the card accounts that loans are
/// linked to (ADR-0014 revision 2026-12-10, `LN-25`).
///
/// One call reads every requested account in **one** read-only transaction (the Sprint 3
/// balance read), including soft-deleted accounts, whose ledger history still counts.
pub trait LinkedAccountBalanceReader: Send + Sync {
    /// Returns the current signed balance of each account in `account_ids` that exists in
    /// `family_id` (negative = debt on a card). Missing accounts are left out.
    fn read_card_balances(
        &self,
        family_id: FamilyId,
        account_ids: &[AccountId],
    ) -> impl Future<Output = Result<Vec<(AccountId, SignedMoney)>, DomainError>> + Send;
}

/// Storage port for generated repayment plans (`LN-52`, `LN-54`). Plans are append-only: every
/// `POST /loans/repayment-plan/generate` inserts one row, and reads return the newest per
/// strategy.
pub trait RepaymentPlanRepository: Send + Sync {
    /// Inserts `plan` (one row in `debt_repayment_plans`).
    fn insert_plan(
        &self,
        plan: &RepaymentPlan,
    ) -> impl Future<Output = Result<(), DomainError>> + Send;

    /// Returns the newest plan of `family_id` for `strategy` (by `generated_at`, then `id`), or
    /// `None` when none was stored.
    fn find_latest_plan(
        &self,
        family_id: FamilyId,
        strategy: Strategy,
    ) -> impl Future<Output = Result<Option<RepaymentPlan>, DomainError>> + Send;
}

/// Replaces the balance of every linked loan in `loans` with its derived value, reading all card
/// balances with **one** [`LinkedAccountBalanceReader`] call (`LN-25`). A linked loan whose card
/// is missing keeps its stored balance; that cannot happen while the card FK holds.
pub async fn apply_linked_balances<R: LinkedAccountBalanceReader>(
    reader: &R,
    family_id: FamilyId,
    loans: &mut [&mut Loan],
) -> Result<(), DomainError> {
    let account_ids: Vec<AccountId> = loans
        .iter()
        .filter_map(|loan| loan.linked_account_id())
        .collect();
    if account_ids.is_empty() {
        return Ok(());
    }
    let balances = reader.read_card_balances(family_id, &account_ids).await?;
    for loan in loans.iter_mut() {
        let Some(card) = loan.linked_account_id() else {
            continue;
        };
        if let Some((_, balance)) = balances.iter().find(|(id, _)| *id == card) {
            loan.apply_linked_card_balance(balance)?;
        }
    }
    Ok(())
}

/// Consumer-owned read port giving each loan's monthly linked-insurance share (`ADR-0010`,
/// `S6-P0-5`, `LN-58`, `LN-60`) and active linked-insurance count (`LN-66`).
///
/// Used to compute `DebtServiceCost(loan) = monthly_payment + linked obligations`. One call per
/// family and request (never per loan, plan R2). A loan with no linked insurance is absent from
/// both maps; callers read an absent loan as `0`.
pub trait LinkedObligationsReader: Send + Sync {
    /// Returns, per loan of `family_id`, the summed monthly shares of its active linked insurance.
    fn obligations_by_loan(
        &self,
        family_id: FamilyId,
    ) -> impl Future<Output = Result<HashMap<LoanId, NonNegativeMoney>, DomainError>> + Send;

    /// Returns, per loan of `family_id`, the count of active, non-deleted linked insurance items
    /// (`LN-66`). Loans with none are absent; one query per family.
    fn linked_insurance_counts(
        &self,
        family_id: FamilyId,
    ) -> impl Future<Output = Result<HashMap<LoanId, u32>, DomainError>> + Send;
}

/// A currency pair as `QUOTE/BASE` text (e.g. `"USD/MDL"`), the format of `missing_pairs`.
pub type CurrencyPair = String;

/// Which budget a [`SurplusView`] was read from (`LN-63`): the month's `active` budget, or its
/// `draft` when none is active. Stored as `debt_repayment_plans.extra_budget_source`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SurplusSource {
    /// The current month's budget is `active`.
    BudgetActive,
    /// The current month's budget is still a `draft`.
    BudgetDraft,
}

/// The current month's True Discretionary Surplus (TDS, `BG-14`) as the planner reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SurplusView {
    /// TDS in the family's home currency; `None` exactly when TDS is `null` (`BG-36`).
    pub amount: Option<SignedMoney>,
    /// Which budget the amount came from.
    pub source: SurplusSource,
    /// Rates missing for the TDS (non-empty only when `amount` is `None`).
    pub missing_pairs: Vec<CurrencyPair>,
}

/// Consumer-owned read port giving the planner the current month's TDS (`S6-P0-8`, `LN-63`,
/// `LN-65`; ADR-0023 amendment 2026-12-14). Implemented in `infrastructure` with `budget`'s
/// computation, so `debt` does not import `budget`. Real implementation lands in Sprint 6 B4.
pub trait SurplusReader: Send + Sync {
    /// The TDS of `family_id`'s budget for the UTC month of `today`; `None` when that month has
    /// no budget (only the current month counts).
    fn current_month_surplus(
        &self,
        family_id: FamilyId,
        today: NaiveDate,
    ) -> impl Future<Output = Result<Option<SurplusView>, DomainError>> + Send;
}

/// Test/fallback [`LinkedObligationsReader`] reporting no linked insurance (empty maps).
#[derive(Debug, Clone, Copy, Default)]
pub struct ZeroLinkedObligationsReader;

/// Test/fallback [`SurplusReader`] reporting no budget for the current month (`Ok(None)`).
#[derive(Debug, Clone, Copy, Default)]
pub struct NoBudgetSurplusReader;

impl PendingLedgerizationPayment {
    /// Builds the `LoanPaymentRecorded` domain event needed by `ledger_events` to repair a missing
    /// or dropped ledgerization publish (`LN-21`).
    #[must_use]
    pub fn to_recorded_event(&self) -> DomainEvent {
        DomainEvent::Debt(super::DebtEvent::LoanPaymentRecorded {
            family_id: self.payment.family_id(),
            loan_id: self.payment.loan_id(),
            loan_name: self.loan_name.clone(),
            payment_id: self.payment.id(),
            recorded_by: self.payment.recorded_by(),
            source_account_id: self.payment.source_account_id(),
            destination_account_id: self.payment.destination_account_id(),
            paid_date: self.payment.paid_date(),
            amount: self.payment.amount().clone(),
            source_amount: self.payment.source_amount().cloned(),
            principal_portion: self.payment.principal_portion().clone(),
            interest_portion: self.payment.interest_portion().clone(),
            remaining_balance: self.payment.remaining_balance().clone(),
            occurred_at: self.payment.created_at(),
        })
    }
}

impl LinkedObligationsReader for ZeroLinkedObligationsReader {
    async fn obligations_by_loan(
        &self,
        _family_id: FamilyId,
    ) -> Result<HashMap<LoanId, NonNegativeMoney>, DomainError> {
        Ok(HashMap::new())
    }

    async fn linked_insurance_counts(
        &self,
        _family_id: FamilyId,
    ) -> Result<HashMap<LoanId, u32>, DomainError> {
        Ok(HashMap::new())
    }
}

impl SurplusReader for NoBudgetSurplusReader {
    async fn current_month_surplus(
        &self,
        _family_id: FamilyId,
        _today: NaiveDate,
    ) -> Result<Option<SurplusView>, DomainError> {
        Ok(None)
    }
}
