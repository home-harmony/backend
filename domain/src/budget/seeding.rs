//! Pure domain draft-seeding service (`seed_draft`, `BG-01..03`, `BG-06`, `BG-33..35`, `S6-P0-7`).
//!
//! Shared by `POST /budget/{year}/{month}` today and the 1st-of-month scheduler in Sprint 7.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use chrono::{DateTime, Utc};
use rust_decimal::{Decimal, RoundingStrategy};

use super::{
    errors::BudgetError,
    events::BudgetEvent,
    monthly_budget::{BudgetEnvelope, MonthlyBudget, MonthlyBudgetParams},
    value_objects::{BudgetStatus, DEFAULT_ALERT_THRESHOLD_PERCENT, EnvelopeKind},
};
use crate::{
    errors::DomainError,
    events::DomainEvent,
    recurring::{PaymentFrequency, RecurringPayment},
    shared_kernel::{
        BudgetId, CategoryId, CurrencyCode, FamilyActor, FamilyId, FamilyMemberCapability,
        NonNegativeMoney, YearMonth,
    },
};

/// Inputs to [`seed_draft`].
pub struct SeedDraftInput<'a> {
    pub family_id: FamilyId,
    pub actor: FamilyActor,
    pub year_month: YearMonth,
    pub home_currency: &'a CurrencyCode,
    /// Recurring payments of `family_id` (filtered to active, non-deleted, scheduled).
    pub recurring_payments: &'a [RecurringPayment],
    /// Category display names used to sort committed envelopes (`BG-01`, `BG-33`).
    pub category_names: &'a HashMap<CategoryId, String>,
    /// Seeding-day FX rates (`quote_currency -> rate` where `1 quote = rate home_currency`).
    pub rates: &'a BTreeMap<CurrencyCode, Decimal>,
    /// Previous calendar month's budget (`draft` or `active`, `BG-02`, `BG-34`), if any.
    pub previous_budget: Option<&'a MonthlyBudget>,
    pub now: DateTime<Utc>,
}

/// Builds a new draft [`MonthlyBudget`] and emits `[BudgetDraftCreated]` (`BG-01..03`, `BG-06`,
/// `BG-33..35`).
pub fn seed_draft(
    input: &SeedDraftInput<'_>,
) -> Result<(MonthlyBudget, Vec<DomainEvent>), DomainError> {
    input.actor.require(FamilyMemberCapability::ManageBudget)?;
    let scheduled = active_scheduled_for_family(input.family_id, input.recurring_payments);
    ensure_required_rates(input.home_currency, &scheduled, input.rates)?;

    let committed = build_committed_envelopes(
        input.home_currency,
        &scheduled,
        input.category_names,
        input.rates,
    )?;
    let committed_categories: HashSet<CategoryId> =
        committed.iter().map(BudgetEnvelope::category_id).collect();
    let discretionary = copy_previous_discretionary(
        input.previous_budget,
        &committed_categories,
        input.category_names,
        committed.len(),
    )?;

    let mut envelopes = committed;
    envelopes.extend(discretionary);
    let total_income_expected = match input.previous_budget {
        Some(prev) => prev.total_income_expected().clone(),
        None => NonNegativeMoney::new(Decimal::new(0, 2), input.home_currency.clone())?,
    };

    let budget_id = BudgetId::new_v4();
    let budget = MonthlyBudget::reconstitute(MonthlyBudgetParams {
        id: budget_id,
        family_id: input.family_id,
        year_month: input.year_month,
        total_income_expected,
        status: BudgetStatus::Draft,
        envelopes,
        created_at: input.now,
        created_by: input.actor.member_id(),
        approved_at: None,
        approved_by: None,
    });
    let event = BudgetEvent::BudgetDraftCreated {
        family_id: input.family_id,
        budget_id,
        year_month: input.year_month,
        created_by: input.actor.member_id(),
        occurred_at: input.now,
    }
    .into();
    Ok((budget, vec![event]))
}

fn active_scheduled_for_family(
    family_id: FamilyId,
    items: &[RecurringPayment],
) -> Vec<&RecurringPayment> {
    items
        .iter()
        .filter(|item| {
            item.family_id() == family_id
                && item.is_active()
                && !item.is_deleted()
                && item.schedule().frequency() != PaymentFrequency::Irregular
        })
        .collect()
}

