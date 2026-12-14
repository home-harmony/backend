//! `RecurringPaymentRecord`: one payment of a recurring item, child of `RecurringPayment`
//! (`RC-22..34`). Append-only apart from its reversal and the ledger bookkeeping.

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{events::RecurringEvent, value_objects::RecurringName};
use crate::{
    errors::DomainError,
    events::DomainEvent,
    shared_kernel::{
        ids::{
            AccountId, CategoryId, FamilyId, MemberId, RecurringPaymentId,
            RecurringPaymentRecordId, TransactionId,
        },
        money::PositiveMoney,
    },
};

/// Sweep republishes of one record before it is marked `failed` (`RC-34`); the same limit as
/// loan payments (`LN-51`).
pub const MAX_LEDGER_ATTEMPTS: u16 = 8;

/// Ledger state of a record (`RC-34`): wire `"pending"`, `"ledgerized"`, `"failed"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RecordLedgerStatus {
    Pending,
    Ledgerized,
    Failed,
}

impl RecordLedgerStatus {
    /// Wire value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Ledgerized => "ledgerized",
            Self::Failed => "failed",
        }
    }
}

/// Persisted state of a record, for [`RecurringPaymentRecord::reconstitute`].
#[derive(Debug, Clone)]
pub struct RecurringPaymentRecordParams {
    pub id: RecurringPaymentRecordId,
    pub recurring_payment_id: RecurringPaymentId,
    pub family_id: FamilyId,
    pub actual_amount: PositiveMoney,
    pub paid_date: NaiveDate,
    pub payment_account_id: AccountId,
    pub category_id: CategoryId,
    pub recorded_by: MemberId,
    pub prev_next_due_date: Option<NaiveDate>,
    pub linked_transaction_id: Option<TransactionId>,
    pub idempotency_key: Uuid,
    pub created_at: DateTime<Utc>,
    pub reversed_at: Option<DateTime<Utc>>,
    pub reversed_by: Option<MemberId>,
    pub reversal_transaction_id: Option<TransactionId>,
    pub ledger_attempts: u16,
    pub ledger_failed_at: Option<DateTime<Utc>>,
}

/// What a replay of `POST /recurring/{id}/records` must match to return the stored record
/// (`RC-27`); any difference is `409 IDEMPOTENCY_CONFLICT`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordIdempotencyPayload {
    pub recurring_payment_id: RecurringPaymentId,
    pub recorded_by: MemberId,
    pub actual_amount: PositiveMoney,
    pub paid_date: NaiveDate,
}

/// One recorded payment of a recurring item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecurringPaymentRecord {
    id: RecurringPaymentRecordId,
    recurring_payment_id: RecurringPaymentId,
    family_id: FamilyId,
    actual_amount: PositiveMoney,
    paid_date: NaiveDate,
    payment_account_id: AccountId,
    category_id: CategoryId,
    recorded_by: MemberId,
    prev_next_due_date: Option<NaiveDate>,
    linked_transaction_id: Option<TransactionId>,
    idempotency_key: Uuid,
    created_at: DateTime<Utc>,
    reversed_at: Option<DateTime<Utc>>,
    reversed_by: Option<MemberId>,
    reversal_transaction_id: Option<TransactionId>,
    ledger_attempts: u16,
    ledger_failed_at: Option<DateTime<Utc>>,
}

impl RecurringPaymentRecord {
    /// Rebuilds a stored record.
    #[must_use]
    pub fn reconstitute(params: RecurringPaymentRecordParams) -> Self {
        Self {
            id: params.id,
            recurring_payment_id: params.recurring_payment_id,
            family_id: params.family_id,
            actual_amount: params.actual_amount,
            paid_date: params.paid_date,
            payment_account_id: params.payment_account_id,
            category_id: params.category_id,
            recorded_by: params.recorded_by,
            prev_next_due_date: params.prev_next_due_date,
            linked_transaction_id: params.linked_transaction_id,
            idempotency_key: params.idempotency_key,
            created_at: params.created_at,
            reversed_at: params.reversed_at,
            reversed_by: params.reversed_by,
            reversal_transaction_id: params.reversal_transaction_id,
            ledger_attempts: params.ledger_attempts,
            ledger_failed_at: params.ledger_failed_at,
        }
    }

    /// `Ok` when `expected` is an exact replay of this record (`RC-27`).
    pub fn verify_idempotent_replay(
        &self,
        expected: &RecordIdempotencyPayload,
    ) -> Result<(), DomainError> {
        let matches = self.recurring_payment_id == expected.recurring_payment_id
            && self.recorded_by == expected.recorded_by
            && self.actual_amount == expected.actual_amount
            && self.paid_date == expected.paid_date;
        if matches {
            Ok(())
        } else {
            Err(DomainError::IdempotencyConflict {
                idempotency_key: self.idempotency_key,
            })
        }
    }

