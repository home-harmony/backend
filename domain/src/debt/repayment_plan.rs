//! Stored repayment plans and their staleness check (`LN-52`..`LN-54`, Sprint 5 B2).
//!
//! A plan is computed by the engine ([`super::repayment`]) and stored with a
//! [`PortfolioHash`] over its **non-derived** inputs. A later read recomputes the hash from the
//! current portfolio; a different hash marks the stored plan as stale. The hash ignores a linked
//! loan's derived balance and FX rates on purpose (`LN-53`): those change all the time and would
//! make every plan stale.

use std::fmt::Write as _;

use chrono::{DateTime, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{Loan, LoanStatus, PlanResult, Strategy, ports::SurplusSource};
use crate::errors::DomainError;
use crate::shared_kernel::{CurrencyCode, FamilyId, LoanId, NonNegativeMoney, PlanId};

/// Version tag of the canonical hash text; bump it when the hashed fields change.
const HASH_FORMAT: &str = "portfolio-hash/v1";

/// SHA-256 lowercase hex digest of a portfolio's non-derived plan inputs (`LN-53`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PortfolioHash(String);

/// One loan's contribution to a [`PortfolioHash`] (`LN-53`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortfolioLoan {
    pub loan_id: LoanId,
    pub currency: CurrencyCode,
    /// Stored balance of an unlinked loan; `None` for a linked loan, whose balance is derived.
    pub balance: Option<Decimal>,
    pub annual_rate_fraction: Decimal,
    /// `DebtServiceCost` in the loan currency.
    pub minimum: Decimal,
    pub status: LoanStatus,
}

/// Full input of [`portfolio_hash`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortfolioHashInput<'a> {
    pub strategy: Strategy,
    pub extra_budget: &'a NonNegativeMoney,
    pub plan_currency: &'a CurrencyCode,
    /// Non-deleted loans of the family, in any order.
    pub loans: &'a [PortfolioLoan],
}

/// Where a stored plan's `extra_budget` came from (`LN-63`, `LN-64`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtraBudgetSource {
    /// Explicit `extra_budget` passed in `POST /loans/repayment-plan/generate`.
    Request,
    /// Derived from the current UTC month's `active` budget TDS (`max(0, TDS)`).
    BudgetActive,
    /// Derived from the current UTC month's `draft` budget TDS (`max(0, TDS)`).
    BudgetDraft,
}

impl ExtraBudgetSource {
    /// Wire/database string representation matching `debt_repayment_plans.extra_budget_source`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Request => "request",
            Self::BudgetActive => "budget_active",
            Self::BudgetDraft => "budget_draft",
        }
    }

    /// Parses a persisted `extra_budget_source` column value.
    pub fn try_from_str(value: &str) -> Result<Self, DomainError> {
        match value {
            "request" => Ok(Self::Request),
            "budget_active" => Ok(Self::BudgetActive),
            "budget_draft" => Ok(Self::BudgetDraft),
            other => Err(DomainError::InvariantViolation {
                message: format!("Unknown extra_budget_source: '{other}'"),
            }),
        }
    }
}

impl From<SurplusSource> for ExtraBudgetSource {
    fn from(source: SurplusSource) -> Self {
        match source {
            SurplusSource::BudgetActive => Self::BudgetActive,
            SurplusSource::BudgetDraft => Self::BudgetDraft,
        }
    }
}

/// A generated repayment plan as stored in `debt_repayment_plans` (`LN-52`, `LN-63`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepaymentPlan {
    id: PlanId,
    family_id: FamilyId,
    extra_budget: NonNegativeMoney,
    extra_budget_source: ExtraBudgetSource,
    portfolio_hash: PortfolioHash,
    generated_at: DateTime<Utc>,
    result: PlanResult,
}

/// Reconstitution parameters for [`RepaymentPlan::from_params`] (repository use).
#[derive(Debug, Clone)]
pub struct RepaymentPlanParams {
    pub id: PlanId,
    pub family_id: FamilyId,
    pub extra_budget: NonNegativeMoney,
    pub extra_budget_source: ExtraBudgetSource,
    pub portfolio_hash: PortfolioHash,
    pub generated_at: DateTime<Utc>,
    pub result: PlanResult,
}

impl PortfolioHash {
    /// Validates a stored 64-character lowercase hex digest.
    pub fn try_from_hex(value: &str) -> Result<Self, DomainError> {
        let valid = value.len() == 64
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
        if !valid {
            return Err(DomainError::InvariantViolation {
                message: "Portfolio hash must be 64 lowercase hex characters".to_owned(),
            });
        }
        Ok(Self(value.to_owned()))
    }

    /// Returns the lowercase hex digest.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl PortfolioLoan {
    /// Builds the hash input of `loan` with its `DebtServiceCost` `minimum` (loan currency).
    #[must_use]
    pub fn from_loan(loan: &Loan, minimum: Decimal) -> Self {
        Self {
            loan_id: loan.id(),
            currency: loan.currency().clone(),
            balance: loan
                .linked_account_id()
                .is_none()
                .then(|| loan.current_balance().amount()),
            annual_rate_fraction: loan.annual_interest_rate().as_fraction(),
            minimum,
            status: loan.status(),
        }
    }
}

