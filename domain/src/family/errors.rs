//! Errors owned by the Family Workspace context (ADR-0023 amendment 2026-12-14, `S6-P0-4`).
//!
//! Wrapped by the crate-root [`DomainError::Family`]; messages and API codes are unchanged.

use thiserror::Error;

use crate::errors::DomainError;
use crate::family::value_objects::{
    email::EmailError, family_name::FamilyNameError, invite_ttl::InviteTtlError,
    member_display_name::MemberDisplayNameError, relationship::RelationshipError,
};
use crate::shared_kernel::{FamilyId, MemberId, UserId};

/// Family, membership and invite-token rule violations.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum FamilyError {
    #[error("Invalid family name: {reason}")]
    InvalidFamilyName { reason: String },

    #[error("Invalid display name: {reason}")]
    InvalidDisplayName { reason: String },

    #[error("Invalid email: {reason}")]
    InvalidEmail { reason: String },

    #[error("Invalid relationship: {reason}")]
    InvalidRelationship { reason: String },

    #[error("Invalid invite TTL: {reason}")]
    InvalidInviteTtl { reason: String },

    #[error("Family not found: {family_id}")]
    FamilyNotFound { family_id: FamilyId },

    #[error("Family has been deleted")]
    FamilyDeleted,

    #[error("Family already has an owner and cannot have a second one")]
    DuplicateOwner,

    #[error("User is already an active member of this family: {user_id}")]
    MemberAlreadyExists { user_id: UserId },

    #[error("Member not found in family: {member_id}")]
    MemberNotFound { member_id: MemberId },

    #[error("User is not an active member of this family: {user_id}")]
    UserNotInFamily { user_id: UserId },

    #[error("Cannot remove the family owner")]
    CannotRemoveOwner,

    // ── Invite tokens ────────────────────────────────────────────────────────────
    #[error("Invite token not found")]
    InviteTokenNotFound,

    #[error("Invite token has expired")]
    TokenExpired,

    #[error("Invite token has already been used")]
    TokenAlreadyUsed,
}

impl From<FamilyError> for DomainError {
    fn from(err: FamilyError) -> Self {
        Self::Family(err)
    }
}

macro_rules! reason_from {
    ($source:ty => $variant:ident) => {
        impl From<$source> for DomainError {
            fn from(err: $source) -> Self {
                FamilyError::$variant {
                    reason: err.to_string(),
                }
                .into()
            }
        }
    };
}

reason_from!(FamilyNameError => InvalidFamilyName);
reason_from!(MemberDisplayNameError => InvalidDisplayName);
reason_from!(EmailError => InvalidEmail);
reason_from!(RelationshipError => InvalidRelationship);
reason_from!(InviteTtlError => InvalidInviteTtl);
