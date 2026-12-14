//! Wire DTOs of `recurring_service` (ADR-0025; `RecurringPaymentResponse`,
//! `RecurringPaymentRecordResponse` in `specs/domain/recurring-payments.md`).

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use domain::{
    errors::DomainError,
    recurring::{RawFrequencyConfig, RecurringKind, RecurringPayment, RecurringPaymentRecord},
    shared_kernel::{
        AccountId, CategoryId, FamilyId, LoanId, MemberId, NonNegativeMoney, PositiveMoney,
        RecurringPaymentId, RecurringPaymentRecordId, TransactionId,
    },
};

/// Query parameters of `GET /recurring` (`RC-15`).
#[derive(Debug, Clone, Deserialize)]
pub struct ListRecurringQuery {
    #[serde(default)]
    pub include_inactive: bool,
    #[serde(default)]
    pub linked_loan_id: Option<LoanId>,
}

/// Query parameters of `GET /recurring/{id}/records` (`RC-31`); validated by the handler.
#[derive(Debug, Clone, Deserialize)]
pub struct ListRecordsQuery {
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub limit: Option<String>,
}

/// A currency-tagged decimal amount in a write request (decimal string, ADR-0005).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MoneyInput {
    pub amount: String,
    pub currency: String,
}

/// Request body of `POST /recurring` (`RecurringPaymentRequest`).
///
/// `frequency` stays a string so an unknown value is `422 INVALID_RECURRING_SCHEDULE` like
/// every other schedule error (`RC-06`); `frequency_config` absent or `null` means "none".
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateRecurringPaymentRequest {
    pub name: String,
    pub kind: RecurringKind,
    pub amount: MoneyInput,
    pub is_variable_amount: bool,
    pub frequency: String,
    #[serde(default)]
    pub frequency_config: Option<RawFrequencyConfig>,
    pub payment_account_id: AccountId,
    pub category_id: CategoryId,
    #[serde(default)]
    pub linked_loan_id: Option<LoanId>,
    #[serde(default)]
    pub notes: Option<String>,
}

/// Request body of `PUT /recurring/{id}`: the full editable state plus `is_active`.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateRecurringPaymentRequest {
    pub name: String,
    pub kind: RecurringKind,
    pub amount: MoneyInput,
    pub is_variable_amount: bool,
    pub frequency: String,
    #[serde(default)]
    pub frequency_config: Option<RawFrequencyConfig>,
    pub payment_account_id: AccountId,
    pub category_id: CategoryId,
    #[serde(default)]
    pub linked_loan_id: Option<LoanId>,
    #[serde(default)]
    pub notes: Option<String>,
    pub is_active: bool,
}

/// Request body of `POST /recurring/{id}/records`; `idempotency_key` in the body as for loan
/// payments (ADR-0025 rule 12, `RC-27`).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecordRecurringPaymentRequest {
    pub actual_amount: MoneyInput,
    pub paid_date: NaiveDate,
    pub idempotency_key: Uuid,
}

/// `RecurringPaymentResponse` (`RC-16`).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RecurringPaymentResponse {
    pub id: RecurringPaymentId,
    pub family_id: FamilyId,
    pub name: String,
    pub kind: RecurringKind,
    pub amount: PositiveMoney,
    pub is_variable_amount: bool,
    pub frequency: &'static str,
    /// `{ "due_day": 1..28 | "last", "anchor_month"?: 1..12 }`, `null` for irregular items.
    pub frequency_config: Option<RawFrequencyConfig>,
    pub next_due_date: Option<NaiveDate>,
    /// `RC-09`: amount, `/3`, `/12` or `0`, half-even to 2 places.
    pub monthly_share: NonNegativeMoney,
    pub payment_account_id: AccountId,
    pub category_id: CategoryId,
    pub linked_loan_id: Option<LoanId>,
    pub is_active: bool,
    pub notes: Option<String>,
    pub created_at: DateTime<Utc>,
    pub deleted_at: Option<DateTime<Utc>>,
}

/// Response body of `GET /recurring` (`RC-15`): no pagination.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ListRecurringResponse {
    pub items: Vec<RecurringPaymentResponse>,
}

/// `RecurringPaymentRecordResponse` (`RC-22`, `RC-28`, `RC-31`).
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RecurringPaymentRecordResponse {
    pub id: RecurringPaymentRecordId,
    pub recurring_payment_id: RecurringPaymentId,
    pub actual_amount: PositiveMoney,
    pub paid_date: NaiveDate,
    pub payment_account_id: AccountId,
    pub category_id: CategoryId,
    pub recorded_by: MemberId,
    pub prev_next_due_date: Option<NaiveDate>,
    /// `"pending"`, `"ledgerized"` or `"failed"` (`RC-34`).
    pub ledger_status: &'static str,
    pub linked_transaction_id: Option<TransactionId>,
    pub reversed_at: Option<DateTime<Utc>>,
    pub reversed_by: Option<MemberId>,
    pub reversal_transaction_id: Option<TransactionId>,
    pub idempotency_key: Uuid,
    pub created_at: DateTime<Utc>,
}

impl RecurringPaymentResponse {
    /// Builds the wire form of `item`, computing its monthly share (`RC-09`).
    pub fn try_from_item(item: &RecurringPayment) -> Result<Self, DomainError> {
        Ok(Self {
            id: item.id(),
            family_id: item.family_id(),
            name: item.name().as_ref().to_owned(),
            kind: item.kind(),
            amount: item.amount().clone(),
            is_variable_amount: item.is_variable_amount(),
            frequency: item.schedule().frequency().as_str(),
            frequency_config: item.schedule().config().map(|config| config.to_raw()),
            next_due_date: item.next_due_date(),
            monthly_share: item.monthly_share()?,
            payment_account_id: item.payment_account_id(),
            category_id: item.category_id(),
            linked_loan_id: item.linked_loan_id(),
            is_active: item.is_active(),
            notes: item.notes().map(|notes| notes.as_ref().to_owned()),
            created_at: item.created_at(),
            deleted_at: item.deleted_at(),
        })
    }
}

impl From<&RecurringPaymentRecord> for RecurringPaymentRecordResponse {
    fn from(record: &RecurringPaymentRecord) -> Self {
        Self {
            id: record.id(),
            recurring_payment_id: record.recurring_payment_id(),
            actual_amount: record.actual_amount().clone(),
            paid_date: record.paid_date(),
            payment_account_id: record.payment_account_id(),
            category_id: record.category_id(),
            recorded_by: record.recorded_by(),
            prev_next_due_date: record.prev_next_due_date(),
            ledger_status: record.ledger_status().as_str(),
            linked_transaction_id: record.linked_transaction_id(),
            reversed_at: record.reversed_at(),
            reversed_by: record.reversed_by(),
            reversal_transaction_id: record.reversal_transaction_id(),
            idempotency_key: record.idempotency_key(),
            created_at: record.created_at(),
        }
    }
}
