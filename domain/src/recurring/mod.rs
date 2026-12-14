//! # Recurring Payments (`recurring`)
//!
//! Bills, subscriptions, rent and loan-bound insurance, their schedules and payment records
//! (`specs/domain/recurring-payments.md`, `RC-*`). Imports `shared_kernel`, `accounts` and `ledger`
//! only (ADR-0023 amendment 2026-12-14); a loan link is read through [`ports::LoanLinkReader`],
//! never from the `debt` module.
//!
//! Sprint 6 B0 adds the module and its port shapes; the aggregate lands in B1, the link in B2.

pub mod ports;

pub use ports::{LinkedLoanStatus, LinkedLoanView, LoanLinkReader};
