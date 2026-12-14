//! Events emitted by the Family Workspace context (ADR-0023 amendment 2026-12-14, `S6-P0-4`).
//!
//! Wrapped by the crate-root [`DomainEvent::Family`]; the JSON (`event_type` tag, field names) is
//! unchanged by the split (`event_wire_format` goldens).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::events::DomainEvent;
use crate::family::value_objects::{FamilyName, InviteTokenHash};
use crate::shared_kernel::{
    CurrencyCode, GuestPermission, Role,
    ids::{FamilyId, InviteId, MemberId, UserId},
};

/// Family and membership events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event_type", rename_all = "snake_case")]
pub enum FamilyEvent {
    FamilyCreated {
        family_id: FamilyId,
        name: FamilyName,
        home_currency: CurrencyCode,
        occurred_at: DateTime<Utc>,
    },
    MemberInvited {
        family_id: FamilyId,
        invite_id: InviteId,
        invite_token_hash: InviteTokenHash,
        role: Role,
        permissions: Vec<GuestPermission>,
        created_by: MemberId,
        occurred_at: DateTime<Utc>,
    },
    MemberJoined {
        family_id: FamilyId,
        member_id: MemberId,
        user_id: UserId,
        role: Role,
        occurred_at: DateTime<Utc>,
    },
    MemberRoleChanged {
        family_id: FamilyId,
        member_id: MemberId,
        old_role: Role,
        new_role: Role,
        permissions: Vec<GuestPermission>,
        changed_by: MemberId,
        occurred_at: DateTime<Utc>,
    },
    MemberRemoved {
        family_id: FamilyId,
        member_id: MemberId,
        removed_by: MemberId,
        occurred_at: DateTime<Utc>,
    },
}

impl FamilyEvent {
    /// The family the event belongs to.
    #[must_use]
    pub fn family_id(&self) -> FamilyId {
        match self {
            Self::FamilyCreated { family_id, .. }
            | Self::MemberInvited { family_id, .. }
            | Self::MemberJoined { family_id, .. }
            | Self::MemberRoleChanged { family_id, .. }
            | Self::MemberRemoved { family_id, .. } => *family_id,
        }
    }

    /// When the event happened.
    #[must_use]
    pub fn occurred_at(&self) -> DateTime<Utc> {
        match self {
            Self::FamilyCreated { occurred_at, .. }
            | Self::MemberInvited { occurred_at, .. }
            | Self::MemberJoined { occurred_at, .. }
            | Self::MemberRoleChanged { occurred_at, .. }
            | Self::MemberRemoved { occurred_at, .. } => *occurred_at,
        }
    }

    /// The EventBridge `DetailType` (the variant name).
    #[must_use]
    pub fn detail_type(&self) -> &'static str {
        match self {
            Self::FamilyCreated { .. } => "FamilyCreated",
            Self::MemberInvited { .. } => "MemberInvited",
            Self::MemberJoined { .. } => "MemberJoined",
            Self::MemberRoleChanged { .. } => "MemberRoleChanged",
            Self::MemberRemoved { .. } => "MemberRemoved",
        }
    }
}

impl From<FamilyEvent> for DomainEvent {
    fn from(event: FamilyEvent) -> Self {
        Self::Family(event)
    }
}
