//! Ports owned by the Future Planning context (RPITIT static dispatch).

use std::future::Future;

use chrono::{DateTime, Utc};
use uuid::Uuid;

use super::{
    contribution::{ContributionIdempotencyPayload, GoalContribution},
    savings_goal::SavingsGoal,
    value_objects::GoalName,
};
use crate::{
    errors::DomainError,
    events::DomainEvent,
    ledger::AccountAccess,
    shared_kernel::{
        FamilyId, GoalContributionId, GoalId, TransactionId, money::NonNegativeMoney,
        ports::Updated,
    },
};

/// Whether `record_contribution` stored a new contribution or found an exact replay (`SG-22`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordContributionOutcome {
    Created(GoalContribution),
    Replayed(GoalContribution),
}

/// Keyset page request of `GET /goals/{id}/contributions`, newest first by id.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ContributionListFilter {
    /// Return contributions with `id < cursor`.
    pub cursor: Option<GoalContributionId>,
    /// Rows to fetch (the page size plus one to detect `has_more`).
    pub fetch_limit: u32,
}

/// A contribution that still needs its `transfer` row, with the goal's current name (`SG-36`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingContributionLedgerization {
    pub contribution: GoalContribution,
    pub goal_name: GoalName,
}

/// What one sweep run claimed (`SG-36`). Each republished contribution had
/// `ledger_attempts += 1`, `last_republished_at = now`; `newly_failed` got `ledger_failed_at = now`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ContributionSweepClaim {
    /// Unlinked contributions expecting a ledger row: republish `GoalContributionRecorded`.
    pub recorded: Vec<PendingContributionLedgerization>,
    /// Linked, reversed contributions without a reversal row: republish `GoalContributionReversed`.
    pub reversed: Vec<GoalContribution>,
    /// Contributions that reached `MAX_LEDGER_ATTEMPTS` in this run.
    pub newly_failed: Vec<GoalContributionId>,
}

/// Persistence of savings goals and their contributions (`SG-01..36`).
pub trait SavingsGoalRepository: Send + Sync {
    /// The goal `id` of `family_id`, soft-deleted included; `None` for another family's goal.
    fn find_by_id(
        &self,
        family_id: FamilyId,
        id: GoalId,
    ) -> impl Future<Output = Result<Option<SavingsGoal>, DomainError>> + Send;

    /// The non-deleted goal `id` of `family_id` paired with its `current_saved`; `None` if missing
    /// or soft-deleted.
    fn find_with_saved(
        &self,
        family_id: FamilyId,
        id: GoalId,
    ) -> impl Future<Output = Result<Option<(SavingsGoal, NonNegativeMoney)>, DomainError>> + Send;

    /// Non-deleted goals of `family_id` paired with their `current_saved`, ordered by
    /// `created_at ASC, id ASC`.
    fn list_for_family(
        &self,
        family_id: FamilyId,
    ) -> impl Future<Output = Result<Vec<(SavingsGoal, NonNegativeMoney)>, DomainError>> + Send;

    /// Stores a newly created goal.
    fn insert_new(
        &self,
        goal: &SavingsGoal,
    ) -> impl Future<Output = Result<(), DomainError>> + Send;

    /// Loads the goal (soft-deleted included) and its `current_saved` in a write transaction,
    /// applies `op`, and saves the updated goal. `GoalNotFound` when the family has no such goal.
    fn update<T, F>(
        &self,
        family_id: FamilyId,
        id: GoalId,
        op: F,
    ) -> impl Future<Output = Result<Updated<T>, DomainError>> + Send
    where
        T: Send,
        F: Fn(&mut SavingsGoal, &NonNegativeMoney) -> Result<(T, Vec<DomainEvent>), DomainError>
            + Send
            + Sync;

    /// Records a contribution in one write transaction: checks `(family_id, idempotency_key)` first
    /// (`SG-22`, Q12) and returns `Replayed` after
    /// [`GoalContribution::verify_idempotent_replay`] against `expected`; otherwise locks the goal,
    /// computes `current_saved`, loads any source and destination accounts (soft-deleted included),
    /// runs `op`, inserts the contribution, and persists the updated goal status.
    fn record_contribution<F>(
        &self,
        family_id: FamilyId,
        id: GoalId,
        idempotency_key: Uuid,
        expected: &ContributionIdempotencyPayload,
        op: F,
    ) -> impl Future<Output = Result<(RecordContributionOutcome, Vec<DomainEvent>), DomainError>> + Send
    where
        F: Fn(
                &mut SavingsGoal,
                &NonNegativeMoney,
                Option<&AccountAccess>,
                Option<&AccountAccess>,
            ) -> Result<(GoalContribution, Vec<DomainEvent>), DomainError>
            + Send
            + Sync;

    /// Reverses a contribution in one write transaction: `op` gets the goal, `current_saved`, the
    /// contribution, the id of the goal's latest non-reversed contribution, and the contribution's
    /// source account (soft-deleted included). A `contribution_id` of another goal is
    /// `GoalContributionNotFound` (`SG-20`).
    fn reverse_contribution<F>(
        &self,
        family_id: FamilyId,
        id: GoalId,
        contribution_id: GoalContributionId,
        op: F,
    ) -> impl Future<Output = Result<(GoalContribution, Vec<DomainEvent>), DomainError>> + Send
    where
        F: Fn(
                &mut SavingsGoal,
                &NonNegativeMoney,
                Option<GoalContributionId>,
                &mut GoalContribution,
                Option<&AccountAccess>,
            ) -> Result<Vec<DomainEvent>, DomainError>
            + Send
            + Sync;

    /// Contributions of one goal, newest first by id.
    fn list_contributions_keyset(
        &self,
        family_id: FamilyId,
        id: GoalId,
        filter: ContributionListFilter,
    ) -> impl Future<Output = Result<Vec<GoalContribution>, DomainError>> + Send;

    /// Stores the `transfer` row id once; later calls leave it unchanged. The first store resets
    /// the sweep bookkeeping (`SG-35`).
    fn link_contribution_transaction(
        &self,
        family_id: FamilyId,
        contribution_id: GoalContributionId,
        transaction_id: TransactionId,
    ) -> impl Future<Output = Result<(), DomainError>> + Send;

    /// Stores the `Reversal` row id once, as [`Self::link_contribution_transaction`] (`SG-35`).
    fn link_contribution_reversal_transaction(
        &self,
        family_id: FamilyId,
        contribution_id: GoalContributionId,
        reversal_transaction_id: TransactionId,
    ) -> impl Future<Output = Result<(), DomainError>> + Send;

    /// Claims contributions expecting a ledger row that the sweep must republish (`SG-36`).
    /// Bookkeeping-only contributions (`source_account_id` or `destination_account_id` NULL) are
    /// never candidates and never marked failed.
    fn claim_pending_ledgerization(
        &self,
        now: DateTime<Utc>,
        older_than: DateTime<Utc>,
        limit: u32,
    ) -> impl Future<Output = Result<ContributionSweepClaim, DomainError>> + Send;
}
