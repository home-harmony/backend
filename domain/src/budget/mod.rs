//! # Budget & Limits (`budget`)
//!
//! Monthly budgets, envelopes, the draft-seeding service, `spent` and the True Discretionary
//! Surplus (`specs/api/budget-approval.md`, `BG-*`; ADR-0013). Imports `shared_kernel`,
//! `ledger`, `recurring` and `debt` only (ADR-0023 amendment 2026-12-14), reusing `recurring`'s
//! monthly share and `debt`'s `DebtServiceCost` instead of copying their formulas.
//!
//! Sprint 6 B0 adds the empty module so the boundary rule applies from the start; the aggregate
//! lands in B3, TDS in B4.
