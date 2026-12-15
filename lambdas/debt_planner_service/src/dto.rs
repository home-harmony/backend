//! Wire DTOs for Debt Planner HTTP endpoints (`/loan-kinds`, `/loans`).

use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use domain::{
    debt::{
        ExcludedLoan, ExtraBudgetSource, LenderName, Loan, LoanKind, LoanKindName, LoanMonthEntry,
        LoanName, LoanPayment, LoanPayoffSummary, LoanStatus, LoanWithKind, MonthlyProjection,
        PaymentPurpose, PlanLoanStatus, PlanResult, PlanSummary, RepaymentPlan, Strategy,
    },
    errors::DomainError,
    shared_kernel::{
        AccountId, CurrencyCode, FamilyId, LoanId, LoanKindId, LoanPaymentId, MemberId,
        NonNegativeMoney, PlanId, PositiveMoney, SignedMoney, TransactionId, YearMonth,
    },
};

/// Query parameters for `GET /loan-kinds`.
#[derive(Debug, Clone, Deserialize)]
pub struct ListLoanKindsQuery {
    #[serde(default)]
    pub include_deleted: bool,
}

/// Query parameters for `GET /loans`.
#[derive(Debug, Clone, Deserialize)]
pub struct ListLoansQuery {
    #[serde(default)]
    pub include_deleted: bool,
}

/// Query parameters for `GET /loans/{id}/payments`.
#[derive(Debug, Clone, Deserialize)]
pub struct ListLoanPaymentsQuery {
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub limit: Option<String>,
}

/// Wire representation of a currency-tagged decimal amount in write requests.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MoneyInput {
    pub amount: String,
    pub currency: String,
}

/// Request body for `POST /loan-kinds`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateLoanKindRequest {
    pub name: String,
}

/// Request body for `PUT /loan-kinds/{id}`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateLoanKindRequest {
    pub name: String,
}

/// Request body for `POST /loans`. With `linked_account_id` the loan is registered and linked to
/// that card in one step and `current_balance` must be absent (`LN-57`); without it,
/// `current_balance` is required.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateLoanRequest {
    pub name: String,
    #[serde(default)]
    pub lender: Option<String>,
    pub loan_kind_id: LoanKindId,
    #[serde(default)]
    pub linked_account_id: Option<AccountId>,
    pub principal: MoneyInput,
    #[serde(default)]
    pub current_balance: Option<MoneyInput>,
    pub annual_interest_rate_percent: String,
    pub monthly_payment: MoneyInput,
    pub next_payment_date: NaiveDate,
    /// `LN-49`: optional; defaults to `next_payment_date.day()`.
    #[serde(default)]
    pub payment_due_day: Option<u8>,
    pub opened_date: NaiveDate,
    #[serde(default)]
    pub expected_payoff_date: Option<NaiveDate>,
}

/// Request body for `PUT /loans/{id}` (immutable fields and `linked_account_id` rejected).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateLoanRequest {
    pub name: String,
    #[serde(default)]
    pub lender: Option<String>,
    pub loan_kind_id: LoanKindId,
    pub annual_interest_rate_percent: String,
    pub monthly_payment: MoneyInput,
    pub next_payment_date: NaiveDate,
    /// `LN-49`: omitted keeps the stored day (same date) or re-derives it (changed date).
    #[serde(default)]
    pub payment_due_day: Option<u8>,
    #[serde(default)]
    pub expected_payoff_date: Option<NaiveDate>,
    pub status: LoanStatus,
    /// Accepted only to answer `422 LINKED_LOAN_BALANCE_DERIVED` on a linked loan (ADR-0014
    /// revision change 3); an unlinked loan's balance changes only through payments.
    #[serde(default)]
    pub current_balance: Option<MoneyInput>,
}

/// Request body for `POST /loans/{id}/link` (`LN-22`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkLoanRequest {
    pub account_id: AccountId,
}

/// Request body for `POST /loans/{id}/payments`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordLoanPaymentRequest {
    pub amount: MoneyInput,
    pub principal_portion: MoneyInput,
    pub interest_portion: MoneyInput,
    /// `LN-55`: what left the payer account, in its currency. Required when the payer account
    /// is in another currency than the loan; must be omitted otherwise.
    #[serde(default)]
    pub source_amount: Option<MoneyInput>,
    pub paid_date: NaiveDate,
    pub source_account_id: AccountId,
    /// `LN-18`: required, `"installment"` or `"extra"`.
    pub purpose: PaymentPurpose,
    pub idempotency_key: Uuid,
}

/// Wire response representing a system or family-defined [`LoanKind`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LoanKindResponse {
    pub id: LoanKindId,
    pub family_id: Option<FamilyId>,
    pub is_system: bool,
    pub code: String,
    pub name: LoanKindName,
    pub deleted_at: Option<DateTime<Utc>>,
}

