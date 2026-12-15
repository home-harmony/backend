//! Errors owned by the Future Planning context (`S6-P0-4`, `SG-*` vocabulary).
//!
//! Wrapped by the crate-root [`DomainError::Planning`].

use chrono::NaiveDate;
use thiserror::Error;

use super::value_objects::{GoalIconError, GoalNameError, GoalStatus};
use crate::errors::DomainError;
use crate::shared_kernel::{GoalContributionId, GoalId};

/// Validation, lifecycle and contribution rule violations for savings goals (`SG-*`).
#[derive(Debug, Error, PartialEq, Eq)]
pub enum PlanningError {
    #[error("Invalid goal name: {reason}")]
    InvalidGoalName { reason: String },

    #[error("Invalid goal icon: {reason}")]
    InvalidGoalIcon { reason: String },

    #[error("Invalid target date {target_date}: must be on or after {earliest}")]
    InvalidTargetDate {
        target_date: NaiveDate,
        earliest: NaiveDate,
    },

    #[error("Invalid contribution note: {reason}")]
    InvalidContributionNote { reason: String },

    #[error(
        "Invalid contribution date {contributed_date}: must be between {earliest} and {latest}"
    )]
    InvalidContributionDate {
        contributed_date: NaiveDate,
        earliest: NaiveDate,
        latest: NaiveDate,
    },

    #[error("Savings goal not found: {goal_id}")]
    GoalNotFound { goal_id: GoalId },

    #[error("Savings goal {goal_id} is not active (status: {})", status.as_str())]
    GoalNotActive { goal_id: GoalId, status: GoalStatus },

    #[error("Cannot transition goal status from {} to {}", from.as_str(), to.as_str())]
    InvalidGoalStatusTransition { from: GoalStatus, to: GoalStatus },

    #[error("Goal contribution not found: {contribution_id}")]
    GoalContributionNotFound { contribution_id: GoalContributionId },

    #[error("Goal contribution {contribution_id} is not reversible")]
    GoalContributionNotReversible { contribution_id: GoalContributionId },
}

impl From<PlanningError> for DomainError {
    fn from(err: PlanningError) -> Self {
        Self::Planning(err)
    }
}

impl From<GoalNameError> for DomainError {
    fn from(err: GoalNameError) -> Self {
        PlanningError::InvalidGoalName {
            reason: err.to_string(),
        }
        .into()
    }
}

impl From<GoalIconError> for DomainError {
    fn from(err: GoalIconError) -> Self {
        PlanningError::InvalidGoalIcon {
            reason: err.to_string(),
        }
        .into()
    }
}
