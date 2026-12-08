//! Debt Planner bounded context: loan kinds, loans, loan payments, and payoff simulation.
//!
//! Dependency rule (`ADR-0023`): `debt` may import `shared_kernel`, `accounts`, and `ledger`;
//! `debt::repayment` may import only `shared_kernel`.

pub mod ports;
pub mod repayment;
pub mod value_objects;

pub use ports::{LinkedObligationsReader, ZeroLinkedObligationsReader};
pub use value_objects::{AnnualInterestRate, LenderName, LoanKindName, LoanName, LoanStatus};
