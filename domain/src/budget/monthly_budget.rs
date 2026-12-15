//! `MonthlyBudget` aggregate root and `BudgetEnvelope` child entity (`BG-*`, ADR-0013).

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;

use super::{
    errors::BudgetError,
    events::BudgetEvent,
    value_objects::{
        BudgetStatus, DEFAULT_ALERT_THRESHOLD_PERCENT, EnvelopeKind, MAX_ALERT_THRESHOLD_PERCENT,
        MIN_ALERT_THRESHOLD_PERCENT,
    },
};
use crate::{
    errors::DomainError,
    events::DomainEvent,
    ledger::{Category, CategoryKind},
    shared_kernel::{
        BudgetEnvelopeId, BudgetId, CategoryId, CurrencyCode, FamilyActor, FamilyId,
        FamilyMemberCapability, MemberId, NonNegativeMoney, SignedMoney, YearMonth,
    },
};

/// One envelope inside a [`MonthlyBudget`] (`BG-16..23`, `BG-37..39`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetEnvelope {
    id: BudgetEnvelopeId,
    category_id: CategoryId,
    kind: EnvelopeKind,
    limit_amount: NonNegativeMoney,
    order_index: i16,
    alert_threshold_percent: i16,
}

/// Reconstitution parameters for [`BudgetEnvelope::reconstitute`].
#[derive(Debug, Clone)]
pub struct BudgetEnvelopeParams {
    pub id: BudgetEnvelopeId,
    pub category_id: CategoryId,
    pub kind: EnvelopeKind,
    pub limit_amount: NonNegativeMoney,
    pub order_index: i16,
    pub alert_threshold_percent: i16,
}

/// Unvalidated envelope item submitted to `PUT /budget/{year}/{month}/envelopes`.
#[derive(Debug, Clone)]
pub struct EnvelopeInput {
    pub kind: EnvelopeKind,
    pub category_id: CategoryId,
    /// Any sign; must match home currency (`BG-21`) and be `>= 0` (`BG-20`, `INVALID_ENVELOPE`).
    pub limit_amount: SignedMoney,
    /// Must be `>= 0` (`BG-38`, `INVALID_ENVELOPE`).
    pub order_index: i16,
    /// `1..=100`, defaulting to `80` (`BG-22`, `INVALID_ENVELOPE`).
    pub alert_threshold_percent: Option<i16>,
}

/// Reconstitution parameters for [`MonthlyBudget::reconstitute`].
#[derive(Debug, Clone)]
pub struct MonthlyBudgetParams {
    pub id: BudgetId,
    pub family_id: FamilyId,
    pub year_month: YearMonth,
    pub total_income_expected: NonNegativeMoney,
    pub status: BudgetStatus,
    pub envelopes: Vec<BudgetEnvelope>,
    pub created_at: DateTime<Utc>,
    pub created_by: MemberId,
    pub approved_at: Option<DateTime<Utc>>,
    pub approved_by: Option<MemberId>,
}

/// Monthly budget aggregate root (`ADR-0013`, `BG-*`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonthlyBudget {
    id: BudgetId,
    family_id: FamilyId,
    year_month: YearMonth,
    total_income_expected: NonNegativeMoney,
    status: BudgetStatus,
    envelopes: Vec<BudgetEnvelope>,
    created_at: DateTime<Utc>,
    created_by: MemberId,
    approved_at: Option<DateTime<Utc>>,
    approved_by: Option<MemberId>,
}

impl BudgetEnvelope {
    /// Constructs a new validated envelope with a fresh UUID v4 id (internal / seeding use).
    pub(super) fn new_validated(
        category_id: CategoryId,
        kind: EnvelopeKind,
        limit_amount: NonNegativeMoney,
        order_index: i16,
        alert_threshold_percent: i16,
    ) -> Self {
        Self {
            id: BudgetEnvelopeId::new_v4(),
            category_id,
            kind,
            limit_amount,
            order_index,
            alert_threshold_percent,
        }
    }

    /// Rebuilds a persisted envelope (repository use).
    #[must_use]
    pub fn reconstitute(params: BudgetEnvelopeParams) -> Self {
        Self {
            id: params.id,
            category_id: params.category_id,
            kind: params.kind,
            limit_amount: params.limit_amount,
            order_index: params.order_index,
            alert_threshold_percent: params.alert_threshold_percent,
        }
    }

