//! `GoalContribution`: one savings deposit toward a `SavingsGoal` (`SG-11..23`, `SG-35`,
//! `SG-36`). Append-only apart from its reversal and ledger sync bookkeeping.

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{
    events::PlanningEvent,
    value_objects::{ContributionNote, GoalName},
};
use crate::{
    errors::DomainError,
    events::DomainEvent,
    shared_kernel::{
        ids::{AccountId, FamilyId, GoalContributionId, GoalId, MemberId, TransactionId},
        money::PositiveMoney,
    },
};

/// Sweep republishes of one contribution before it is marked `failed` (`SG-36`).
pub const MAX_LEDGER_ATTEMPTS: u16 = 8;

/// Ledger sync state of a contribution (`SG-36`): wire `"not_applicable"`, `"pending"`,
/// `"ledgerized"`, or `"failed"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContributionLedgerStatus {
    NotApplicable,
    Pending,
    Ledgerized,
    Failed,
}

impl ContributionLedgerStatus {
    /// Wire value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotApplicable => "not_applicable",
            Self::Pending => "pending",
            Self::Ledgerized => "ledgerized",
            Self::Failed => "failed",
        }
    }
}

/// Persisted state of a contribution, for [`GoalContribution::reconstitute`].
#[derive(Debug, Clone)]
pub struct GoalContributionParams {
    pub id: GoalContributionId,
    pub goal_id: GoalId,
    pub family_id: FamilyId,
    pub amount: PositiveMoney,
    pub contributed_date: NaiveDate,
    pub source_account_id: Option<AccountId>,
    pub destination_account_id: Option<AccountId>,
    pub recorded_by: MemberId,
    pub note: Option<ContributionNote>,
    pub linked_transaction_id: Option<TransactionId>,
    pub idempotency_key: Uuid,
    pub created_at: DateTime<Utc>,
    pub reversed_at: Option<DateTime<Utc>>,
    pub reversed_by: Option<MemberId>,
    pub reversal_transaction_id: Option<TransactionId>,
    pub ledger_attempts: u16,
    pub ledger_failed_at: Option<DateTime<Utc>>,
}

/// What a replay of `POST /goals/{id}/contributions` must match to return the stored
/// contribution (`SG-22`, `SG-23`); any difference is `409 IDEMPOTENCY_CONFLICT`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContributionIdempotencyPayload {
    pub goal_id: GoalId,
    pub recorded_by: MemberId,
    pub amount: PositiveMoney,
    pub contributed_date: NaiveDate,
    pub source_account_id: Option<AccountId>,
    pub note: Option<ContributionNote>,
}

/// One recorded contribution toward a savings goal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GoalContribution {
    id: GoalContributionId,
    goal_id: GoalId,
    family_id: FamilyId,
    amount: PositiveMoney,
    contributed_date: NaiveDate,
    source_account_id: Option<AccountId>,
    destination_account_id: Option<AccountId>,
    recorded_by: MemberId,
    note: Option<ContributionNote>,
    linked_transaction_id: Option<TransactionId>,
    idempotency_key: Uuid,
    created_at: DateTime<Utc>,
    reversed_at: Option<DateTime<Utc>>,
    reversed_by: Option<MemberId>,
    reversal_transaction_id: Option<TransactionId>,
    ledger_attempts: u16,
    ledger_failed_at: Option<DateTime<Utc>>,
}

impl GoalContribution {
    /// Rebuilds a stored contribution.
    #[must_use]
    pub fn reconstitute(params: GoalContributionParams) -> Self {
        Self {
            id: params.id,
            goal_id: params.goal_id,
            family_id: params.family_id,
            amount: params.amount,
            contributed_date: params.contributed_date,
            source_account_id: params.source_account_id,
            destination_account_id: params.destination_account_id,
            recorded_by: params.recorded_by,
            note: params.note,
            linked_transaction_id: params.linked_transaction_id,
            idempotency_key: params.idempotency_key,
            created_at: params.created_at,
            reversed_at: params.reversed_at,
            reversed_by: params.reversed_by,
            reversal_transaction_id: params.reversal_transaction_id,
            ledger_attempts: params.ledger_attempts,
            ledger_failed_at: params.ledger_failed_at,
        }
    }

    /// `Ok` when `expected` is an exact replay of this contribution (`SG-22`, `SG-23`).
    pub fn verify_idempotent_replay(
        &self,
        expected: &ContributionIdempotencyPayload,
    ) -> Result<(), DomainError> {
        let matches = self.goal_id == expected.goal_id
            && self.recorded_by == expected.recorded_by
            && self.amount == expected.amount
            && self.contributed_date == expected.contributed_date
            && self.source_account_id == expected.source_account_id
            && self.note == expected.note;
        if matches {
            Ok(())
        } else {
            Err(DomainError::IdempotencyConflict {
                idempotency_key: self.idempotency_key,
            })
        }
    }

