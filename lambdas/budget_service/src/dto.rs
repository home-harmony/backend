//! Wire DTOs for Monthly Budget HTTP endpoints (`/budget/{year}/{month}*`, ADR-0025).

use std::collections::HashMap;

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use domain::{
    budget::{BudgetEnvelope, BudgetStatus, EnvelopeKind, MonthlyBudget},
    errors::DomainError,
    shared_kernel::{
        BudgetEnvelopeId, BudgetId, CategoryId, CurrencyCode, FamilyId, MemberId, NonNegativeMoney,
        SignedMoney, YearMonth,
    },
};

/// Wire representation of a currency-tagged decimal amount in write requests.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MoneyInput {
    pub amount: String,
    pub currency: String,
}

/// One envelope item in `PUT /budget/{year}/{month}/envelopes`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvelopeInputDto {
    pub kind: EnvelopeKind,
    pub category_id: CategoryId,
    pub limit_amount: MoneyInput,
    pub order_index: i16,
    #[serde(default)]
    pub alert_threshold_percent: Option<i16>,
}

/// Request body for `PUT /budget/{year}/{month}/envelopes` (`BG-16`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PutBudgetEnvelopesRequest {
    pub total_income_expected: MoneyInput,
    pub envelopes: Vec<EnvelopeInputDto>,
}

/// Computed `loan_payments` line in [`BudgetResponse`] (`BG-09`, wired in B4).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LoanPaymentsLineResponse {
    pub amount: NonNegativeMoney,
    pub spent: NonNegativeMoney,
}

/// Wire representation of one envelope inside [`BudgetResponse`] (`BG-07`).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct BudgetEnvelopeResponse {
    pub id: BudgetEnvelopeId,
    pub kind: EnvelopeKind,
    pub category_id: CategoryId,
    pub limit_amount: NonNegativeMoney,
    pub order_index: i16,
    pub alert_threshold_percent: i16,
    pub spent: NonNegativeMoney,
    pub remaining: SignedMoney,
    pub alert_reached: bool,
    pub spent_incomplete: bool,
    pub missing_pairs: Vec<String>,
}

/// Full monthly budget wire response returned by `POST`, `GET`, `PUT`, and `approve` (`BG-07`).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct BudgetResponse {
    pub id: BudgetId,
    pub family_id: FamilyId,
    pub year_month: YearMonth,
    pub status: BudgetStatus,
    pub total_income_expected: NonNegativeMoney,
    pub envelopes: Vec<BudgetEnvelopeResponse>,
    pub loan_payments: LoanPaymentsLineResponse,
    pub total_committed: NonNegativeMoney,
    pub total_discretionary_limit: NonNegativeMoney,
    pub total_spent: NonNegativeMoney,
    pub spent_incomplete: bool,
    pub missing_pairs: Vec<String>,
    pub true_disposable_surplus: Option<SignedMoney>,
    pub surplus_missing_pairs: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub created_by: MemberId,
    pub approved_at: Option<DateTime<Utc>>,
    pub approved_by: Option<MemberId>,
}

impl BudgetResponse {
    /// Builds the B3 [`BudgetResponse`] with envelopes ordered by `(order_index, category_name)`
    /// and zeroed spent/loan/TDS lines (populated from ledger & loans in Sprint 6 B4).
    pub fn from_budget_b3(
        budget: &MonthlyBudget,
        category_names: &HashMap<CategoryId, String>,
    ) -> Result<Self, DomainError> {
        let currency = budget.currency();
        let zero = NonNegativeMoney::zero(currency.clone());
        let ordered = budget.envelopes_ordered(category_names);

        let mut committed_sum = Decimal::ZERO;
        let mut discretionary_sum = Decimal::ZERO;
        let mut envelopes = Vec::with_capacity(ordered.len());
        for env in ordered {
            match env.kind() {
                EnvelopeKind::Committed => {
                    committed_sum = checked_add(committed_sum, env.limit_amount().amount())?;
                }
                EnvelopeKind::Discretionary => {
                    discretionary_sum =
                        checked_add(discretionary_sum, env.limit_amount().amount())?;
                }
            }
            envelopes.push(envelope_response_b3(env, &zero));
        }

        Ok(Self {
            id: budget.id(),
            family_id: budget.family_id(),
            year_month: budget.year_month(),
            status: budget.status(),
            total_income_expected: budget.total_income_expected().clone(),
            envelopes,
            loan_payments: LoanPaymentsLineResponse {
                amount: zero.clone(),
                spent: zero.clone(),
            },
            total_committed: NonNegativeMoney::new(committed_sum, currency.clone())?,
            total_discretionary_limit: NonNegativeMoney::new(discretionary_sum, currency.clone())?,
            total_spent: zero,
            spent_incomplete: false,
            missing_pairs: Vec::new(),
            true_disposable_surplus: None,
            surplus_missing_pairs: Vec::new(),
            created_at: budget.created_at(),
            created_by: budget.created_by(),
            approved_at: budget.approved_at(),
            approved_by: budget.approved_by(),
        })
    }
}

fn envelope_response_b3(env: &BudgetEnvelope, zero: &NonNegativeMoney) -> BudgetEnvelopeResponse {
    BudgetEnvelopeResponse {
        id: env.id(),
        kind: env.kind(),
        category_id: env.category_id(),
        limit_amount: env.limit_amount().clone(),
        order_index: env.order_index(),
        alert_threshold_percent: env.alert_threshold_percent(),
        spent: zero.clone(),
        remaining: SignedMoney::new(
            env.limit_amount().amount(),
            env.limit_amount().currency().clone(),
        ),
        alert_reached: false,
        spent_incomplete: false,
        missing_pairs: Vec::new(),
    }
}

fn checked_add(a: Decimal, b: Decimal) -> Result<Decimal, DomainError> {
    a.checked_add(b).ok_or(DomainError::ArithmeticOverflow {
        operation: "budget envelope limit sum",
    })
}

/// Parses a wire [`MoneyInput`] into a [`SignedMoney`] bounded by `NUMERIC(19, 4)`.
pub fn parse_signed_money(input: &MoneyInput, field: &str) -> Result<SignedMoney, DomainError> {
    let currency = CurrencyCode::try_new(&input.currency)?;
    let amount = parse_numeric_19_4(&input.amount, field)?;
    Ok(SignedMoney::new(amount, currency))
}

fn parse_numeric_19_4(raw: &str, field: &str) -> Result<Decimal, DomainError> {
    const MAX_SCALE: u32 = 4;
    const MAX_ABS: Decimal = Decimal::from_parts(0x6FFF_FFFF, 0xA95A_5926, 0x0002_1165, false, 4);
    let trimmed = raw.trim();
    let parsed = Decimal::from_str_exact(trimmed).map_err(|_| DomainError::InvariantViolation {
        message: format!("Invalid decimal amount for {field}: '{trimmed}'"),
    })?;
    let normalized = parsed.normalize();
    if normalized.scale() > MAX_SCALE {
        return Err(DomainError::InvariantViolation {
            message: format!("Amount for {field} exceeds {MAX_SCALE} decimal places"),
        });
    }
    if normalized.abs() > MAX_ABS {
        return Err(DomainError::ArithmeticOverflow {
            operation: "budget amount bounds",
        });
    }
    let mut scaled = normalized;
    if scaled.scale() < 2 {
        scaled.rescale(2);
    }
    Ok(scaled)
}
