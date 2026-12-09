//! Debt Planner bounded context: loan kinds, loans, loan payments, and payoff simulation.
//!
//! Dependency rule (`ADR-0023`): `debt` may import `shared_kernel`, `accounts`, and `ledger`;
//! `debt::repayment` may import only `shared_kernel`.

pub mod loan;
pub mod loan_kind;
pub mod loan_payment;
pub mod ports;
pub mod repayment;
pub mod value_objects;

pub use loan::{Loan, LoanParams, RegisterLoanParams, UpdateLoanParams};
pub use loan_kind::{LoanKind, LoanKindParams};
pub use loan_payment::{
    LoanPayment, LoanPaymentIdempotencyPayload, LoanPaymentParams, RecordLoanPaymentParams,
    SuggestedPaymentSplit,
};
pub use ports::{
    LinkedObligationsReader, LoanKindRepository, LoanPaymentListFilter, LoanRepository,
    LoanWithKind, PendingLedgerizationPayment, RecordLoanPaymentOutcome,
    ZeroLinkedObligationsReader,
};
pub use value_objects::{AnnualInterestRate, LenderName, LoanKindName, LoanName, LoanStatus};
