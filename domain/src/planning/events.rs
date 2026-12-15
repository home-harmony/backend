//! Events owned by the Future Planning context (`S6-P0-4`, `SG-16`, `SG-21`).
//!
//! Wrapped by the crate-root [`DomainEvent::Planning`]; the `event_type` tag is on this enum so
//! the untagged root keeps the flat JSON shape. The ledger's replies
//! (`GoalContributionLedgerized`, `GoalContributionReversalLedgerized`) are
//! [`crate::ledger::LedgerEvent`]s: the ledger emits them and does not import `planning`.
//! Goal create, update, cancel, delete, and reaching `achieved` emit no event in Sprint 6 (Q5).

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

use super::value_objects::GoalName;
use crate::events::DomainEvent;
use crate::shared_kernel::{
    ids::{AccountId, FamilyId, GoalContributionId, GoalId, MemberId},
    money::PositiveMoney,
};

/// Savings goal contribution events (`SG-16`, `SG-21`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event_type", rename_all = "snake_case")]
pub enum PlanningEvent {
    /// A contribution was recorded; when both `source_account_id` and `destination_account_id`
    /// are `Some`, `ledger_events` writes a `transfer` row (`LD-40`, `SG-17`).
    GoalContributionRecorded {
        family_id: FamilyId,
        goal_id: GoalId,
        goal_name: GoalName,
        contribution_id: GoalContributionId,
        source_account_id: Option<AccountId>,
        destination_account_id: Option<AccountId>,
        amount: PositiveMoney,
        contributed_date: NaiveDate,
        recorded_by: MemberId,
        occurred_at: DateTime<Utc>,
    },
    /// The latest contribution was reversed; when both account ids are `Some`, `ledger_events`
    /// writes the standalone `Reversal` (`LD-44`, `LD-46`, `SG-21`).
    GoalContributionReversed {
        family_id: FamilyId,
        goal_id: GoalId,
        contribution_id: GoalContributionId,
        source_account_id: Option<AccountId>,
        destination_account_id: Option<AccountId>,
        reversed_by: MemberId,
        occurred_at: DateTime<Utc>,
    },
}

impl PlanningEvent {
    /// The family the event belongs to.
    #[must_use]
    pub fn family_id(&self) -> FamilyId {
        match self {
            Self::GoalContributionRecorded { family_id, .. }
            | Self::GoalContributionReversed { family_id, .. } => *family_id,
        }
    }

    /// When the event happened.
    #[must_use]
    pub fn occurred_at(&self) -> DateTime<Utc> {
        match self {
            Self::GoalContributionRecorded { occurred_at, .. }
            | Self::GoalContributionReversed { occurred_at, .. } => *occurred_at,
        }
    }

    /// EventBridge `DetailType` (unversioned PascalCase variant name).
    #[must_use]
    pub fn detail_type(&self) -> &'static str {
        match self {
            Self::GoalContributionRecorded { .. } => "GoalContributionRecorded",
            Self::GoalContributionReversed { .. } => "GoalContributionReversed",
        }
    }
}

impl From<PlanningEvent> for DomainEvent {
    fn from(event: PlanningEvent) -> Self {
        Self::Planning(event)
    }
}