fn ensure_required_rates(
    home_currency: &CurrencyCode,
    items: &[&RecurringPayment],
    rates: &BTreeMap<CurrencyCode, Decimal>,
) -> Result<(), DomainError> {
    let missing: BTreeSet<String> = items
        .iter()
        .map(|item| item.amount().currency())
        .filter(|currency| *currency != home_currency)
        .filter(|currency| !rates.get(*currency).is_some_and(|r| *r > Decimal::ZERO))
        .map(|currency| format!("{currency}/{home_currency}"))
        .collect();
    if !missing.is_empty() {
        return Err(BudgetError::ExchangeRateUnavailable {
            missing_pairs: missing.into_iter().collect(),
        }
        .into());
    }
    Ok(())
}

fn build_committed_envelopes(
    home_currency: &CurrencyCode,
    items: &[&RecurringPayment],
    category_names: &HashMap<CategoryId, String>,
    rates: &BTreeMap<CurrencyCode, Decimal>,
) -> Result<Vec<BudgetEnvelope>, DomainError> {
    let mut totals: HashMap<CategoryId, Decimal> = HashMap::new();
    for item in items {
        let share = item.monthly_share()?;
        let converted = convert_share(&share, home_currency, rates)?;
        let entry = totals.entry(item.category_id()).or_insert(Decimal::ZERO);
        *entry = entry
            .checked_add(converted)
            .ok_or(DomainError::ArithmeticOverflow {
                operation: "committed budget envelope sum",
            })?;
    }

    let mut ordered: Vec<(CategoryId, Decimal)> = totals.into_iter().collect();
    ordered.sort_by(|(a_id, _), (b_id, _)| {
        let a_name = category_names.get(a_id).map_or("", String::as_str);
        let b_name = category_names.get(b_id).map_or("", String::as_str);
        (a_name, a_id).cmp(&(b_name, b_id))
    });

    ordered
        .into_iter()
        .enumerate()
        .map(|(idx, (category_id, amount))| {
            let order_index = i16::try_from(idx).map_err(|_| DomainError::ArithmeticOverflow {
                operation: "budget envelope order_index",
            })?;
            let limit = NonNegativeMoney::new(amount, home_currency.clone())?;
            Ok(BudgetEnvelope::new_validated(
                category_id,
                EnvelopeKind::Committed,
                limit,
                order_index,
                DEFAULT_ALERT_THRESHOLD_PERCENT,
            ))
        })
        .collect()
}

fn copy_previous_discretionary(
    previous_budget: Option<&MonthlyBudget>,
    committed_categories: &HashSet<CategoryId>,
    category_names: &HashMap<CategoryId, String>,
    start_index: usize,
) -> Result<Vec<BudgetEnvelope>, DomainError> {
    let Some(prev) = previous_budget else {
        return Ok(Vec::new());
    };
    prev.envelopes_ordered(category_names)
        .into_iter()
        .filter(|env| {
            env.kind() == EnvelopeKind::Discretionary
                && !committed_categories.contains(&env.category_id())
        })
        .enumerate()
        .map(|(offset, env)| {
            let order_index = i16::try_from(start_index + offset).map_err(|_| {
                DomainError::ArithmeticOverflow {
                    operation: "budget envelope order_index",
                }
            })?;
            Ok(BudgetEnvelope::new_validated(
                env.category_id(),
                EnvelopeKind::Discretionary,
                env.limit_amount().clone(),
                order_index,
                env.alert_threshold_percent(),
            ))
        })
        .collect()
}

fn convert_share(
    share: &NonNegativeMoney,
    home_currency: &CurrencyCode,
    rates: &BTreeMap<CurrencyCode, Decimal>,
) -> Result<Decimal, DomainError> {
    if share.currency() == home_currency {
        return Ok(share.amount());
    }
    let rate = rates.get(share.currency()).copied().ok_or_else(|| {
        DomainError::Budget(BudgetError::ExchangeRateUnavailable {
            missing_pairs: vec![format!("{}/{home_currency}", share.currency())],
        })
    })?;
    let scaled = share
        .amount()
        .checked_mul(rate)
        .ok_or(DomainError::ArithmeticOverflow {
            operation: "budget seeding FX conversion",
        })?;
    let mut rounded = scaled.round_dp_with_strategy(2, RoundingStrategy::MidpointNearestEven);
    rounded.rescale(2);
    Ok(rounded)
}
