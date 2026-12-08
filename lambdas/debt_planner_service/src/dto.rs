//! Wire DTOs for Debt Planner HTTP endpoints (`/loan-kinds`, `/loans`).

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

use domain::{
    debt::{LenderName, Loan, LoanKind, LoanKindName, LoanName, LoanStatus, LoanWithKind},
    shared_kernel::{FamilyId, LoanId, LoanKindId, NonNegativeMoney, PositiveMoney},
};

const MANUAL_BALANCE_SOURCE: &str = "manual";

/// Query parameters for `GET /loan-kinds`.
#[derive(Debug, Clone, Deserialize)]
pub struct ListLoanKindsQuery {
    #[serde(default)]
    pub include_deleted: bool,
}

/// Query parameters for `GET /loans`.
#[derive(Debug, Clone, Deserialize)]
pub struct ListLoansQuery {
    #[serde(default)]
    pub include_deleted: bool,
}

/// Wire representation of a currency-tagged decimal amount in write requests.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MoneyInput {
    pub amount: String,
    pub currency: String,
}

/// Request body for `POST /loan-kinds`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateLoanKindRequest {
    pub name: String,
}

/// Request body for `PUT /loan-kinds/{id}`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateLoanKindRequest {
    pub name: String,
}

/// Request body for `POST /loans` (rejects `linked_account_id` until Sprint 5).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateLoanRequest {
    pub name: String,
    #[serde(default)]
    pub lender: Option<String>,
    pub loan_kind_id: LoanKindId,
    pub principal: MoneyInput,
    pub current_balance: MoneyInput,
    pub annual_interest_rate_percent: String,
    pub monthly_payment: MoneyInput,
    pub next_payment_date: NaiveDate,
    pub opened_at: NaiveDate,
    #[serde(default)]
    pub expected_payoff_date: Option<NaiveDate>,
}

/// Request body for `PUT /loans/{id}` (immutable fields and `linked_account_id` rejected).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateLoanRequest {
    pub name: String,
    #[serde(default)]
    pub lender: Option<String>,
    pub loan_kind_id: LoanKindId,
    pub annual_interest_rate_percent: String,
    pub monthly_payment: MoneyInput,
    pub next_payment_date: NaiveDate,
    #[serde(default)]
    pub expected_payoff_date: Option<NaiveDate>,
    pub status: LoanStatus,
}

/// Wire response representing a system or family-defined [`LoanKind`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LoanKindResponse {
    pub id: LoanKindId,
    pub family_id: Option<FamilyId>,
    pub is_system: bool,
    pub code: String,
    pub name: LoanKindName,
    pub deleted_at: Option<DateTime<Utc>>,
}

/// Response body for `GET /loan-kinds` (`200 OK`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ListLoanKindsResponse {
    pub items: Vec<LoanKindResponse>,
}

/// Wire response representing a registered [`Loan`] with its joined kind name.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LoanResponse {
    pub id: LoanId,
    pub family_id: FamilyId,
    pub name: LoanName,
    pub lender: Option<LenderName>,
    pub loan_kind_id: LoanKindId,
    pub loan_kind_name: LoanKindName,
    pub principal: PositiveMoney,
    pub current_balance: NonNegativeMoney,
    pub annual_interest_rate_percent: String,
    pub monthly_payment: PositiveMoney,
    pub next_payment_date: NaiveDate,
    pub opened_at: NaiveDate,
    pub expected_payoff_date: Option<NaiveDate>,
    pub status: LoanStatus,
    pub balance_source: String,
    pub created_at: DateTime<Utc>,
    pub deleted_at: Option<DateTime<Utc>>,
}

/// Response body for `GET /loans` (`200 OK`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ListLoansResponse {
    pub items: Vec<LoanResponse>,
}

impl LoanResponse {
    /// Builds a [`LoanResponse`] from a [`Loan`] and its joined [`LoanKindName`].
    #[must_use]
    pub fn new(loan: &Loan, loan_kind_name: LoanKindName) -> Self {
        Self {
            id: loan.id(),
            family_id: loan.family_id(),
            name: loan.name().clone(),
            lender: loan.lender().cloned(),
            loan_kind_id: loan.loan_kind_id(),
            loan_kind_name,
            principal: loan.principal().clone(),
            current_balance: loan.current_balance().clone(),
            annual_interest_rate_percent: loan.annual_interest_rate().to_percent_string(),
            monthly_payment: loan.monthly_payment().clone(),
            next_payment_date: loan.next_payment_date(),
            opened_at: loan.opened_at(),
            expected_payoff_date: loan.expected_payoff_date(),
            status: loan.status(),
            balance_source: MANUAL_BALANCE_SOURCE.to_owned(),
            created_at: loan.created_at(),
            deleted_at: loan.deleted_at(),
        }
    }

    /// Builds a [`LoanResponse`] from a repository [`LoanWithKind`] projection.
    #[must_use]
    pub fn from_with_kind(pair: &LoanWithKind) -> Self {
        Self::new(&pair.loan, pair.loan_kind_name.clone())
    }
}

impl From<&LoanKind> for LoanKindResponse {
    fn from(kind: &LoanKind) -> Self {
        Self {
            id: kind.id(),
            family_id: kind.family_id(),
            is_system: kind.is_system(),
            code: kind.code().to_owned(),
            name: kind.name().clone(),
            deleted_at: kind.deleted_at(),
        }
    }
}
