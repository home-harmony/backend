//! Events emitted by the Payment Accounts context (ADR-0023 amendment 2026-12-14, `S6-P0-4`).
//!
//! Wrapped by the crate-root [`DomainEvent::Accounts`]; the JSON is unchanged by the split.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::accounts::AccountKind;
use crate::events::DomainEvent;
use crate::shared_kernel::{
    CurrencyCode, SignedMoney, YearMonth,
    ids::{AccountId, FamilyId, MemberId, SnapshotId},
};

/// Payment-account and snapshot events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event_type", rename_all = "snake_case")]
pub enum AccountsEvent {
    AccountRegistered {
        family_id: FamilyId,
        account_id: AccountId,
        owner_member_id: MemberId,
        kind: AccountKind,
        currency: CurrencyCode,
        occurred_at: DateTime<Utc>,
    },
    AccountBalanceSnapshotted {
        family_id: FamilyId,
        account_id: AccountId,
        /// Persisted snapshot row id (`R6`).
        snapshot_id: SnapshotId,
        year_month: YearMonth,
        closing_balance: SignedMoney,
        /// Watermark: the snapshot reflects ledger rows visible at this instant (ADR-0006).
        as_of: DateTime<Utc>,
        occurred_at: DateTime<Utc>,
    },
}

impl AccountsEvent {
    /// The family the event belongs to.
    #[must_use]
    pub fn family_id(&self) -> FamilyId {
        match self {
            Self::AccountRegistered { family_id, .. }
            | Self::AccountBalanceSnapshotted { family_id, .. } => *family_id,
        }
    }

    /// When the event happened.
    #[must_use]
    pub fn occurred_at(&self) -> DateTime<Utc> {
        match self {
            Self::AccountRegistered { occurred_at, .. }
            | Self::AccountBalanceSnapshotted { occurred_at, .. } => *occurred_at,
        }
    }

    /// The EventBridge `DetailType` (the variant name).
    #[must_use]
    pub fn detail_type(&self) -> &'static str {
        match self {
            Self::AccountRegistered { .. } => "AccountRegistered",
            Self::AccountBalanceSnapshotted { .. } => "AccountBalanceSnapshotted",
        }
    }
}

impl From<AccountsEvent> for DomainEvent {
    fn from(event: AccountsEvent) -> Self {
        Self::Accounts(event)
    }
}
