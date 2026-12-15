//! # Future Planning (`planning`)
//!
//! Savings goals, contributions, pace and status (`specs/domain/savings-goals.md`, `SG-*`).
//! Imports `shared_kernel`, `accounts` and `ledger` only (ADR-0023 amendment 2026-12-14).

pub mod contribution;
pub mod errors;
pub mod events;
pub mod ports;
pub mod progress;
pub mod savings_goal;
pub mod value_objects;

pub use contribution::{
    ContributionIdempotencyPayload, ContributionLedgerStatus, GoalContribution,
    GoalContributionParams, MAX_LEDGER_ATTEMPTS,
};
pub use errors::PlanningError;
pub use events::PlanningEvent;
pub use ports::{
    ContributionListFilter, ContributionSweepClaim, PendingContributionLedgerization,
    RecordContributionOutcome, SavingsGoalRepository,
};
pub use progress::GoalProgress;
pub use savings_goal::{
    CreateGoalInput, RecordContributionInput, SavingsGoal, SavingsGoalParams, UpdateGoalInput,
};
pub use value_objects::{ContributionNote, GoalIcon, GoalName, GoalPace, GoalStatus};
