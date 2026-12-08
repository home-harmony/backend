//! Pure payoff simulation engine (Slice B7).
//!
//! Dependency rule (enforced by `domain/tests/module_boundaries.rs`):
//! `debt::repayment` may import only `crate::shared_kernel` (and `crate::errors`),
//! never `debt` entities, `accounts`, `ledger`, or `family`.
