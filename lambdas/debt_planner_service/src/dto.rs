//! Wire DTOs for Debt Planner HTTP endpoints (`/loan-kinds`).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use domain::{
    debt::{LoanKind, LoanKindName},
    shared_kernel::{FamilyId, LoanKindId},
};

/// Query parameters for `GET /loan-kinds`.
#[derive(Debug, Clone, Deserialize)]
pub struct ListLoanKindsQuery {
    #[serde(default)]
    pub include_deleted: bool,
}

/// Request body for `POST /loan-kinds`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateLoanKindRequest {
    pub name: String,
}

/// Request body for `PUT /loan-kinds/{id}`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateLoanKindRequest {
    pub name: String,
}

/// Wire response representing a system or family-defined [`LoanKind`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LoanKindResponse {
    pub id: LoanKindId,
    pub family_id: Option<FamilyId>,
    pub is_system: bool,
    pub code: String,
    pub name: LoanKindName,
    pub deleted_at: Option<DateTime<Utc>>,
}

/// Response body for `GET /loan-kinds` (`200 OK`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ListLoanKindsResponse {
    pub items: Vec<LoanKindResponse>,
}

impl From<&LoanKind> for LoanKindResponse {
    fn from(kind: &LoanKind) -> Self {
        Self {
            id: kind.id(),
            family_id: kind.family_id(),
            is_system: kind.is_system(),
            code: kind.code().to_owned(),
            name: kind.name().clone(),
            deleted_at: kind.deleted_at(),
        }
    }
}
