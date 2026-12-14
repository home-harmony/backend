//! Events owned by the Recurring Payments context (`S6-P0-4`, `RC-22`, `RC-28`).
//!
//! Wrapped by the crate-root [`DomainEvent::Recurring`]; the `event_type` tag is on this enum so
//! the untagged root keeps the flat JSON shape. The ledger's replies
//! (`RecurringPaymentLedgerized`, `RecurringPaymentReversalLedgerized`) are
//! [`crate::ledger::LedgerEvent`]s: the ledger emits them and does not import `recurring`.
//! Create, update and delete emit no event in Sprint 6 (`RC` Q11).

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

use super::value_objects::RecurringName;
use crate::events::DomainEvent;
use crate::shared_kernel::{
    ids::{
        AccountId, CategoryId, FamilyId, MemberId, RecurringPaymentId, RecurringPaymentRecordId,
    },
    money::PositiveMoney,
};

/// Recurring payment record events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event_type", rename_all = "snake_case")]
pub enum RecurringEvent {
    /// A payment of a recurring item was recorded; `ledger_events` writes its `expense` row
    /// (`RC-22`, `LD-34`).
    RecurringPaymentRecorded {
        family_id: FamilyId,
        recurring_payment_id: RecurringPaymentId,
        /// The item's name at record time; the ledger row's description (`LD-34`).
        recurring_payment_name: RecurringName,
        record_id: RecurringPaymentRecordId,
        payment_account_id: AccountId,
        category_id: CategoryId,
        actual_amount: PositiveMoney,
        paid_date: NaiveDate,
        recorded_by: MemberId,
        occurred_at: DateTime<Utc>,
    },
    /// The latest record was reversed; `ledger_events` writes the `Reversal` row (`RC-28`, `LD-37`).
    RecurringPaymentRecordReversed {
        family_id: FamilyId,
        recurring_payment_id: RecurringPaymentId,
        record_id: RecurringPaymentRecordId,
        reversed_by: MemberId,
        occurred_at: DateTime<Utc>,
    },
}

impl RecurringEvent {
    /// The family the event belongs to.
    #[must_use]
    pub fn family_id(&self) -> FamilyId {
        match self {
            Self::RecurringPaymentRecorded { family_id, .. }
            | Self::RecurringPaymentRecordReversed { family_id, .. } => *family_id,
        }
    }

    /// When the event happened.
    #[must_use]
    pub fn occurred_at(&self) -> DateTime<Utc> {
        match self {
            Self::RecurringPaymentRecorded { occurred_at, .. }
            | Self::RecurringPaymentRecordReversed { occurred_at, .. } => *occurred_at,
        }
    }

    /// EventBridge `DetailType` (unversioned PascalCase variant name).
    #[must_use]
    pub fn detail_type(&self) -> &'static str {
        match self {
            Self::RecurringPaymentRecorded { .. } => "RecurringPaymentRecorded",
            Self::RecurringPaymentRecordReversed { .. } => "RecurringPaymentRecordReversed",
        }
    }
}

impl From<RecurringEvent> for DomainEvent {
    fn from(event: RecurringEvent) -> Self {
        Self::Recurring(event)
    }
}
