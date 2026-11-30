//! Wire DTOs for Ledger Categories and Transactions HTTP endpoints.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use domain::{
    entities::{Category, Transaction},
    value_objects::{
        AccountId, CategoryIcon, CategoryId, CategoryKind, CategoryName, FamilyId, HexColor,
        MemberId, PositiveMoney, SignedMoney, Tag, TransactionDescription, TransactionId,
        TransactionKind,
    },
};

/// Query parameters for `GET /categories`.
#[derive(Debug, Clone, Deserialize)]
pub struct ListCategoriesQuery {
    #[serde(default)]
    pub kind: Option<CategoryKind>,
    #[serde(default)]
    pub include_deleted: bool,
}

/// Request body for `POST /categories`.
#[derive(Debug, Clone, Deserialize)]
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
pub struct MoneyInput {
    pub amount: String,
    pub currency: String,
}

/// Request body for `POST /transactions`.
#[derive(Debug, Clone, Deserialize)]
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

/// Response body for transaction endpoints (`POST /transactions`).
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
            implied_rate: compute_implied_rate(tx),
            fx_spread: None,
            occurred_at: tx.occurred_at(),
            created_at: tx.created_at(),
            idempotency_key: tx.idempotency_key(),
            deleted_at: tx.deleted_at(),
        }
    }
}

fn compute_implied_rate(tx: &Transaction) -> Option<String> {
    let dest = tx.destination_amount()?;
    dest.amount()
        .checked_div(tx.amount().amount())
        .map(|rate| rate.normalize().to_string())
}
