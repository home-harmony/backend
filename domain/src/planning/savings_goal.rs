//! `SavingsGoal` aggregate root (`SG-01..21`, `SG-31..33`, `S6-P0-11`, `S6-P0-12`).
//!
//! # Invariants
//! - Create, update and soft-delete require `ManageGoals`; contributions and reversals require
//!   `ContributeToGoal` plus ledger recording rights on any source account (`SG-31..33`).
//! - The goal currency (`target_amount.currency`) is fixed at creation; any linked account and
//!   every contribution must use it (`SG-05`, `SG-07`, `SG-12`).
//! - Stored `status` is `in_progress` / `achieved` / `cancelled`: `achieved` ⇔
//!   `current_saved >= target_amount` for non-cancelled goals; `cancelled` is terminal (`SG-08`,
//!   `SG-09`, `SG-18`, `SG-19`).
//! - Only the latest non-reversed contribution can be reversed (`SG-20`).
//! - The aggregate never reads the clock: every lifecycle method takes `now`.

use chrono::{DateTime, NaiveDate, SubsecRound, TimeDelta, Utc};
use uuid::Uuid;

use super::{
    contribution::{GoalContribution, GoalContributionParams},
    errors::PlanningError,
    value_objects::{ContributionNote, GoalIcon, GoalName, GoalStatus},
};
use crate::{
    errors::DomainError,
    events::DomainEvent,
    ledger::{AccountAccess, authorize_account_recording},
    shared_kernel::{
        authz::{FamilyActor, FamilyMemberCapability},
        currency_code::CurrencyCode,
        hex_color::HexColor,
        ids::{AccountId, FamilyId, GoalContributionId, GoalId},
        money::{NonNegativeMoney, PositiveMoney, SignedMoney},
    },
};

const TIMESTAMPTZ_SUBSEC_DIGITS: u16 = 6;

/// Unvalidated fields for creating a [`SavingsGoal`] (`POST /goals`).
#[derive(Debug, Clone)]
pub struct CreateGoalInput {
    pub name: String,
    pub target_amount: SignedMoney,
    pub target_date: Option<NaiveDate>,
    pub linked_account_id: Option<AccountId>,
    pub color: Option<String>,
    pub icon: Option<String>,
}

/// Unvalidated fields for replacing a [`SavingsGoal`] (`PUT /goals/{id}`).
#[derive(Debug, Clone)]
pub struct UpdateGoalInput {
    pub name: String,
    pub target_amount: SignedMoney,
    pub target_date: Option<NaiveDate>,
    pub linked_account_id: Option<AccountId>,
    pub color: Option<String>,
    pub icon: Option<String>,
    pub status: Option<GoalStatus>,
}

/// Input for recording a contribution toward a [`SavingsGoal`] (`POST /goals/{id}/contributions`).
#[derive(Debug, Clone)]
pub struct RecordContributionInput {
    pub amount: SignedMoney,
    pub contributed_date: NaiveDate,
    pub source_account_id: Option<AccountId>,
    pub note: Option<String>,
    pub idempotency_key: Uuid,
}

/// Persisted state of a goal, for [`SavingsGoal::reconstitute`].
#[derive(Debug, Clone)]
pub struct SavingsGoalParams {
    pub id: GoalId,
    pub family_id: FamilyId,
    pub name: GoalName,
    pub target_amount: PositiveMoney,
    pub target_date: Option<NaiveDate>,
    pub linked_account_id: Option<AccountId>,
    pub color: Option<HexColor>,
    pub icon: Option<GoalIcon>,
    pub status: GoalStatus,
    pub created_at: DateTime<Utc>,
    pub deleted_at: Option<DateTime<Utc>>,
}

/// A family savings goal (`planning_savings_goals`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavingsGoal {
    id: GoalId,
    family_id: FamilyId,
    name: GoalName,
    target_amount: PositiveMoney,
    target_date: Option<NaiveDate>,
    linked_account_id: Option<AccountId>,
    color: Option<HexColor>,
    icon: Option<GoalIcon>,
    status: GoalStatus,
    created_at: DateTime<Utc>,
    deleted_at: Option<DateTime<Utc>>,
}

struct ValidatedGoalFields {
    name: GoalName,
    target_amount: PositiveMoney,
    color: Option<HexColor>,
    icon: Option<GoalIcon>,
}

