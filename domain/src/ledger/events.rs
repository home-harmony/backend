//! Events emitted by the Ledger context (ADR-0023 amendment 2026-12-14, `S6-P0-4`).
//!
//! Wrapped by the crate-root [`DomainEvent::Ledger`]; the JSON is unchanged by the split.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::events::DomainEvent;
use crate::ledger::TransactionKind;
use crate::shared_kernel::{
    PositiveMoney,
    ids::{
        AccountId, CategoryId, FamilyId, GoalContributionId, GoalId, LoanPaymentId, MemberId,
        RecurringPaymentId, RecurringPaymentRecordId, TransactionId,
    },
};

/// Transaction events, including the ledger's replies to Debt's loan payments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event_type", rename_all = "snake_case")]
pub enum LedgerEvent {
    TransactionRecorded {
        family_id: FamilyId,
        transaction_id: TransactionId,
        recorded_by: MemberId,
        kind: TransactionKind,
        amount: PositiveMoney,
        destination_amount: Option<PositiveMoney>,
        source_account_id: Option<AccountId>,
        destination_account_id: Option<AccountId>,
        category_id: Option<CategoryId>,
        amendment_of_id: Option<TransactionId>,
        occurred_at: DateTime<Utc>,
    },
    /// `occurred_at` is the Reversal's business date, equal to `original_occurred_at` (`LD-19`).
    TransactionReversed {
        family_id: FamilyId,
        reversal_transaction_id: TransactionId,
        corrected_transaction_id: TransactionId,
        amendment_of_id: TransactionId,
        original_kind: TransactionKind,
        category_id: Option<CategoryId>,
        source_account_id: Option<AccountId>,
        destination_account_id: Option<AccountId>,
        amount: PositiveMoney,
        destination_amount: Option<PositiveMoney>,
        original_occurred_at: DateTime<Utc>,
        corrected_occurred_at: DateTime<Utc>,
        reversed_by: MemberId,
        occurred_at: DateTime<Utc>,
    },
    /// `occurred_at` is the deletion time; `original_occurred_at` is the row's business date.
    TransactionDeleted {
        family_id: FamilyId,
        transaction_id: TransactionId,
        kind: TransactionKind,
        amount: PositiveMoney,
        destination_amount: Option<PositiveMoney>,
        category_id: Option<CategoryId>,
        source_account_id: Option<AccountId>,
        destination_account_id: Option<AccountId>,
        original_occurred_at: DateTime<Utc>,
        deleted_by: MemberId,
        occurred_at: DateTime<Utc>,
    },
    /// The ledger wrote the row for a loan payment (`LN-20`); consumed by Debt.
    LoanPaymentLedgerized {
        family_id: FamilyId,
        payment_id: LoanPaymentId,
        transaction_id: TransactionId,
        occurred_at: DateTime<Utc>,
    },
    /// The ledger wrote the reversal row for a reversed loan payment (`LN-31`); consumed by Debt.
    LoanPaymentReversalLedgerized {
        family_id: FamilyId,
        payment_id: LoanPaymentId,
        reversal_transaction_id: TransactionId,
        amendment_of_id: TransactionId,
        source_account_id: Option<AccountId>,
        destination_account_id: Option<AccountId>,
        amount: PositiveMoney,
        original_occurred_at: DateTime<Utc>,
        reversed_by: MemberId,
        occurred_at: DateTime<Utc>,
    },
    /// The ledger wrote the `expense` row of a recurring payment record (`LD-34`); consumed by
    /// `recurring_events` (`RC-33`).
    RecurringPaymentLedgerized {
        family_id: FamilyId,
        recurring_payment_id: RecurringPaymentId,
        record_id: RecurringPaymentRecordId,
        transaction_id: TransactionId,
        occurred_at: DateTime<Utc>,
    },
    /// The ledger wrote the `Reversal` row of a reversed recurring payment record (`LD-37`).
    RecurringPaymentReversalLedgerized {
        family_id: FamilyId,
        recurring_payment_id: RecurringPaymentId,
        record_id: RecurringPaymentRecordId,
        reversal_transaction_id: TransactionId,
        amendment_of_id: TransactionId,
        source_account_id: Option<AccountId>,
        destination_account_id: Option<AccountId>,
        amount: PositiveMoney,
        original_occurred_at: DateTime<Utc>,
        reversed_by: MemberId,
        occurred_at: DateTime<Utc>,
    },
    /// The ledger wrote the `transfer` row of a goal contribution (`LD-40`); consumed by
    /// `planning_events` (`SG-35`).
    GoalContributionLedgerized {
        family_id: FamilyId,
        goal_id: GoalId,
        contribution_id: GoalContributionId,
        transaction_id: TransactionId,
        occurred_at: DateTime<Utc>,
    },
    /// The ledger wrote the `Reversal` row of a reversed goal contribution (`LD-44`).
    GoalContributionReversalLedgerized {
        family_id: FamilyId,
        goal_id: GoalId,
        contribution_id: GoalContributionId,
        reversal_transaction_id: TransactionId,
        amendment_of_id: TransactionId,
        source_account_id: Option<AccountId>,
        destination_account_id: Option<AccountId>,
        amount: PositiveMoney,
        original_occurred_at: DateTime<Utc>,
        reversed_by: MemberId,
        occurred_at: DateTime<Utc>,
    },
}