    /// `true` when both `source_account_id` and `destination_account_id` were set at record time,
    /// meaning `ledger_events` writes a `transfer` row and the sweep tracks it (`SG-17`, `SG-36`).
    #[must_use]
    pub const fn expects_ledger_row(&self) -> bool {
        self.source_account_id.is_some() && self.destination_account_id.is_some()
    }

    /// `"not_applicable"` when no ledger row is expected; otherwise `"failed"` if
    /// `ledger_failed_at` is set, else `"ledgerized"` if `linked_transaction_id` is set, else
    /// `"pending"` (`SG-36`).
    #[must_use]
    pub const fn ledger_status(&self) -> ContributionLedgerStatus {
        if !self.expects_ledger_row() {
            ContributionLedgerStatus::NotApplicable
        } else if self.ledger_failed_at.is_some() {
            ContributionLedgerStatus::Failed
        } else if self.linked_transaction_id.is_some() {
            ContributionLedgerStatus::Ledgerized
        } else {
            ContributionLedgerStatus::Pending
        }
    }

    /// Rebuilds `GoalContributionRecorded` for a sweep republish (`SG-36`).
    #[must_use]
    pub fn to_recorded_event(&self, goal_name: &GoalName, now: DateTime<Utc>) -> DomainEvent {
        PlanningEvent::GoalContributionRecorded {
            family_id: self.family_id,
            goal_id: self.goal_id,
            goal_name: goal_name.clone(),
            contribution_id: self.id,
            source_account_id: self.source_account_id,
            destination_account_id: self.destination_account_id,
            amount: self.amount.clone(),
            contributed_date: self.contributed_date,
            recorded_by: self.recorded_by,
            occurred_at: now,
        }
        .into()
    }

    /// Rebuilds `GoalContributionReversed` if this contribution has been reversed (`SG-21`,
    /// `SG-36`).
    #[must_use]
    pub fn to_reversed_event(&self) -> Option<DomainEvent> {
        let (Some(reversed_at), Some(reversed_by)) = (self.reversed_at, self.reversed_by) else {
            return None;
        };
        Some(
            PlanningEvent::GoalContributionReversed {
                family_id: self.family_id,
                goal_id: self.goal_id,
                contribution_id: self.id,
                source_account_id: self.source_account_id,
                destination_account_id: self.destination_account_id,
                reversed_by,
                occurred_at: reversed_at,
            }
            .into(),
        )
    }

    pub(super) fn mark_reversed(&mut self, reversed_at: DateTime<Utc>, reversed_by: MemberId) {
        self.reversed_at = Some(reversed_at);
        self.reversed_by = Some(reversed_by);
    }

    #[must_use]
    pub const fn id(&self) -> GoalContributionId {
        self.id
    }

    #[must_use]
    pub const fn goal_id(&self) -> GoalId {
        self.goal_id
    }

    #[must_use]
    pub const fn family_id(&self) -> FamilyId {
        self.family_id
    }

    #[must_use]
    pub const fn amount(&self) -> &PositiveMoney {
        &self.amount
    }

    #[must_use]
    pub const fn contributed_date(&self) -> NaiveDate {
        self.contributed_date
    }

    #[must_use]
    pub const fn source_account_id(&self) -> Option<AccountId> {
        self.source_account_id
    }

    #[must_use]
    pub const fn destination_account_id(&self) -> Option<AccountId> {
        self.destination_account_id
    }

    #[must_use]
    pub const fn recorded_by(&self) -> MemberId {
        self.recorded_by
    }

    #[must_use]
    pub const fn note(&self) -> Option<&ContributionNote> {
        self.note.as_ref()
    }

    #[must_use]
    pub const fn linked_transaction_id(&self) -> Option<TransactionId> {
        self.linked_transaction_id
    }

    #[must_use]
    pub const fn idempotency_key(&self) -> Uuid {
        self.idempotency_key
    }

    #[must_use]
    pub const fn created_at(&self) -> DateTime<Utc> {
        self.created_at
    }

    #[must_use]
    pub const fn reversed_at(&self) -> Option<DateTime<Utc>> {
        self.reversed_at
    }

    #[must_use]
    pub const fn reversed_by(&self) -> Option<MemberId> {
        self.reversed_by
    }

    #[must_use]
    pub const fn reversal_transaction_id(&self) -> Option<TransactionId> {
        self.reversal_transaction_id
    }

    #[must_use]
    pub const fn ledger_attempts(&self) -> u16 {
        self.ledger_attempts
    }

    #[must_use]
    pub const fn ledger_failed_at(&self) -> Option<DateTime<Utc>> {
        self.ledger_failed_at
    }

    #[must_use]
    pub const fn is_reversed(&self) -> bool {
        self.reversed_at.is_some()
    }
}