impl SavingsGoal {
    /// Rebuilds a stored goal.
    #[must_use]
    pub fn reconstitute(params: SavingsGoalParams) -> Self {
        Self {
            id: params.id,
            family_id: params.family_id,
            name: params.name,
            target_amount: params.target_amount,
            target_date: params.target_date,
            linked_account_id: params.linked_account_id,
            color: params.color,
            icon: params.icon,
            status: params.status,
            created_at: params.created_at.trunc_subsecs(TIMESTAMPTZ_SUBSEC_DIGITS),
            deleted_at: params
                .deleted_at
                .map(|dt| dt.trunc_subsecs(TIMESTAMPTZ_SUBSEC_DIGITS)),
        }
    }

    /// Creates a new savings goal (`SG-01..06`, `SG-31`). Emits no event.
    pub fn create_at(
        family_id: FamilyId,
        actor: FamilyActor,
        input: CreateGoalInput,
        linked_account: Option<&AccountAccess>,
        now: DateTime<Utc>,
    ) -> Result<Self, DomainError> {
        actor.require(FamilyMemberCapability::ManageGoals)?;
        let validated =
            validate_goal_fields(input.name, input.target_amount, input.color, input.icon)?;
        validate_target_date(input.target_date, now.date_naive())?;
        if let Some(account_id) = input.linked_account_id {
            validate_linked_account(
                account_id,
                linked_account,
                validated.target_amount.currency(),
            )?;
        }
        Ok(Self {
            id: GoalId::new_v4(),
            family_id,
            name: validated.name,
            target_amount: validated.target_amount,
            target_date: input.target_date,
            linked_account_id: input.linked_account_id,
            color: validated.color,
            icon: validated.icon,
            status: GoalStatus::InProgress,
            created_at: now.trunc_subsecs(TIMESTAMPTZ_SUBSEC_DIGITS),
            deleted_at: None,
        })
    }

    /// Replaces the editable fields and re-evaluates `in_progress` / `achieved` (`SG-07..09`,
    /// `SG-31`). Emits no event.
    pub fn update_at(
        &mut self,
        actor: FamilyActor,
        input: UpdateGoalInput,
        current_saved: &NonNegativeMoney,
        linked_account: Option<&AccountAccess>,
        now: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        actor.require(FamilyMemberCapability::ManageGoals)?;
        self.ensure_not_deleted()?;
        if self.status == GoalStatus::Cancelled {
            return Err(PlanningError::GoalNotActive {
                goal_id: self.id,
                status: self.status,
            }
            .into());
        }
        let next_status = resolve_update_status(self.status, input.status)?;
        let validated =
            validate_goal_fields(input.name, input.target_amount, input.color, input.icon)?;
        ensure_same_currency(self.currency(), validated.target_amount.currency())?;
        ensure_same_currency(self.currency(), current_saved.currency())?;
        if input.target_date != self.target_date {
            validate_target_date(input.target_date, now.date_naive())?;
        }
        if input.linked_account_id != self.linked_account_id
            && let Some(account_id) = input.linked_account_id
        {
            validate_linked_account(account_id, linked_account, self.currency())?;
        }

        self.name = validated.name;
        self.target_amount = validated.target_amount;
        self.target_date = input.target_date;
        self.linked_account_id = input.linked_account_id;
        self.color = validated.color;
        self.icon = validated.icon;
        self.status = match next_status {
            GoalStatus::Cancelled => GoalStatus::Cancelled,
            _ if current_saved.amount() >= self.target_amount.amount() => GoalStatus::Achieved,
            _ => GoalStatus::InProgress,
        };
        Ok(())
    }

    /// Soft-deletes the goal; its contributions are kept (`SG-10`, `SG-31`). Emits no event.
    pub fn soft_delete_at(
        &mut self,
        actor: FamilyActor,
        now: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        actor.require(FamilyMemberCapability::ManageGoals)?;
        self.ensure_not_deleted()?;
        self.deleted_at = Some(now.trunc_subsecs(TIMESTAMPTZ_SUBSEC_DIGITS));
        Ok(())
    }