/// Response body for `GET /loan-kinds` (`200 OK`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ListLoanKindsResponse {
    pub items: Vec<LoanKindResponse>,
}

/// Wire response representing a registered [`Loan`] with its joined kind name.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LoanResponse {
    pub id: LoanId,
    pub family_id: FamilyId,
    pub name: LoanName,
    pub lender: Option<LenderName>,
    pub loan_kind_id: LoanKindId,
    pub loan_kind_name: LoanKindName,
    /// Card account the loan is linked to (`LN-22`), else `null`.
    pub linked_account_id: Option<AccountId>,
    pub principal: PositiveMoney,
    pub current_balance: NonNegativeMoney,
    pub annual_interest_rate_percent: String,
    pub monthly_payment: PositiveMoney,
    pub next_payment_date: NaiveDate,
    pub payment_due_day: u8,
    pub opened_date: NaiveDate,
    pub expected_payoff_date: Option<NaiveDate>,
    pub status: LoanStatus,
    pub balance_source: String,
    /// Number of active, non-deleted linked insurance items (`LN-66`).
    pub linked_insurance_count: u32,
    pub created_at: DateTime<Utc>,
    pub deleted_at: Option<DateTime<Utc>>,
}

/// Response body for `GET /loans` (`200 OK`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ListLoansResponse {
    pub items: Vec<LoanResponse>,
}

/// Suggested split for the next scheduled payment on an active [`Loan`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SuggestedNextPaymentResponse {
    pub amount: PositiveMoney,
    pub principal_portion: NonNegativeMoney,
    pub interest_portion: NonNegativeMoney,
}

/// Detail response for `GET /loans/{id}` (`200 OK`), pairing [`LoanResponse`] with
/// `suggested_next_payment`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LoanDetailResponse {
    #[serde(flatten)]
    pub loan: LoanResponse,
    pub suggested_next_payment: Option<SuggestedNextPaymentResponse>,
}

/// Wire response representing a recorded [`LoanPayment`] child entity.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LoanPaymentResponse {
    pub id: LoanPaymentId,
    pub loan_id: LoanId,
    pub paid_date: NaiveDate,
    pub amount: PositiveMoney,
    /// What left the payer account for a cross-currency payment (`LN-56`), else `null`.
    pub source_amount: Option<PositiveMoney>,
    pub principal_portion: NonNegativeMoney,
    pub interest_portion: NonNegativeMoney,
    pub remaining_balance: NonNegativeMoney,
    pub source_account_id: AccountId,
    /// Linked card the payment went into (`LN-26`), else `null`.
    pub destination_account_id: Option<AccountId>,
    pub recorded_by: MemberId,
    pub purpose: PaymentPurpose,
    /// `"pending"`, `"ledgerized"` or `"failed"` (`LN-51`).
    pub ledger_status: &'static str,
    pub linked_transaction_id: Option<TransactionId>,
    pub reversed_at: Option<DateTime<Utc>>,
    pub reversed_by: Option<MemberId>,
    pub reversal_transaction_id: Option<TransactionId>,
    pub idempotency_key: Uuid,
    pub created_at: DateTime<Utc>,
}

/// Request body for `POST /loans/repayment-plan/generate` (`LN-63..65`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenerateRepaymentPlanRequest {
    pub strategy: Strategy,
    /// Optional explicit monthly acceleration budget; omitted or `null` falls back to the
    /// current month's budget TDS (`LN-63`, `LN-65`).
    #[serde(default)]
    pub extra_budget: Option<MoneyInput>,
}

/// Query parameters for `GET /loans/repayment-plan` (`strategy` required, `LN-54`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StoredPlanQuery {
    pub strategy: Strategy,
}

/// Response of `POST /loans/repayment-plan/generate` and `GET /loans/repayment-plan`: the plan
/// plus its storage metadata (`LN-52`, `LN-54`, `LN-63`).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct StoredRepaymentPlanResponse {
    pub plan_id: PlanId,
    pub generated_at: DateTime<Utc>,
    pub is_stale: bool,
    pub extra_budget: NonNegativeMoney,
    pub extra_budget_source: ExtraBudgetSource,
    #[serde(flatten)]
    pub plan: RepaymentPlanResponse,
}

impl StoredRepaymentPlanResponse {
    /// Builds the response for `plan`, marked stale or fresh by the caller (`LN-54`).
    #[must_use]
    pub fn new(plan: RepaymentPlan, is_stale: bool) -> Self {
        let plan_id = plan.id();
        let generated_at = plan.generated_at();
        let extra_budget = plan.extra_budget().clone();
        let extra_budget_source = plan.extra_budget_source();
        Self {
            plan_id,
            generated_at,
            is_stale,
            extra_budget,
            extra_budget_source,
            plan: RepaymentPlanResponse::from(plan.into_result()),
        }
    }
}