    #[must_use]
    pub const fn id(&self) -> BudgetEnvelopeId {
        self.id
    }

    #[must_use]
    pub const fn category_id(&self) -> CategoryId {
        self.category_id
    }

    #[must_use]
    pub const fn kind(&self) -> EnvelopeKind {
        self.kind
    }

    #[must_use]
    pub const fn limit_amount(&self) -> &NonNegativeMoney {
        &self.limit_amount
    }

    #[must_use]
    pub const fn order_index(&self) -> i16 {
        self.order_index
    }

    #[must_use]
    pub const fn alert_threshold_percent(&self) -> i16 {
        self.alert_threshold_percent
    }
}

impl MonthlyBudget {
    /// Rebuilds a persisted budget (repository use).
    #[must_use]
    pub fn reconstitute(params: MonthlyBudgetParams) -> Self {
        Self {
            id: params.id,
            family_id: params.family_id,
            year_month: params.year_month,
            total_income_expected: params.total_income_expected,
            status: params.status,
            envelopes: params.envelopes,
            created_at: params.created_at,
            created_by: params.created_by,
            approved_at: params.approved_at,
            approved_by: params.approved_by,
        }
    }

    /// Replaces the entire envelope set and expected income of a draft (`BG-16..24`, `BG-32`,
    /// `BG-37..39`). Refused once active (`409 BUDGET_ALREADY_ACTIVE`). Emits no event.
    pub fn replace_envelopes(
        &mut self,
        actor: FamilyActor,
        total_income_expected: SignedMoney,
        inputs: Vec<EnvelopeInput>,
        categories: &HashMap<CategoryId, Category>,
    ) -> Result<(), DomainError> {
        actor.require(FamilyMemberCapability::ManageBudget)?;
        self.ensure_draft()?;
        let home_currency = self.currency().clone();
        ensure_currency(&home_currency, total_income_expected.currency())?;
        let income = NonNegativeMoney::new(total_income_expected.amount(), home_currency.clone())?;
        let envelopes = validate_envelope_set(self.family_id, &home_currency, inputs, categories)?;
        self.total_income_expected = income;
        self.envelopes = envelopes;
        Ok(())
    }

    /// Transitions a draft to `Active` and emits `BudgetApproved` (`BG-26..28`, ADR-0013).
    pub fn approve_at(
        &mut self,
        actor: FamilyActor,
        now: DateTime<Utc>,
    ) -> Result<Vec<DomainEvent>, DomainError> {
        actor.require(FamilyMemberCapability::ManageBudget)?;
        self.ensure_draft()?;
        self.status = BudgetStatus::Active;
        self.approved_by = Some(actor.member_id());
        self.approved_at = Some(now);
        Ok(vec![
            BudgetEvent::BudgetApproved {
                family_id: self.family_id,
                budget_id: self.id,
                year_month: self.year_month,
                approved_by: actor.member_id(),
                occurred_at: now,
            }
            .into(),
        ])
    }

    /// Returns envelopes ordered by `order_index` ascending, ties by category name (`BG-23`,
    /// `BG-38`).
    #[must_use]
    pub fn envelopes_ordered<'a>(
        &'a self,
        category_names: &HashMap<CategoryId, String>,
    ) -> Vec<&'a BudgetEnvelope> {
        let mut sorted: Vec<&BudgetEnvelope> = self.envelopes.iter().collect();
        sorted.sort_by(|a, b| {
            let name_a = category_names
                .get(&a.category_id)
                .map_or("", String::as_str);
            let name_b = category_names
                .get(&b.category_id)
                .map_or("", String::as_str);
            (a.order_index, name_a, a.id).cmp(&(b.order_index, name_b, b.id))
        });
        sorted
    }

    #[must_use]
    pub const fn id(&self) -> BudgetId {
        self.id
    }

    #[must_use]
    pub const fn family_id(&self) -> FamilyId {
        self.family_id
    }

    #[must_use]
    pub const fn year_month(&self) -> YearMonth {
        self.year_month
    }

    #[must_use]
    pub const fn total_income_expected(&self) -> &NonNegativeMoney {
        &self.total_income_expected
    }

    #[must_use]
    pub const fn currency(&self) -> &CurrencyCode {
        self.total_income_expected.currency()
    }

    #[must_use]
    pub const fn status(&self) -> BudgetStatus {
        self.status
    }

    #[must_use]
    pub fn envelopes(&self) -> &[BudgetEnvelope] {
        &self.envelopes
    }

    #[must_use]
    pub const fn created_at(&self) -> DateTime<Utc> {
        self.created_at
    }

    #[must_use]
    pub const fn created_by(&self) -> MemberId {
        self.created_by
    }

    #[must_use]
    pub const fn approved_at(&self) -> Option<DateTime<Utc>> {
        self.approved_at
    }

    #[must_use]
    pub const fn approved_by(&self) -> Option<MemberId> {
        self.approved_by
    }

    fn ensure_draft(&self) -> Result<(), DomainError> {
        if self.status != BudgetStatus::Draft {
            return Err(BudgetError::BudgetAlreadyActive {
                budget_id: self.id,
                year_month: self.year_month,
            }
            .into());
        }
        Ok(())
    }
}

