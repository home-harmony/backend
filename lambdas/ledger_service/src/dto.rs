//! Wire DTOs for Ledger Categories and Transactions HTTP endpoints.

use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use domain::{
    ledger::{
        Category, CategoryIcon, CategoryKind, CategoryName, Tag, Transaction,
        TransactionDescription, TransactionKind,
    },
    shared_kernel::{
        AccountId, CategoryId, CurrencyCode, FamilyId, HexColor, MemberId, PositiveMoney,
        SignedMoney, TransactionId,
    },
};

/// Query parameters for `GET /exchange-rates` (`FX-07`); `date` defaults to today (UTC).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExchangeRateQuery {
    pub base_currency: CurrencyCode,
    pub quote_currency: CurrencyCode,
    #[serde(default)]
    pub date: Option<NaiveDate>,
}

/// Response body for `GET /exchange-rates`: `1 quote_currency = rate base_currency` (`FX-07`).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ExchangeRateResponse {
    pub base_currency: CurrencyCode,
    pub quote_currency: CurrencyCode,
    /// Always 8 decimal places (`NUMERIC(18,8)`).
    pub rate: Decimal,
    pub rate_date: NaiveDate,
    /// `"bnm"` or `"ecb"`.
    pub provider: &'static str,
    /// `true` for an inverse or cross rate computed from stored rates.
    pub is_derived: bool,
}

/// Query parameters for `GET /categories`.
#[derive(Debug, Clone, Deserialize)]
pub struct ListCategoriesQuery {
    #[serde(default)]
    pub kind: Option<CategoryKind>,
    #[serde(default)]
    pub include_deleted: bool,
}

/// Raw query parameters for `GET /transactions` parsed into exact RFC 9457 error codes.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ListTransactionsQuery {
    pub cursor: Option<String>,
    pub limit: Option<String>,
    pub category: Option<String>,
    pub account: Option<String>,
    pub kind: Option<String>,
    pub from: Option<String>,
    pub to: Option<String>,
    pub include_audit: Option<String>,
}

/// Request body for `POST /categories`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateCategoryRequest {
    pub name: String,
    pub kind: CategoryKind,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub color: Option<String>,
}

/// Request body for `PUT /categories/{id}`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateCategoryRequest {
    pub name: String,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub color: Option<String>,
}

/// Response body for category endpoints (`GET/POST /categories`, `PUT /categories/{id}`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CategoryResponse {
    pub id: CategoryId,
    pub family_id: Option<FamilyId>,
    pub is_system: bool,
    pub name: CategoryName,
    pub kind: CategoryKind,
    pub icon: Option<CategoryIcon>,
    pub color: Option<HexColor>,
    pub deleted_at: Option<DateTime<Utc>>,
}

/// Response body for `GET /categories` (`200 OK`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ListCategoriesResponse {
    pub items: Vec<CategoryResponse>,
}

/// Wire representation of a currency-tagged decimal amount in write requests.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MoneyInput {
    pub amount: String,
    pub currency: String,
}

/// Request body for `POST /transactions`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateTransactionRequest {
    pub kind: TransactionKind,
    pub amount: MoneyInput,
    #[serde(default)]
    pub destination_amount: Option<MoneyInput>,
    #[serde(default)]
    pub source_account_id: Option<AccountId>,
    #[serde(default)]
    pub destination_account_id: Option<AccountId>,
    #[serde(default)]
    pub category_id: Option<CategoryId>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub description: Option<String>,
    pub occurred_at: DateTime<Utc>,
    pub idempotency_key: Uuid,
}

/// Request body for `POST /transactions/{id}/amend` (same payload fields as `POST /transactions`).
pub type AmendTransactionRequest = CreateTransactionRequest;

/// Response body for `POST /transactions/{id}/amend` (`201 Created` or `200 OK` replay).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AmendTransactionResponse {
    pub reversal: TransactionResponse,
    pub corrected: TransactionResponse,
}

/// Response body for transaction endpoints (`GET/POST /transactions`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TransactionResponse {
    pub id: TransactionId,
    pub family_id: FamilyId,
    pub recorded_by: MemberId,
    pub kind: TransactionKind,
    pub amount: PositiveMoney,
    pub destination_amount: Option<PositiveMoney>,
    pub source_account_id: Option<AccountId>,
    pub destination_account_id: Option<AccountId>,
    pub category_id: Option<CategoryId>,
    pub amendment_of_id: Option<TransactionId>,
    pub tags: Vec<Tag>,
    pub description: Option<TransactionDescription>,
    pub implied_rate: Option<String>,
    pub fx_spread: Option<SignedMoney>,
    pub occurred_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub idempotency_key: Uuid,
    pub deleted_at: Option<DateTime<Utc>>,
}

/// One item of `GET /transactions`: the transaction plus caller-specific capabilities (`LD-25`).
///
/// `is_amended`, `can_amend` and `can_delete` are advisory for the calling member; the mutation
/// endpoints still enforce the rules and races still return `409`/`410`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TransactionListItem {
    #[serde(flatten)]
    pub transaction: TransactionResponse,
    pub is_amended: bool,
    pub can_amend: bool,
    pub can_delete: bool,
}

impl TransactionResponse {
    /// Builds a wire [`TransactionResponse`] using `Transaction::implied_rate()` and the
    /// supplied optional FX spread.
    #[must_use]
    pub fn from_transaction(tx: &Transaction, fx_spread: Option<SignedMoney>) -> Self {
        Self {
            id: tx.id(),
            family_id: tx.family_id(),
            recorded_by: tx.recorded_by(),
            kind: tx.kind(),
            amount: tx.amount().clone(),
            destination_amount: tx.destination_amount().cloned(),
            source_account_id: tx.source_account_id(),
            destination_account_id: tx.destination_account_id(),
            category_id: tx.category_id(),
            amendment_of_id: tx.amendment_of_id(),
            tags: tx.tags().to_vec(),
            description: tx.description().cloned(),
            implied_rate: tx.implied_rate().map(|rate| rate.normalize().to_string()),
            fx_spread,
            occurred_at: tx.occurred_at(),
            created_at: tx.created_at(),
            idempotency_key: tx.idempotency_key(),
            deleted_at: tx.deleted_at(),
        }
    }
}

impl From<&Category> for CategoryResponse {
    fn from(category: &Category) -> Self {
        Self {
            id: category.id(),
            family_id: category.family_id(),
            is_system: category.is_system(),
            name: category.name().clone(),
            kind: category.kind(),
            icon: category.icon().cloned(),
            color: category.color().cloned(),
            deleted_at: category.deleted_at(),
        }
    }
}

impl From<&Transaction> for TransactionResponse {
    fn from(tx: &Transaction) -> Self {
        Self::from_transaction(tx, None)
    }
}