    /// The `RecurringPaymentRecorded` event of this record, rebuilt for a sweep republish
    /// (`RC-34`). `name` is the item's current name.
    #[must_use]
    pub fn to_recorded_event(&self, name: &RecurringName, now: DateTime<Utc>) -> DomainEvent {
        RecurringEvent::RecurringPaymentRecorded {
            family_id: self.family_id,
            recurring_payment_id: self.recurring_payment_id,
            recurring_payment_name: name.clone(),
            record_id: self.id,
            payment_account_id: self.payment_account_id,
            category_id: self.category_id,
            actual_amount: self.actual_amount.clone(),
            paid_date: self.paid_date,
            recorded_by: self.recorded_by,
            occurred_at: now,
        }
        .into()
    }

    /// The `RecurringPaymentRecordReversed` event of this reversed record; `None` while it is
    /// not reversed (`RC-28`, `RC-34`).
    #[must_use]
    pub fn to_reversed_event(&self) -> Option<DomainEvent> {
        let (Some(reversed_at), Some(reversed_by)) = (self.reversed_at, self.reversed_by) else {
            return None;
        };
        Some(
            RecurringEvent::RecurringPaymentRecordReversed {
                family_id: self.family_id,
                recurring_payment_id: self.recurring_payment_id,
                record_id: self.id,
                reversed_by,
                occurred_at: reversed_at,
            }
            .into(),
        )
    }

    pub(super) fn mark_reversed(&mut self, reversed_at: DateTime<Utc>, reversed_by: MemberId) {
        self.reversed_at = Some(reversed_at);
        self.reversed_by = Some(reversed_by);
    }

    /// `"failed"` if the sweep gave up, else `"ledgerized"` once the ledger row id is stored,
    /// else `"pending"` (`RC-34`).
    #[must_use]
    pub const fn ledger_status(&self) -> RecordLedgerStatus {
        if self.ledger_failed_at.is_some() {
            RecordLedgerStatus::Failed
        } else if self.linked_transaction_id.is_some() {
            RecordLedgerStatus::Ledgerized
        } else {
            RecordLedgerStatus::Pending
        }
    }

    #[must_use]
    pub const fn id(&self) -> RecurringPaymentRecordId {
        self.id
    }

    #[must_use]
    pub const fn recurring_payment_id(&self) -> RecurringPaymentId {
        self.recurring_payment_id
    }

    #[must_use]
    pub const fn family_id(&self) -> FamilyId {
        self.family_id
    }

    #[must_use]
    pub const fn actual_amount(&self) -> &PositiveMoney {
        &self.actual_amount
    }

    #[must_use]
    pub const fn paid_date(&self) -> NaiveDate {
        self.paid_date
    }

    #[must_use]
    pub const fn payment_account_id(&self) -> AccountId {
        self.payment_account_id
    }

    #[must_use]
    pub const fn category_id(&self) -> CategoryId {
        self.category_id
    }

    #[must_use]
    pub const fn recorded_by(&self) -> MemberId {
        self.recorded_by
    }

    #[must_use]
    pub const fn prev_next_due_date(&self) -> Option<NaiveDate> {
        self.prev_next_due_date
    }

    #[must_use]
    pub const fn linked_transaction_id(&self) -> Option<TransactionId> {
        self.linked_transaction_id
    }

    #[must_use]
    pub const fn idempotency_key(&self) -> Uuid {
        self.idempotency_key
    }

    #[must_use]
    pub const fn created_at(&self) -> DateTime<Utc> {
        self.created_at
    }

    #[must_use]
    pub const fn reversed_at(&self) -> Option<DateTime<Utc>> {
        self.reversed_at
    }

    #[must_use]
    pub const fn reversed_by(&self) -> Option<MemberId> {
        self.reversed_by
    }

    #[must_use]
    pub const fn reversal_transaction_id(&self) -> Option<TransactionId> {
        self.reversal_transaction_id
    }

    #[must_use]
    pub const fn ledger_attempts(&self) -> u16 {
        self.ledger_attempts
    }

    #[must_use]
    pub const fn ledger_failed_at(&self) -> Option<DateTime<Utc>> {
        self.ledger_failed_at
    }

    #[must_use]
    pub const fn is_reversed(&self) -> bool {
        self.reversed_at.is_some()
    }
}
