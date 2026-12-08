//! Value objects of the Debt Planner bounded context.

pub mod annual_interest_rate;
pub mod loan_fields;
pub mod loan_status;

pub use annual_interest_rate::AnnualInterestRate;
pub use loan_fields::{LenderName, LoanKindName, LoanName};
pub use loan_status::LoanStatus;
