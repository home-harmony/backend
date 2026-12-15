//! Wire DTOs of `planning_service` (ADR-0025; `SG-01..36` in `specs/domain/savings-goals.md`).

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use domain::{
    errors::DomainError,
    planning::{
        ContributionNote, GoalContribution, GoalIcon, GoalName, GoalPace, GoalProgress, GoalStatus,
        SavingsGoal,
    },
    shared_kernel::{
        AccountId, FamilyId, GoalContributionId, GoalId, HexColor, MemberId, NonNegativeMoney,
        PositiveMoney, TransactionId,
    },
};

/// Query parameters of `GET /goals/{id}/contributions`; validated by the handler.
#[derive(Debug, Clone, Deserialize)]
pub struct ListContributionsQuery {
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub limit: Option<String>,
}

/// Currency-tagged decimal amount in write requests (decimal string, ADR-0005).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MoneyInput {
    pub amount: String,
    pub currency: String,
}

/// Request body of `POST /goals` (`SG-01..06`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateGoalRequest {
    pub name: String,
    pub target_amount: MoneyInput,
    #[serde(default)]
    pub target_date: Option<NaiveDate>,
    #[serde(default)]
    pub linked_account_id: Option<AccountId>,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
}

/// Request body of `PUT /goals/{id}` (`SG-07..09`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateGoalRequest {
    pub name: String,
    pub target_amount: MoneyInput,
    #[serde(default)]
    pub target_date: Option<NaiveDate>,
    #[serde(default)]
    pub linked_account_id: Option<AccountId>,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub status: Option<GoalStatus>,
}

/// Request body of `POST /goals/{id}/contributions` (`SG-11..18`, `SG-22`, `SG-23`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordContributionRequest {
    pub amount: MoneyInput,
    pub contributed_date: NaiveDate,
    #[serde(default)]
    pub source_account_id: Option<AccountId>,
    #[serde(default)]
    pub note: Option<String>,
    pub idempotency_key: Uuid,
}

/// Wire representation of a [`SavingsGoal`] with derived progress (`SG-01`, `SG-24..29`, `SG-34`).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct GoalResponse {
    pub id: GoalId,
    pub family_id: FamilyId,
    pub name: GoalName,
    pub target_amount: PositiveMoney,
    pub target_date: Option<NaiveDate>,
    pub linked_account_id: Option<AccountId>,
    pub color: Option<HexColor>,
    pub icon: Option<GoalIcon>,
    pub status: GoalStatus,
    pub current_saved: NonNegativeMoney,
    pub progress_percent: String,
    pub pace: Option<GoalPace>,
    pub required_monthly_contribution: Option<NonNegativeMoney>,
    pub created_at: DateTime<Utc>,
    pub deleted_at: Option<DateTime<Utc>>,
}

/// Response body of `GET /goals` (no pagination).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ListGoalsResponse {
    pub items: Vec<GoalResponse>,
}

/// Wire representation of a [`GoalContribution`] (`SG-16`, `SG-22`, `SG-36`).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct GoalContributionResponse {
    pub id: GoalContributionId,
    pub goal_id: GoalId,
    pub amount: PositiveMoney,
    pub contributed_date: NaiveDate,
    pub source_account_id: Option<AccountId>,
    pub destination_account_id: Option<AccountId>,
    pub recorded_by: MemberId,
    pub note: Option<ContributionNote>,
    /// `"not_applicable"`, `"pending"`, `"ledgerized"` or `"failed"` (`SG-36`).
    pub ledger_status: &'static str,
    pub linked_transaction_id: Option<TransactionId>,
    pub reversed_at: Option<DateTime<Utc>>,
    pub reversed_by: Option<MemberId>,
    pub reversal_transaction_id: Option<TransactionId>,
    pub idempotency_key: Uuid,
    pub created_at: DateTime<Utc>,
}

impl GoalResponse {
    /// Builds a [`GoalResponse`] from `goal`, its persisted `current_saved`, and `today` (UTC).
    pub fn try_from_goal(
        goal: &SavingsGoal,
        current_saved: NonNegativeMoney,
        today: NaiveDate,
    ) -> Result<Self, DomainError> {
        let progress = GoalProgress::compute_from_saved(goal, current_saved, today)?;
        Ok(Self {
            id: goal.id(),
            family_id: goal.family_id(),
            name: goal.name().clone(),
            target_amount: goal.target_amount().clone(),
            target_date: goal.target_date(),
            linked_account_id: goal.linked_account_id(),
            color: goal.color().cloned(),
            icon: goal.icon().cloned(),
            status: goal.status(),
            current_saved: progress.current_saved,
            progress_percent: progress.progress_percent.to_string(),
            pace: progress.pace,
            required_monthly_contribution: progress.required_monthly_contribution,
            created_at: goal.created_at(),
            deleted_at: goal.deleted_at(),
        })
    }
}

impl From<&GoalContribution> for GoalContributionResponse {
    fn from(contribution: &GoalContribution) -> Self {
        Self {
            id: contribution.id(),
            goal_id: contribution.goal_id(),
            amount: contribution.amount().clone(),
            contributed_date: contribution.contributed_date(),
            source_account_id: contribution.source_account_id(),
            destination_account_id: contribution.destination_account_id(),
            recorded_by: contribution.recorded_by(),
            note: contribution.note().cloned(),
            ledger_status: contribution.ledger_status().as_str(),
            linked_transaction_id: contribution.linked_transaction_id(),
            reversed_at: contribution.reversed_at(),
            reversed_by: contribution.reversed_by(),
            reversal_transaction_id: contribution.reversal_transaction_id(),
            idempotency_key: contribution.idempotency_key(),
            created_at: contribution.created_at(),
        }
    }
}