/// Summary of either the requested strategy or the minimum-only baseline.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PlanSummaryResponse {
    pub months: u32,
    pub total_interest: NonNegativeMoney,
    pub payoff_month: Option<YearMonth>,
}

/// Per-loan payoff summary returned inside [`RepaymentPlanResponse`].
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LoanPayoffSummaryResponse {
    pub loan_id: LoanId,
    pub payoff_month: Option<YearMonth>,
    pub payoff_month_index: Option<u32>,
    pub total_interest: NonNegativeMoney,
    pub total_paid: NonNegativeMoney,
    pub remaining_balance: NonNegativeMoney,
    pub has_negative_amortization: bool,
    /// Monthly cash obligation (`DebtServiceCost`) in `plan_currency` (`LN-59`, `LN-61`).
    pub debt_service_cost: NonNegativeMoney,
}

/// Per-loan breakdown for a single month inside [`MonthlyProjectionResponse`].
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LoanMonthEntryResponse {
    pub loan_id: LoanId,
    pub starting_balance: NonNegativeMoney,
    pub interest: NonNegativeMoney,
    pub principal: SignedMoney,
    pub payment: NonNegativeMoney,
    pub ending_balance: NonNegativeMoney,
}

/// Monthly portfolio projection inside [`RepaymentPlanResponse`].
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct MonthlyProjectionResponse {
    pub month_index: u32,
    pub year_month: YearMonth,
    pub loans: Vec<LoanMonthEntryResponse>,
    pub total_payment: NonNegativeMoney,
    pub total_interest: NonNegativeMoney,
    pub total_remaining_balance: NonNegativeMoney,
}

/// Excluded non-active or soft-deleted loan reported alongside the plan.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ExcludedLoanResponse {
    pub loan_id: LoanId,
    pub status: PlanLoanStatus,
}

/// One rate a plan converted with (`LN-45`): `1 quote_currency = rate plan_currency`.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PlanExchangeRateResponse {
    pub quote_currency: CurrencyCode,
    pub rate: Decimal,
    pub rate_date: NaiveDate,
}

/// Plan body shared by generate and stored-plan responses.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RepaymentPlanResponse {
    pub strategy: Strategy,
    pub plan_currency: CurrencyCode,
    pub summary: PlanSummaryResponse,
    pub baseline: PlanSummaryResponse,
    pub interest_saved: SignedMoney,
    pub months_saved: i32,
    pub loan_summaries: Vec<LoanPayoffSummaryResponse>,
    pub projections: Vec<MonthlyProjectionResponse>,
    pub excluded_loans: Vec<ExcludedLoanResponse>,
    /// Rates used for foreign-currency loans, by quote currency (empty if none).
    pub exchange_rates: Vec<PlanExchangeRateResponse>,
}

impl LoanResponse {
    /// Builds a [`LoanResponse`] from a [`Loan`], its joined [`LoanKindName`], and its active
    /// `linked_insurance_count` (`LN-66`).
    #[must_use]
    pub fn new(loan: &Loan, loan_kind_name: LoanKindName, linked_insurance_count: u32) -> Self {
        Self {
            id: loan.id(),
            family_id: loan.family_id(),
            name: loan.name().clone(),
            lender: loan.lender().cloned(),
            loan_kind_id: loan.loan_kind_id(),
            loan_kind_name,
            linked_account_id: loan.linked_account_id(),
            principal: loan.principal().clone(),
            current_balance: loan.current_balance().clone(),
            annual_interest_rate_percent: loan.annual_interest_rate().to_percent_string(),
            monthly_payment: loan.monthly_payment().clone(),
            next_payment_date: loan.next_payment_date(),
            payment_due_day: loan.payment_due_day(),
            opened_date: loan.opened_date(),
            expected_payoff_date: loan.expected_payoff_date(),
            status: loan.status(),
            balance_source: loan.balance_source().as_str().to_owned(),
            linked_insurance_count,
            created_at: loan.created_at(),
            deleted_at: loan.deleted_at(),
        }
    }

    /// Builds a [`LoanResponse`] from a repository [`LoanWithKind`] projection and count.
    #[must_use]
    pub fn from_with_kind(pair: &LoanWithKind, linked_insurance_count: u32) -> Self {
        Self::new(
            &pair.loan,
            pair.loan_kind_name.clone(),
            linked_insurance_count,
        )
    }
}

impl LoanDetailResponse {
    /// Builds a [`LoanDetailResponse`] with `suggested_next_payment` computed from `pair.loan`.
    pub fn from_with_kind(
        pair: &LoanWithKind,
        linked_insurance_count: u32,
    ) -> Result<Self, DomainError> {
        let suggested_next_payment = build_suggested_next_payment(&pair.loan)?;
        Ok(Self {
            loan: LoanResponse::from_with_kind(pair, linked_insurance_count),
            suggested_next_payment,
        })
    }
}

