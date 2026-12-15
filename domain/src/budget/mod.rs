//! # Budget & Limits (`budget`)
//!
//! Monthly budgets, envelopes, the draft-seeding service, `spent` and the True Discretionary
//! Surplus (`specs/api/budget-approval.md`, `BG-*`; ADR-0013). Imports `shared_kernel`,
//! `ledger`, `recurring` and `debt` only (ADR-0023 amendment 2026-12-14), reusing `recurring`'s
//! monthly share and `debt`'s `DebtServiceCost` instead of copying their formulas.

pub mod errors;
pub mod events;
pub mod monthly_budget;
pub mod ports;
pub mod seeding;
pub mod value_objects;

pub use errors::BudgetError;
pub use events::BudgetEvent;
pub use monthly_budget::{
    BudgetEnvelope, BudgetEnvelopeParams, EnvelopeInput, MonthlyBudget, MonthlyBudgetParams,
};
pub use ports::{BudgetRepository, CreateDraftOutcome};
pub use seeding::{SeedDraftInput, seed_draft};
pub use value_objects::{
    BudgetStatus, DEFAULT_ALERT_THRESHOLD_PERCENT, EnvelopeKind, MAX_ALERT_THRESHOLD_PERCENT,
    MIN_ALERT_THRESHOLD_PERCENT,
};
