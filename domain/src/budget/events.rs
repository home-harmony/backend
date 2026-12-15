//! Events owned by the Budget & Limits context (`S6-P0-4`, `BG-06`, `BG-28`, ADR-0013).
//!
//! Wrapped by [`DomainEvent::Budget`]; the `event_type` tag lives on this enum so the untagged
//! root preserves the flat JSON wire shape.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::events::DomainEvent;
use crate::shared_kernel::{BudgetId, FamilyId, MemberId, YearMonth};

/// Monthly budget lifecycle events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event_type", rename_all = "snake_case")]
pub enum BudgetEvent {
    /// A monthly budget draft was created (`BG-06`).
    BudgetDraftCreated {
        family_id: FamilyId,
        budget_id: BudgetId,
        year_month: YearMonth,
        created_by: MemberId,
        occurred_at: DateTime<Utc>,
    },
    /// The Owner approved a monthly budget draft (`BG-28`).
    BudgetApproved {
        family_id: FamilyId,
        budget_id: BudgetId,
        year_month: YearMonth,
        approved_by: MemberId,
        occurred_at: DateTime<Utc>,
    },
}

impl BudgetEvent {
    /// The family the event belongs to.
    #[must_use]
    pub fn family_id(&self) -> FamilyId {
        match self {
            Self::BudgetDraftCreated { family_id, .. } | Self::BudgetApproved { family_id, .. } => {
                *family_id
            }
        }
    }

    /// When the event occurred.
    #[must_use]
    pub fn occurred_at(&self) -> DateTime<Utc> {
        match self {
            Self::BudgetDraftCreated { occurred_at, .. }
            | Self::BudgetApproved { occurred_at, .. } => *occurred_at,
        }
    }

    /// EventBridge `DetailType` (unversioned PascalCase variant name).
    #[must_use]
    pub fn detail_type(&self) -> &'static str {
        match self {
            Self::BudgetDraftCreated { .. } => "BudgetDraftCreated",
            Self::BudgetApproved { .. } => "BudgetApproved",
        }
    }
}

impl From<BudgetEvent> for DomainEvent {
    fn from(event: BudgetEvent) -> Self {
        Self::Budget(event)
    }
}
