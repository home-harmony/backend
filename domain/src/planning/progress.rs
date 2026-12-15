//! Read-time goal progress, pace, and required monthly contribution (`SG-24..29`).

use chrono::{Datelike, Months, NaiveDate};
use rust_decimal::{Decimal, RoundingStrategy};

use super::{
    contribution::GoalContribution,
    savings_goal::SavingsGoal,
    value_objects::{GoalPace, GoalStatus},
};
use crate::{
    errors::DomainError,
    shared_kernel::{
        currency_code::CurrencyCode,
        money::{NonNegativeMoney, PositiveMoney},
    },
};

/// Derived progress metrics computed on read for a [`SavingsGoal`] (`SG-24..29`, `SG-34`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalProgress {
    pub current_saved: NonNegativeMoney,
    pub progress_percent: Decimal,
    pub pace: Option<GoalPace>,
    pub required_monthly_contribution: Option<NonNegativeMoney>,
}

impl GoalProgress {
    /// Computes progress from `goal`, its full list of `contributions`, and `today` (UTC)
    /// (`SG-24..29`). Non-reversed contributions are summed; reversed ones are excluded.
    pub fn compute_at(
        goal: &SavingsGoal,
        contributions: &[GoalContribution],
        today: NaiveDate,
    ) -> Result<Self, DomainError> {
        let mut total = Decimal::ZERO;
        for contribution in contributions {
            if contribution.is_reversed() {
                continue;
            }
            if contribution.amount().currency() != goal.currency() {
                return Err(DomainError::CurrencyMismatch {
                    expected: goal.currency().clone(),
                    actual: contribution.amount().currency().clone(),
                });
            }
            total = total.checked_add(contribution.amount().amount()).ok_or(
                DomainError::ArithmeticOverflow {
                    operation: "goal saved total",
                },
            )?;
        }
        let current_saved = non_negative_2dp(total, goal.currency())?;
        Self::compute_from_saved(goal, current_saved, today)
    }

    /// Computes progress when `current_saved` has already been summed by persistence (`SG-25..29`).
    pub fn compute_from_saved(
        goal: &SavingsGoal,
        current_saved: NonNegativeMoney,
        today: NaiveDate,
    ) -> Result<Self, DomainError> {
        if current_saved.currency() != goal.currency() {
            return Err(DomainError::CurrencyMismatch {
                expected: goal.currency().clone(),
                actual: current_saved.currency().clone(),
            });
        }
        let current_saved = non_negative_2dp(current_saved.amount(), goal.currency())?;
        let progress_percent = compute_progress_percent(&current_saved, goal.target_amount())?;
        let (pace, required_monthly_contribution) =
            compute_pace_and_monthly(goal, &current_saved, today)?;
        Ok(Self {
            current_saved,
            progress_percent,
            pace,
            required_monthly_contribution,
        })
    }
}

fn compute_progress_percent(
    current_saved: &NonNegativeMoney,
    target_amount: &PositiveMoney,
) -> Result<Decimal, DomainError> {
    let numerator = current_saved
        .amount()
        .checked_mul(Decimal::from(100))
        .ok_or(DomainError::ArithmeticOverflow {
            operation: "goal progress numerator",
        })?;
    let ratio =
        numerator
            .checked_div(target_amount.amount())
            .ok_or(DomainError::ArithmeticOverflow {
                operation: "goal progress division",
            })?;
    Ok(round_half_even_2dp(ratio))
}

fn compute_pace_and_monthly(
    goal: &SavingsGoal,
    current_saved: &NonNegativeMoney,
    today: NaiveDate,
) -> Result<(Option<GoalPace>, Option<NonNegativeMoney>), DomainError> {
    match goal.status() {
        GoalStatus::Cancelled => Ok((None, None)),
        GoalStatus::Achieved => {
            let zero = non_negative_2dp(Decimal::ZERO, goal.currency())?;
            Ok((Some(GoalPace::Achieved), goal.target_date().map(|_| zero)))
        }
        GoalStatus::InProgress => match goal.target_date() {
            None => Ok((Some(GoalPace::NoTargetDate), None)),
            Some(target_date) => {
                let pace = compute_linear_pace(goal, current_saved, today, target_date)?;
                let monthly = compute_required_monthly(goal, current_saved, today, target_date)?;
                Ok((Some(pace), Some(monthly)))
            }
        },
    }
}

/// Exact comparison without rounding (`SG-27`):
/// `current_saved >= target_amount * min(elapsed_days, total_days) / total_days`.
fn compute_linear_pace(
    goal: &SavingsGoal,
    current_saved: &NonNegativeMoney,
    today: NaiveDate,
    target_date: NaiveDate,
) -> Result<GoalPace, DomainError> {
    let creation_date = goal.created_at().date_naive();
    let total_days = (target_date - creation_date).num_days();
    let elapsed_days = (today - creation_date).num_days();
    if total_days <= 0 || elapsed_days >= total_days {
        return Ok(if current_saved.amount() >= goal.target_amount().amount() {
            GoalPace::OnTrack
        } else {
            GoalPace::Behind
        });
    }
    if elapsed_days <= 0 {
        return Ok(GoalPace::OnTrack);
    }
    let lhs = current_saved
        .amount()
        .checked_mul(Decimal::from(total_days))
        .ok_or(DomainError::ArithmeticOverflow {
            operation: "goal pace saved product",
        })?;
    let rhs = goal
        .target_amount()
        .amount()
        .checked_mul(Decimal::from(elapsed_days))
        .ok_or(DomainError::ArithmeticOverflow {
            operation: "goal pace expected product",
        })?;
    Ok(if lhs >= rhs {
        GoalPace::OnTrack
    } else {
        GoalPace::Behind
    })
}

fn compute_required_monthly(
    goal: &SavingsGoal,
    current_saved: &NonNegativeMoney,
    today: NaiveDate,
    target_date: NaiveDate,
) -> Result<NonNegativeMoney, DomainError> {
    let remaining = (goal.target_amount().amount() - current_saved.amount()).max(Decimal::ZERO);
    let months = months_left(today, target_date);
    let raw = if months == 0 {
        remaining
    } else {
        remaining
            .checked_div(Decimal::from(months))
            .ok_or(DomainError::ArithmeticOverflow {
                operation: "goal required monthly division",
            })?
    };
    non_negative_2dp(round_half_even_2dp(raw), goal.currency())
}

/// Largest `n >= 0` with `add_months(today, n) <= target_date`, clamping to month end (`SG-28`,
/// `SG-29`).
fn months_left(today: NaiveDate, target_date: NaiveDate) -> u32 {
    if target_date <= today {
        return 0;
    }
    let diff = (target_date.year() - today.year()) * 12
        + (i32::try_from(target_date.month()).unwrap_or(0)
            - i32::try_from(today.month()).unwrap_or(0));
    let Ok(approx) = u32::try_from(diff) else {
        return 0;
    };
    if approx == 0 {
        return 0;
    }
    match today.checked_add_months(Months::new(approx)) {
        Some(added) if added <= target_date => approx,
        _ => approx - 1,
    }
}

fn round_half_even_2dp(value: Decimal) -> Decimal {
    let mut rounded = value.round_dp_with_strategy(2, RoundingStrategy::MidpointNearestEven);
    rounded.rescale(2);
    rounded
}

fn non_negative_2dp(
    amount: Decimal,
    currency: &CurrencyCode,
) -> Result<NonNegativeMoney, DomainError> {
    let mut normalized = amount.normalize();
    if normalized.scale() < 2 {
        normalized.rescale(2);
    }
    NonNegativeMoney::new(normalized, currency.clone())
}