    /// Records a contribution toward this goal (`SG-11..18`, `SG-32`).
    ///
    /// Check order: authorization (`ContributeToGoal` + account rights) → goal exists →
    /// goal active → amount/currency → date → source account, then goal account → note.
    pub fn record_contribution_at(
        &mut self,
        actor: FamilyActor,
        current_saved: &NonNegativeMoney,
        source_account: Option<&AccountAccess>,
        destination_account: Option<&AccountAccess>,
        input: RecordContributionInput,
        now: DateTime<Utc>,
    ) -> Result<(GoalContribution, Vec<DomainEvent>), DomainError> {
        authorize_contribution_source(actor, input.source_account_id, source_account)?;
        self.ensure_not_deleted()?;
        self.ensure_accepts_contributions()?;
        let amount = PositiveMoney::try_from(input.amount)?;
        ensure_same_currency(self.currency(), amount.currency())?;
        ensure_same_currency(self.currency(), current_saved.currency())?;
        self.validate_contributed_date(input.contributed_date, now)?;
        validate_contribution_accounts(
            self.currency(),
            input.source_account_id,
            source_account,
            self.linked_account_id,
            destination_account,
        )?;
        let note = ContributionNote::parse_optional(input.note)?;

        let new_saved = current_saved.add_positive(&amount)?;
        if self.status == GoalStatus::InProgress
            && new_saved.amount() >= self.target_amount.amount()
        {
            self.status = GoalStatus::Achieved;
        }
        let occurred_at = now.trunc_subsecs(TIMESTAMPTZ_SUBSEC_DIGITS);
        let contribution = GoalContribution::reconstitute(GoalContributionParams {
            id: GoalContributionId::now_v7(),
            goal_id: self.id,
            family_id: self.family_id,
            amount: amount.clone(),
            contributed_date: input.contributed_date,
            source_account_id: input.source_account_id,
            destination_account_id: self.linked_account_id,
            recorded_by: actor.member_id(),
            note,
            linked_transaction_id: None,
            idempotency_key: input.idempotency_key,
            created_at: occurred_at,
            reversed_at: None,
            reversed_by: None,
            reversal_transaction_id: None,
            ledger_attempts: 0,
            ledger_failed_at: None,
        });
        let event = contribution.to_recorded_event(&self.name, occurred_at);
        Ok((contribution, vec![event]))
    }

    /// Reverses the latest non-reversed contribution (`SG-19..21`, `SG-33`).
    pub fn reverse_contribution_at(
        &mut self,
        actor: FamilyActor,
        current_saved: &NonNegativeMoney,
        latest_non_reversed_id: Option<GoalContributionId>,
        contribution: &mut GoalContribution,
        source_account: Option<&AccountAccess>,
        now: DateTime<Utc>,
    ) -> Result<Vec<DomainEvent>, DomainError> {
        authorize_contribution_source(actor, contribution.source_account_id(), source_account)?;
        self.ensure_not_deleted()?;
        if contribution.goal_id() != self.id || contribution.family_id() != self.family_id {
            return Err(PlanningError::GoalContributionNotFound {
                contribution_id: contribution.id(),
            }
            .into());
        }
        if contribution.is_reversed() || latest_non_reversed_id != Some(contribution.id()) {
            return Err(PlanningError::GoalContributionNotReversible {
                contribution_id: contribution.id(),
            }
            .into());
        }
        ensure_same_currency(self.currency(), current_saved.currency())?;
        let new_saved =
            current_saved.checked_sub(&contribution.amount().clone().into_non_negative())?;
        let reversed_at = now.trunc_subsecs(TIMESTAMPTZ_SUBSEC_DIGITS);
        contribution.mark_reversed(reversed_at, actor.member_id());
        if self.status == GoalStatus::Achieved && new_saved.amount() < self.target_amount.amount() {
            self.status = GoalStatus::InProgress;
        }
        let Some(event) = contribution.to_reversed_event() else {
            return Err(DomainError::Internal {
                message: "reversed contribution missing reversal timestamp".to_owned(),
            });
        };
        Ok(vec![event])
    }

    /// `Err(GoalNotFound)` when soft-deleted (`SG-10`).
    pub fn ensure_not_deleted(&self) -> Result<(), DomainError> {
        if self.deleted_at.is_some() {
            return Err(PlanningError::GoalNotFound { goal_id: self.id }.into());
        }
        Ok(())
    }

    fn ensure_accepts_contributions(&self) -> Result<(), DomainError> {
        if self.status == GoalStatus::Cancelled {
            return Err(PlanningError::GoalNotActive {
                goal_id: self.id,
                status: self.status,
            }
            .into());
        }
        Ok(())
    }

    fn validate_contributed_date(
        &self,
        contributed_date: NaiveDate,
        now: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        let earliest = self.created_at.date_naive();
        let latest = (now + TimeDelta::days(1)).date_naive();
        if contributed_date < earliest || contributed_date > latest {
            return Err(PlanningError::InvalidContributionDate {
                contributed_date,
                earliest,
                latest,
            }
            .into());
        }
        Ok(())
    }

    #[must_use]
    pub const fn id(&self) -> GoalId {
        self.id
    }

    #[must_use]
    pub const fn family_id(&self) -> FamilyId {
        self.family_id
    }

    #[must_use]
    pub const fn name(&self) -> &GoalName {
        &self.name
    }

