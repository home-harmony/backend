//! Debt Planner bounded context: loan kinds, loans, loan payments, and payoff simulation.
//!
//! Dependency rule (`ADR-0023`): `debt` may import `shared_kernel`, `accounts`, and `ledger`;
//! `debt::repayment` may import only `shared_kernel`.

pub mod errors;
pub mod events;
pub mod loan;
pub mod loan_kind;
pub mod loan_payment;
pub mod ports;
pub mod repayment;
pub mod repayment_plan;
pub mod value_objects;

pub use errors::{DebtError, compute_monthly_interest};
pub use events::DebtEvent;
pub use loan::{
    BalanceSource, LINKABLE_LOAN_KIND_CODE, LinkedCard, Loan, LoanParams, RegisterLoanParams,
    UpdateLoanParams, derive_linked_balance,
};
pub use loan_kind::{LoanKind, LoanKindParams};
pub use loan_payment::{
    LoanPayment, LoanPaymentIdempotencyPayload, LoanPaymentParams, MAX_LEDGER_ATTEMPTS,
    PaymentPurpose, RecordLoanPaymentParams, SuggestedPaymentSplit,
};
pub use ports::{
    CurrencyPair, LedgerSweepClaim, LinkedAccountBalanceReader, LinkedObligationsReader,
    LoanKindRepository, LoanPaymentListFilter, LoanRepository, LoanWithKind, NoBudgetSurplusReader,
    PendingLedgerizationPayment, RecordLoanPaymentOutcome, RepaymentPlanRepository, SurplusReader,
    SurplusSource, SurplusView, ZeroLinkedObligationsReader, apply_linked_balances,
};
pub use repayment::{
    ExcludedLoan, LoanMonthEntry, LoanPayoffSummary, MAX_HORIZON_MONTHS, MonthlyProjection,
    PlanExchangeRate, PlanLoanInput, PlanLoanStatus, PlanResult, PlanSummary, RepaymentError,
    RepaymentPlanCalculator, RepaymentPlanInput, Strategy,
};
pub use repayment_plan::{
    ExtraBudgetSource, PortfolioHash, PortfolioHashInput, PortfolioLoan, RepaymentPlan,
    RepaymentPlanParams, portfolio_hash,
};
pub use value_objects::{AnnualInterestRate, LenderName, LoanKindName, LoanName, LoanStatus};

/// Converts a domain [`Loan`] and its computed `minimum` (`monthly_payment`, in plan currency)
/// into a [`PlanLoanInput`] for [`RepaymentPlanCalculator::simulate`].
#[must_use]
pub fn plan_loan_input_from_loan(
    loan: &Loan,
    minimum: crate::shared_kernel::NonNegativeMoney,
) -> PlanLoanInput {
    let status = if loan.is_deleted() {
        PlanLoanStatus::Deleted
    } else {
        match loan.status() {
            LoanStatus::Active => PlanLoanStatus::Active,
            LoanStatus::Paused => PlanLoanStatus::Paused,
            LoanStatus::PaidOff => PlanLoanStatus::PaidOff,
        }
    };
    PlanLoanInput {
        loan_id: loan.id(),
        balance: loan.current_balance().clone(),
        annual_rate_fraction: loan.annual_interest_rate().as_fraction(),
        minimum,
        debt_service_cost: None,
        status,
    }
}