impl LedgerEvent {
    /// The family the event belongs to.
    #[must_use]
    pub fn family_id(&self) -> FamilyId {
        match self {
            Self::TransactionRecorded { family_id, .. }
            | Self::TransactionReversed { family_id, .. }
            | Self::TransactionDeleted { family_id, .. }
            | Self::LoanPaymentLedgerized { family_id, .. }
            | Self::LoanPaymentReversalLedgerized { family_id, .. }
            | Self::RecurringPaymentLedgerized { family_id, .. }
            | Self::RecurringPaymentReversalLedgerized { family_id, .. }
            | Self::GoalContributionLedgerized { family_id, .. }
            | Self::GoalContributionReversalLedgerized { family_id, .. } => *family_id,
        }
    }

    /// When the event happened.
    #[must_use]
    pub fn occurred_at(&self) -> DateTime<Utc> {
        match self {
            Self::TransactionRecorded { occurred_at, .. }
            | Self::TransactionReversed { occurred_at, .. }
            | Self::TransactionDeleted { occurred_at, .. }
            | Self::LoanPaymentLedgerized { occurred_at, .. }
            | Self::LoanPaymentReversalLedgerized { occurred_at, .. }
            | Self::RecurringPaymentLedgerized { occurred_at, .. }
            | Self::RecurringPaymentReversalLedgerized { occurred_at, .. }
            | Self::GoalContributionLedgerized { occurred_at, .. }
            | Self::GoalContributionReversalLedgerized { occurred_at, .. } => *occurred_at,
        }
    }

    /// The EventBridge `DetailType` (the variant name).
    #[must_use]
    pub fn detail_type(&self) -> &'static str {
        match self {
            Self::TransactionRecorded { .. } => "TransactionRecorded",
            Self::TransactionReversed { .. } => "TransactionReversed",
            Self::TransactionDeleted { .. } => "TransactionDeleted",
            Self::LoanPaymentLedgerized { .. } => "LoanPaymentLedgerized",
            Self::LoanPaymentReversalLedgerized { .. } => "LoanPaymentReversalLedgerized",
            Self::RecurringPaymentLedgerized { .. } => "RecurringPaymentLedgerized",
            Self::RecurringPaymentReversalLedgerized { .. } => "RecurringPaymentReversalLedgerized",
            Self::GoalContributionLedgerized { .. } => "GoalContributionLedgerized",
            Self::GoalContributionReversalLedgerized { .. } => "GoalContributionReversalLedgerized",
        }
    }
}

impl From<LedgerEvent> for DomainEvent {
    fn from(event: LedgerEvent) -> Self {
        Self::Ledger(event)
    }
}