/// Computes the deterministic [`PortfolioHash`] of `input` (`LN-53`).
///
/// Loans are sorted by id and decimals are normalized (`200`, `200.00` and `200.0000` hash
/// alike), so neither loan order nor the database's `NUMERIC` scale changes the digest.
#[must_use]
pub fn portfolio_hash(input: &PortfolioHashInput<'_>) -> PortfolioHash {
    let mut loans: Vec<&PortfolioLoan> = input.loans.iter().collect();
    loans.sort_by_key(|loan| loan.loan_id.into_inner());

    let mut text = String::new();
    let _ = writeln!(text, "{HASH_FORMAT}");
    let _ = writeln!(text, "strategy={}", input.strategy);
    let _ = writeln!(
        text,
        "extra_budget={} {}",
        canonical(input.extra_budget.amount()),
        input.extra_budget.currency()
    );
    let _ = writeln!(text, "plan_currency={}", input.plan_currency);
    for loan in loans {
        let balance = loan.balance.map_or_else(|| "linked".to_owned(), canonical);
        let _ = writeln!(
            text,
            "loan={}|{}|{}|{}|{}|{}",
            loan.loan_id,
            loan.currency,
            balance,
            canonical(loan.annual_rate_fraction),
            canonical(loan.minimum),
            loan.status.as_str()
        );
    }
    PortfolioHash(lower_hex(&Sha256::digest(text.as_bytes())))
}

impl RepaymentPlan {
    /// Wraps an engine `result` as a new stored plan generated at `now` (`LN-52`, `LN-63`).
    pub fn generate_at(
        family_id: FamilyId,
        extra_budget: NonNegativeMoney,
        extra_budget_source: ExtraBudgetSource,
        portfolio_hash: PortfolioHash,
        result: PlanResult,
        now: DateTime<Utc>,
    ) -> Result<Self, DomainError> {
        if extra_budget.currency() != &result.plan_currency {
            return Err(DomainError::CurrencyMismatch {
                expected: result.plan_currency.clone(),
                actual: extra_budget.currency().clone(),
            });
        }
        Ok(Self {
            id: PlanId::now_v7(),
            family_id,
            extra_budget,
            extra_budget_source,
            portfolio_hash,
            generated_at: now,
            result,
        })
    }

    /// Rebuilds a stored plan (repository use only).
    #[must_use]
    pub fn from_params(params: RepaymentPlanParams) -> Self {
        Self {
            id: params.id,
            family_id: params.family_id,
            extra_budget: params.extra_budget,
            extra_budget_source: params.extra_budget_source,
            portfolio_hash: params.portfolio_hash,
            generated_at: params.generated_at,
            result: params.result,
        }
    }

    /// `true` when the portfolio changed since generation: `current` differs from the stored hash
    /// (`LN-54`).
    #[must_use]
    pub fn is_stale(&self, current: &PortfolioHash) -> bool {
        &self.portfolio_hash != current
    }

    #[must_use]
    pub const fn id(&self) -> PlanId {
        self.id
    }

    #[must_use]
    pub const fn family_id(&self) -> FamilyId {
        self.family_id
    }

    #[must_use]
    pub const fn strategy(&self) -> Strategy {
        self.result.strategy
    }

    #[must_use]
    pub const fn extra_budget(&self) -> &NonNegativeMoney {
        &self.extra_budget
    }

    #[must_use]
    pub const fn extra_budget_source(&self) -> ExtraBudgetSource {
        self.extra_budget_source
    }

    #[must_use]
    pub const fn plan_currency(&self) -> &CurrencyCode {
        &self.result.plan_currency
    }

    #[must_use]
    pub const fn portfolio_hash(&self) -> &PortfolioHash {
        &self.portfolio_hash
    }

    #[must_use]
    pub const fn generated_at(&self) -> DateTime<Utc> {
        self.generated_at
    }

    #[must_use]
    pub const fn result(&self) -> &PlanResult {
        &self.result
    }

    /// Consumes the plan, returning its engine result.
    #[must_use]
    pub fn into_result(self) -> PlanResult {
        self.result
    }
}

fn canonical(value: Decimal) -> String {
    let normalized = value.normalize();
    if normalized.is_zero() {
        "0".to_owned()
    } else {
        normalized.to_string()
    }
}

fn lower_hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::with_capacity(64), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;

    fn eur() -> CurrencyCode {
        CurrencyCode::try_new("EUR").unwrap_or_else(|_| unreachable!())
    }

    fn loan(id: u128, balance: Option<Decimal>) -> PortfolioLoan {
        PortfolioLoan {
            loan_id: LoanId::from_uuid_unchecked(uuid::Uuid::from_u128(id)),
            currency: eur(),
            balance,
            annual_rate_fraction: dec!(0.18),
            minimum: dec!(100),
            status: LoanStatus::Active,
        }
    }

    #[test]
    fn hash_is_64_hex_and_ignores_scale() {
        let budget = NonNegativeMoney::new(dec!(200), eur()).unwrap_or_else(|_| unreachable!());
        let scaled =
            NonNegativeMoney::new(dec!(200.0000), eur()).unwrap_or_else(|_| unreachable!());
        let loans = [loan(1, Some(dec!(500.00)))];
        let scaled_loans = [loan(1, Some(dec!(500.0000)))];
        let a = portfolio_hash(&PortfolioHashInput {
            strategy: Strategy::Avalanche,
            extra_budget: &budget,
            plan_currency: &eur(),
            loans: &loans,
        });
        let b = portfolio_hash(&PortfolioHashInput {
            strategy: Strategy::Avalanche,
            extra_budget: &scaled,
            plan_currency: &eur(),
            loans: &scaled_loans,
        });
        assert_eq!(a, b);
        assert!(PortfolioHash::try_from_hex(a.as_str()).is_ok());
        assert!(PortfolioHash::try_from_hex("ABC").is_err());
    }
}