impl From<&LoanPayment> for LoanPaymentResponse {
    fn from(payment: &LoanPayment) -> Self {
        Self {
            id: payment.id(),
            loan_id: payment.loan_id(),
            paid_date: payment.paid_date(),
            amount: payment.amount().clone(),
            source_amount: payment.source_amount().cloned(),
            principal_portion: payment.principal_portion().clone(),
            interest_portion: payment.interest_portion().clone(),
            remaining_balance: payment.remaining_balance().clone(),
            source_account_id: payment.source_account_id(),
            destination_account_id: payment.destination_account_id(),
            recorded_by: payment.recorded_by(),
            purpose: payment.purpose(),
            ledger_status: payment.ledger_status(),
            linked_transaction_id: payment.linked_transaction_id(),
            reversed_at: payment.reversed_at(),
            reversed_by: payment.reversed_by(),
            reversal_transaction_id: payment.reversal_transaction_id(),
            idempotency_key: payment.idempotency_key(),
            created_at: payment.created_at(),
        }
    }
}

impl From<&LoanKind> for LoanKindResponse {
    fn from(kind: &LoanKind) -> Self {
        Self {
            id: kind.id(),
            family_id: kind.family_id(),
            is_system: kind.is_system(),
            code: kind.code().to_owned(),
            name: kind.name().clone(),
            deleted_at: kind.deleted_at(),
        }
    }
}

impl From<PlanSummary> for PlanSummaryResponse {
    fn from(s: PlanSummary) -> Self {
        Self {
            months: s.months,
            total_interest: s.total_interest,
            payoff_month: s.payoff_month,
        }
    }
}

impl From<LoanPayoffSummary> for LoanPayoffSummaryResponse {
    fn from(s: LoanPayoffSummary) -> Self {
        Self {
            loan_id: s.loan_id,
            payoff_month: s.payoff_month,
            payoff_month_index: s.payoff_month_index,
            total_interest: s.total_interest,
            total_paid: s.total_paid,
            remaining_balance: s.remaining_balance,
            has_negative_amortization: s.has_negative_amortization,
            debt_service_cost: s.debt_service_cost,
        }
    }
}

impl From<LoanMonthEntry> for LoanMonthEntryResponse {
    fn from(e: LoanMonthEntry) -> Self {
        Self {
            loan_id: e.loan_id,
            starting_balance: e.starting_balance,
            interest: e.interest,
            principal: e.principal,
            payment: e.payment,
            ending_balance: e.ending_balance,
        }
    }
}

impl From<MonthlyProjection> for MonthlyProjectionResponse {
    fn from(p: MonthlyProjection) -> Self {
        Self {
            month_index: p.month_index,
            year_month: p.year_month,
            loans: p.loans.into_iter().map(Into::into).collect(),
            total_payment: p.total_payment,
            total_interest: p.total_interest,
            total_remaining_balance: p.total_remaining_balance,
        }
    }
}

impl From<ExcludedLoan> for ExcludedLoanResponse {
    fn from(e: ExcludedLoan) -> Self {
        Self {
            loan_id: e.loan_id,
            status: e.status,
        }
    }
}

impl From<PlanResult> for RepaymentPlanResponse {
    fn from(r: PlanResult) -> Self {
        Self {
            strategy: r.strategy,
            plan_currency: r.plan_currency,
            summary: r.summary.into(),
            baseline: r.baseline.into(),
            interest_saved: r.interest_saved,
            months_saved: r.months_saved,
            loan_summaries: r.loan_summaries.into_iter().map(Into::into).collect(),
            projections: r.projections.into_iter().map(Into::into).collect(),
            excluded_loans: r.excluded_loans.into_iter().map(Into::into).collect(),
            exchange_rates: r
                .exchange_rates
                .into_iter()
                .map(|fx| PlanExchangeRateResponse {
                    quote_currency: fx.quote_currency,
                    rate: fx.rate,
                    rate_date: fx.rate_date,
                })
                .collect(),
        }
    }
}

fn build_suggested_next_payment(
    loan: &Loan,
) -> Result<Option<SuggestedNextPaymentResponse>, DomainError> {
    if loan.status() == LoanStatus::PaidOff || loan.current_balance().is_zero() {
        return Ok(None);
    }
    let split = loan.suggested_split(loan.monthly_payment())?;
    let capped_total = split
        .principal_portion
        .amount()
        .checked_add(split.interest_portion.amount())
        .ok_or(DomainError::ArithmeticOverflow {
            operation: "suggested next payment total",
        })?;
    let amount = PositiveMoney::new(capped_total, loan.currency().clone())?;
    Ok(Some(SuggestedNextPaymentResponse {
        amount,
        principal_portion: split.principal_portion,
        interest_portion: split.interest_portion,
    }))
}