    #[must_use]
    pub const fn target_amount(&self) -> &PositiveMoney {
        &self.target_amount
    }

    #[must_use]
    pub const fn currency(&self) -> &CurrencyCode {
        self.target_amount.currency()
    }

    #[must_use]
    pub const fn target_date(&self) -> Option<NaiveDate> {
        self.target_date
    }

    #[must_use]
    pub const fn linked_account_id(&self) -> Option<AccountId> {
        self.linked_account_id
    }

    #[must_use]
    pub const fn color(&self) -> Option<&HexColor> {
        self.color.as_ref()
    }

    #[must_use]
    pub const fn icon(&self) -> Option<&GoalIcon> {
        self.icon.as_ref()
    }

    #[must_use]
    pub const fn status(&self) -> GoalStatus {
        self.status
    }

    #[must_use]
    pub const fn created_at(&self) -> DateTime<Utc> {
        self.created_at
    }

    #[must_use]
    pub const fn deleted_at(&self) -> Option<DateTime<Utc>> {
        self.deleted_at
    }

    #[must_use]
    pub const fn is_deleted(&self) -> bool {
        self.deleted_at.is_some()
    }
}

fn validate_goal_fields(
    raw_name: String,
    raw_target: SignedMoney,
    raw_color: Option<String>,
    raw_icon: Option<String>,
) -> Result<ValidatedGoalFields, DomainError> {
    let name = GoalName::try_new(raw_name)?;
    let target_amount = PositiveMoney::try_from(raw_target)?;
    let color = raw_color.map(HexColor::try_new).transpose()?;
    let icon = raw_icon.map(GoalIcon::try_new).transpose()?;
    Ok(ValidatedGoalFields {
        name,
        target_amount,
        color,
        icon,
    })
}

fn validate_target_date(
    target_date: Option<NaiveDate>,
    today: NaiveDate,
) -> Result<(), DomainError> {
    if let Some(date) = target_date
        && date < today
    {
        return Err(PlanningError::InvalidTargetDate {
            target_date: date,
            earliest: today,
        }
        .into());
    }
    Ok(())
}

fn resolve_update_status(
    current: GoalStatus,
    requested: Option<GoalStatus>,
) -> Result<GoalStatus, DomainError> {
    match requested {
        None => Ok(current),
        Some(status) if status == current || status == GoalStatus::Cancelled => Ok(status),
        Some(to) => Err(PlanningError::InvalidGoalStatusTransition { from: current, to }.into()),
    }
}

fn validate_linked_account(
    account_id: AccountId,
    account: Option<&AccountAccess>,
    currency: &CurrencyCode,
) -> Result<(), DomainError> {
    let Some(account) = account.filter(|acc| acc.account_id == account_id) else {
        return Err(DomainError::AccountNotFound { account_id });
    };
    if account.is_deleted {
        return Err(DomainError::AccountDeleted { account_id });
    }
    ensure_same_currency(currency, &account.currency)
}

fn authorize_contribution_source(
    actor: FamilyActor,
    source_account_id: Option<AccountId>,
    source_account: Option<&AccountAccess>,
) -> Result<(), DomainError> {
    actor.require(FamilyMemberCapability::ContributeToGoal)?;
    let Some(src_id) = source_account_id else {
        return Ok(());
    };
    if let Some(src) = source_account.filter(|acc| acc.account_id == src_id) {
        return authorize_account_recording(actor, src);
    }
    if actor.can(FamilyMemberCapability::RecordAnyTransaction) {
        Ok(())
    } else {
        Err(DomainError::InsufficientRole { role: actor.role() })
    }
}

fn validate_contribution_accounts(
    goal_currency: &CurrencyCode,
    source_account_id: Option<AccountId>,
    source_account: Option<&AccountAccess>,
    destination_account_id: Option<AccountId>,
    destination_account: Option<&AccountAccess>,
) -> Result<(), DomainError> {
    if let Some(src_id) = source_account_id {
        validate_linked_account(src_id, source_account, goal_currency)?;
        if destination_account_id == Some(src_id) {
            return Err(DomainError::SameAccountTransfer { account_id: src_id });
        }
    }
    if let Some(dest_id) = destination_account_id {
        validate_linked_account(dest_id, destination_account, goal_currency)?;
    }
    Ok(())
}

fn ensure_same_currency(expected: &CurrencyCode, actual: &CurrencyCode) -> Result<(), DomainError> {
    if expected != actual {
        return Err(DomainError::CurrencyMismatch {
            expected: expected.clone(),
            actual: actual.clone(),
        });
    }
    Ok(())
}
