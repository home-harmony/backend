//! Wire DTOs for Monthly Budget HTTP endpoints (`/budget/{year}/{month}*`, ADR-0025).

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use domain::{
    budget::{BudgetEvaluation, BudgetStatus, EnvelopeKind, EvaluatedEnvelope, MonthlyBudget},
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
    /// Builds the full [`BudgetResponse`] from `budget` and its evaluated `eval` (`BG-07`).
    #[must_use]
    pub fn from_evaluation(budget: &MonthlyBudget, eval: BudgetEvaluation) -> Self {
        let envelopes = eval
            .envelopes
            .into_iter()
            .map(envelope_response_from_eval)
            .collect();
        Self {
            id: budget.id(),
            family_id: budget.family_id(),
            year_month: budget.year_month(),
            status: budget.status(),
            total_income_expected: budget.total_income_expected().clone(),
            envelopes,
            loan_payments: LoanPaymentsLineResponse {
                amount: eval.loan_payments_amount,
                spent: eval.loan_payments_spent,
            },
            total_committed: eval.total_committed,
            total_discretionary_limit: eval.total_discretionary_limit,
            total_spent: eval.total_spent,
            spent_incomplete: eval.spent_incomplete,
            missing_pairs: eval.missing_pairs,
            true_disposable_surplus: eval.tds.amount,
            surplus_missing_pairs: eval.tds.missing_pairs,
            created_at: budget.created_at(),
            created_by: budget.created_by(),
            approved_at: budget.approved_at(),
            approved_by: budget.approved_by(),
        }
    }
}

fn envelope_response_from_eval(eval: EvaluatedEnvelope) -> BudgetEnvelopeResponse {
    BudgetEnvelopeResponse {
        id: eval.envelope.id(),
        kind: eval.envelope.kind(),
        category_id: eval.envelope.category_id(),
        limit_amount: eval.envelope.limit_amount().clone(),
        order_index: eval.envelope.order_index(),
        alert_threshold_percent: eval.envelope.alert_threshold_percent(),
        spent: eval.spent,
        remaining: eval.remaining,
        alert_reached: eval.alert_reached,
        spent_incomplete: eval.spent_incomplete,
        missing_pairs: eval.missing_pairs,
    }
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
