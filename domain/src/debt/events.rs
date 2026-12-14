//! Events emitted by the Debt & Loans context (ADR-0023 amendment 2026-12-14, `S6-P0-4`).
//!
//! Wrapped by the crate-root [`DomainEvent::Debt`]; the JSON is unchanged by the split.

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

use crate::debt::{LoanKindName, LoanName};
use crate::events::DomainEvent;
use crate::shared_kernel::{
    NonNegativeMoney, PositiveMoney,
    ids::{AccountId, FamilyId, LoanId, LoanKindId, LoanPaymentId, MemberId},
};

/// Loan, loan-kind and loan-payment events. The ledger's replies to a loan payment
/// (`LoanPaymentLedgerized`, `LoanPaymentReversalLedgerized`) are [`crate::ledger::LedgerEvent`]s:
/// the ledger emits them and does not import `debt`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event_type", rename_all = "snake_case")]
pub enum DebtEvent {
    LoanKindCreated {
        family_id: FamilyId,
        loan_kind_id: LoanKindId,
        code: String,
        name: LoanKindName,
        occurred_at: DateTime<Utc>,
    },
    LoanRegistered {
        family_id: FamilyId,
        loan_id: LoanId,
        name: LoanName,
        loan_kind_id: LoanKindId,
        principal: PositiveMoney,
        occurred_at: DateTime<Utc>,
    },
    LoanPaymentRecorded {
        family_id: FamilyId,
        loan_id: LoanId,
        loan_name: LoanName,
        payment_id: LoanPaymentId,
        recorded_by: MemberId,
        source_account_id: AccountId,
        destination_account_id: Option<AccountId>,
        paid_date: NaiveDate,
        /// In the loan's currency.
        amount: PositiveMoney,
        /// What left the payer account, in its currency, for a cross-currency payment (`LN-55`,
        /// `LD-33`). Missing in messages published before Sprint 5 B4: reads as `None`.
        #[serde(default)]
        source_amount: Option<PositiveMoney>,
        principal_portion: NonNegativeMoney,
        interest_portion: NonNegativeMoney,
        remaining_balance: NonNegativeMoney,
        occurred_at: DateTime<Utc>,
    },
    LoanPaidOff {
        family_id: FamilyId,
        loan_id: LoanId,
        occurred_at: DateTime<Utc>,
    },
    LoanPaymentReversed {
        family_id: FamilyId,
        loan_id: LoanId,
        payment_id: LoanPaymentId,
        source_account_id: AccountId,
        amount: PositiveMoney,
        principal_portion: NonNegativeMoney,
        reversed_by: MemberId,
        occurred_at: DateTime<Utc>,
    },
}

impl DebtEvent {
    /// The family the event belongs to.
    #[must_use]
    pub fn family_id(&self) -> FamilyId {
        match self {
            Self::LoanKindCreated { family_id, .. }
            | Self::LoanRegistered { family_id, .. }
            | Self::LoanPaymentRecorded { family_id, .. }
            | Self::LoanPaidOff { family_id, .. }
            | Self::LoanPaymentReversed { family_id, .. } => *family_id,
        }
    }

    /// When the event happened.
    #[must_use]
    pub fn occurred_at(&self) -> DateTime<Utc> {
        match self {
            Self::LoanKindCreated { occurred_at, .. }
            | Self::LoanRegistered { occurred_at, .. }
            | Self::LoanPaymentRecorded { occurred_at, .. }
            | Self::LoanPaidOff { occurred_at, .. }
            | Self::LoanPaymentReversed { occurred_at, .. } => *occurred_at,
        }
    }

    /// The EventBridge `DetailType` (the variant name).
    #[must_use]
    pub fn detail_type(&self) -> &'static str {
        match self {
            Self::LoanKindCreated { .. } => "LoanKindCreated",
            Self::LoanRegistered { .. } => "LoanRegistered",
            Self::LoanPaymentRecorded { .. } => "LoanPaymentRecorded",
            Self::LoanPaidOff { .. } => "LoanPaidOff",
            Self::LoanPaymentReversed { .. } => "LoanPaymentReversed",
        }
    }
}

impl From<DebtEvent> for DomainEvent {
    fn from(event: DebtEvent) -> Self {
        Self::Debt(event)
    }
}
