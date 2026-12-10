//! Wire DTOs for Identity & Family HTTP endpoints.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use domain::{
    errors::DomainError,
    family::{
        Family, FamilyMember, FamilyName, FamilySummary, InviteToken, MemberDisplayName,
        MemberSummary, Relationship, UserFamilySummary,
    },
    shared_kernel::{
        CurrencyCode, FamilyId, GuestPermission, InviteTokenId, MemberId, Role, UserId,
    },
};

/// Request body for `POST /families`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateFamilyRequest {
    pub name: String,
    pub home_currency: String,
    pub owner_display_name: String,
}

/// Request body for `PUT /families/{id}`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateFamilyRequest {
    pub name: String,
    pub home_currency: String,
}

/// Request body for `POST /families/{id}/invites`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateInviteRequest {
    pub role: Role,
    #[serde(default)]
    pub permissions: Vec<GuestPermission>,
    #[serde(default)]
    pub relationship: Option<String>,
    #[serde(default)]
    pub ttl_hours: Option<i64>,
}

/// Request body for `POST /families/{id}/members`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcceptInviteRequest {
    pub token: InviteTokenId,
    pub display_name: String,
}

/// Request body for `PATCH /families/{id}/members/{mid}/role`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChangeMemberRoleRequest {
    pub role: Role,
    #[serde(default)]
    pub permissions: Vec<GuestPermission>,
}

/// Response body for `POST /families` (`201 Created`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CreateFamilyResponse {
    pub id: FamilyId,
    pub name: FamilyName,
    pub home_currency: CurrencyCode,
    pub owner_member_id: MemberId,
    pub created_at: DateTime<Utc>,
}

/// Response body for `GET /families/{id}` and `PUT /families/{id}` (`200 OK`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FamilyResponse {
    pub id: FamilyId,
    pub name: FamilyName,
    pub home_currency: CurrencyCode,
    pub created_at: DateTime<Utc>,
}

/// Response body for `POST /families/{id}/invites` (`201 Created`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InviteResponse {
    pub token: InviteTokenId,
    pub family_id: FamilyId,
    pub role: Role,
    pub permissions: Vec<GuestPermission>,
    pub relationship: Option<Relationship>,
    pub created_by: MemberId,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

/// Response body for `POST /families/{id}/members`, `GET /families/{id}/members`,
/// and `PATCH /families/{id}/members/{mid}/role`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemberResponse {
    pub id: MemberId,
    pub family_id: FamilyId,
    pub user_id: UserId,
    pub display_name: MemberDisplayName,
    pub role: Role,
    pub permissions: Vec<GuestPermission>,
    pub relationship: Option<Relationship>,
    pub joined_at: DateTime<Utc>,
}

/// Response body for `GET /families/{id}/members` (`200 OK`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ListMembersResponse {
    pub items: Vec<MemberResponse>,
}

/// Family workspace summary in a `GET /profile/families` item.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FamilySummaryDto {
    pub id: FamilyId,
    pub name: FamilyName,
    pub home_currency: CurrencyCode,
}

/// Caller's active membership summary in a `GET /profile/families` item.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct MemberSummaryDto {
    pub member_id: MemberId,
    pub role: Role,
    pub permissions: Vec<GuestPermission>,
    pub display_name: MemberDisplayName,
}

/// Item in `GET /profile/families` response.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct UserFamilySummaryDto {
    pub family: FamilySummaryDto,
    pub membership: MemberSummaryDto,
}

/// Response body for `GET /profile/families` (`200 OK`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ListUserFamiliesResponse {
    pub items: Vec<UserFamilySummaryDto>,
}

impl From<&Family> for FamilyResponse {
    fn from(family: &Family) -> Self {
        Self {
            id: family.id(),
            name: family.name().clone(),
            home_currency: family.home_currency().clone(),
            created_at: family.created_at(),
        }
    }
}

/// Fails when the invite has no raw token, i.e. it was rehydrated rather than just created:
/// only the creation response may reveal the bearer secret.
impl TryFrom<&InviteToken> for InviteResponse {
    type Error = DomainError;

    fn try_from(invite: &InviteToken) -> Result<Self, Self::Error> {
        let token = invite.token().ok_or_else(|| DomainError::Internal {
            message: "invite response requires a freshly created invite with its raw token"
                .to_owned(),
        })?;
        Ok(Self {
            token,
            family_id: invite.family_id(),
            role: invite.role(),
            permissions: invite.permissions().to_vec(),
            relationship: invite.relationship().cloned(),
            created_by: invite.created_by(),
            created_at: invite.created_at(),
            expires_at: invite.expires_at(),
        })
    }
}

impl From<&FamilyMember> for MemberResponse {
    fn from(member: &FamilyMember) -> Self {
        Self {
            id: member.id(),
            family_id: member.family_id(),
            user_id: member.user_id(),
            display_name: member.display_name().clone(),
            role: member.role(),
            permissions: member.permissions().to_vec(),
            relationship: member.relationship().cloned(),
            joined_at: member.joined_at(),
        }
    }
}

impl From<FamilySummary> for FamilySummaryDto {
    fn from(summary: FamilySummary) -> Self {
        Self {
            id: summary.id,
            name: summary.name,
            home_currency: summary.home_currency,
        }
    }
}

impl From<MemberSummary> for MemberSummaryDto {
    fn from(summary: MemberSummary) -> Self {
        Self {
            member_id: summary.member_id,
            role: summary.role,
            permissions: summary.permissions,
            display_name: summary.display_name,
        }
    }
}

impl From<UserFamilySummary> for UserFamilySummaryDto {
    fn from(summary: UserFamilySummary) -> Self {
        Self {
            family: summary.family.into(),
            membership: summary.membership.into(),
        }
    }
}