fn validate_envelope_set(
    family_id: FamilyId,
    home_currency: &CurrencyCode,
    inputs: Vec<EnvelopeInput>,
    categories: &HashMap<CategoryId, Category>,
) -> Result<Vec<BudgetEnvelope>, DomainError> {
    let mut seen = HashSet::with_capacity(inputs.len());
    let mut validated = Vec::with_capacity(inputs.len());
    for input in inputs {
        if !seen.insert(input.category_id) {
            return Err(BudgetError::DuplicateEnvelopeCategory {
                category_id: input.category_id,
            }
            .into());
        }
        validate_category(
            family_id,
            input.category_id,
            categories.get(&input.category_id),
        )?;
        validated.push(validate_single_envelope(home_currency, input)?);
    }
    Ok(validated)
}

fn validate_single_envelope(
    home_currency: &CurrencyCode,
    input: EnvelopeInput,
) -> Result<BudgetEnvelope, DomainError> {
    ensure_currency(home_currency, input.limit_amount.currency())?;
    if input.limit_amount.amount() < Decimal::ZERO {
        return Err(BudgetError::InvalidEnvelope {
            reason: "envelope limit_amount must be >= 0".to_owned(),
        }
        .into());
    }
    if input.order_index < 0 {
        return Err(BudgetError::InvalidEnvelope {
            reason: "envelope order_index must be >= 0".to_owned(),
        }
        .into());
    }
    let threshold = input
        .alert_threshold_percent
        .unwrap_or(DEFAULT_ALERT_THRESHOLD_PERCENT);
    if !(MIN_ALERT_THRESHOLD_PERCENT..=MAX_ALERT_THRESHOLD_PERCENT).contains(&threshold) {
        return Err(BudgetError::InvalidEnvelope {
            reason: format!(
                "alert_threshold_percent must be within {MIN_ALERT_THRESHOLD_PERCENT}..={MAX_ALERT_THRESHOLD_PERCENT}"
            ),
        }
        .into());
    }
    let limit = NonNegativeMoney::new(input.limit_amount.amount(), home_currency.clone())?;
    Ok(BudgetEnvelope::new_validated(
        input.category_id,
        input.kind,
        limit,
        input.order_index,
        threshold,
    ))
}

fn validate_category(
    family_id: FamilyId,
    category_id: CategoryId,
    category: Option<&Category>,
) -> Result<(), DomainError> {
    let visible = category.filter(|cat| {
        cat.id() == category_id && cat.family_id().is_none_or(|owner| owner == family_id)
    });
    let Some(cat) = visible else {
        return Err(DomainError::CategoryNotFound { category_id });
    };
    if cat.is_deleted() {
        return Err(DomainError::CategoryDeleted { category_id });
    }
    if cat.kind() != CategoryKind::Expense {
        return Err(DomainError::CategoryKindMismatch {
            expected: CategoryKind::Expense.as_str().to_owned(),
            actual: cat.kind().as_str().to_owned(),
        });
    }
    Ok(())
}

fn ensure_currency(expected: &CurrencyCode, actual: &CurrencyCode) -> Result<(), DomainError> {
    if expected != actual {
        return Err(DomainError::CurrencyMismatch {
            expected: expected.clone(),
            actual: actual.clone(),
        });
    }
    Ok(())
}
