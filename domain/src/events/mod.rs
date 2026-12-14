//! Domain events — immutable records of things that happened in the domain.
//!
//! These events are emitted by aggregate methods and consumed by:
//! - The infrastructure layer (published directly to Amazon EventBridge per ADR-0017)
//! - Other aggregates within the same transaction (for cross-context consistency)
//!
//! Events carry only the data needed to describe what happened — no logic.

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

use crate::accounts::AccountKind;
use crate::debt::{LoanKindName, LoanName};
use crate::family::value_objects::{FamilyName, InviteTokenHash};
use crate::ledger::TransactionKind;
use crate::shared_kernel::{
    CurrencyCode, GuestPermission, NonNegativeMoney, PositiveMoney, Role, SignedMoney, YearMonth,
    ids::{
        AccountId, CategoryId, FamilyId, InviteId, LoanId, LoanKindId, LoanPaymentId, MemberId,
        SnapshotId, TransactionId, UserId,
    },
};

/// All domain events emitted across all bounded contexts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event_type", rename_all = "snake_case")]
pub enum DomainEvent {
    // ── Sprint 1–2: Identity & Family context ───────────────────────────────────
    FamilyCreated {
        family_id: FamilyId,
        name: FamilyName,
        home_currency: CurrencyCode,
        occurred_at: DateTime<Utc>,
    },
    MemberInvited {
        family_id: FamilyId,
        invite_id: InviteId,
        invite_token_hash: InviteTokenHash,
        role: Role,
        permissions: Vec<GuestPermission>,
        created_by: MemberId,
        occurred_at: DateTime<Utc>,
    },
    MemberJoined {
        family_id: FamilyId,
        member_id: MemberId,
        user_id: UserId,
        role: Role,
        occurred_at: DateTime<Utc>,
    },
    MemberRoleChanged {
        family_id: FamilyId,
        member_id: MemberId,
        old_role: Role,
        new_role: Role,
        permissions: Vec<GuestPermission>,
        changed_by: MemberId,
        occurred_at: DateTime<Utc>,
    },
    MemberRemoved {
        family_id: FamilyId,
        member_id: MemberId,
        removed_by: MemberId,
        occurred_at: DateTime<Utc>,
    },

    // ── Sprint 3: Payment Cards & Accounts Context ──────────────────────────────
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

    // ── Sprint 3: Ledger Core Context ───────────────────────────────────────────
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
    // ── Sprint 4: Debt Planner Context ──────────────────────────────────────────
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
    LoanPaymentLedgerized {
        family_id: FamilyId,
        payment_id: LoanPaymentId,
        transaction_id: TransactionId,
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
    // ── TODO: Sprint 5 — Recurring, Budget, Planning & FX Contexts ───────────────
    // - RecurringPaymentRegistered { family_id, recurring_id, name, amount, frequency, occurred_at }
    // - RecurringPaymentRecorded { family_id, recurring_id, record_id, actual_amount, paid_date, occurred_at }
    // - RecurringPaymentMissed { family_id, recurring_id, amount, due_date, occurred_at }
    // - BudgetDraftCreated { family_id, budget_id, year_month, occurred_at }
    // - BudgetApproved { family_id, budget_id, approved_by, approved_at }
    // - BudgetAlertTriggered { family_id, budget_id, envelope_id, spent_percent, threshold_percent, occurred_at }
    // - GoalCreated { family_id, goal_id, name, target_amount, target_date, occurred_at }
    // - GoalContributionRecorded { family_id, goal_id, contribution_id, amount, occurred_at }
    // - ExchangeRatesRefreshed { base_currency, rates_count, fetched_at }

    // ── TODO: Sprint 6 — Notification & Device Context ──────────────────────────
    // - PushTokenRegistered { user_id, device_token, platform, registered_at }
    // - DailyDigestSent { family_id, user_id, date, sent_at }
}

impl DomainEvent {
    /// Returns the family ID associated with this event.
    /// All events in FamilyLedger belong to a family.
    pub fn family_id(&self) -> FamilyId {
        match self {
            DomainEvent::FamilyCreated { family_id, .. }
            | DomainEvent::MemberInvited { family_id, .. }
            | DomainEvent::MemberJoined { family_id, .. }
            | DomainEvent::MemberRoleChanged { family_id, .. }
            | DomainEvent::MemberRemoved { family_id, .. }
            | DomainEvent::AccountRegistered { family_id, .. }
            | DomainEvent::AccountBalanceSnapshotted { family_id, .. }
            | DomainEvent::TransactionRecorded { family_id, .. }
            | DomainEvent::TransactionReversed { family_id, .. }
            | DomainEvent::TransactionDeleted { family_id, .. }
            | DomainEvent::LoanKindCreated { family_id, .. }
            | DomainEvent::LoanRegistered { family_id, .. }
            | DomainEvent::LoanPaymentRecorded { family_id, .. }
            | DomainEvent::LoanPaymentLedgerized { family_id, .. }
            | DomainEvent::LoanPaidOff { family_id, .. }
            | DomainEvent::LoanPaymentReversed { family_id, .. }
            | DomainEvent::LoanPaymentReversalLedgerized { family_id, .. } => *family_id,
        }
    }

    /// Returns the timestamp when this event occurred.
    pub fn occurred_at(&self) -> DateTime<Utc> {
        match self {
            DomainEvent::FamilyCreated { occurred_at, .. }
            | DomainEvent::MemberInvited { occurred_at, .. }
            | DomainEvent::MemberJoined { occurred_at, .. }
            | DomainEvent::MemberRoleChanged { occurred_at, .. }
            | DomainEvent::MemberRemoved { occurred_at, .. }
            | DomainEvent::AccountRegistered { occurred_at, .. }
            | DomainEvent::AccountBalanceSnapshotted { occurred_at, .. }
            | DomainEvent::TransactionRecorded { occurred_at, .. }
            | DomainEvent::TransactionReversed { occurred_at, .. }
            | DomainEvent::TransactionDeleted { occurred_at, .. }
            | DomainEvent::LoanKindCreated { occurred_at, .. }
            | DomainEvent::LoanRegistered { occurred_at, .. }
            | DomainEvent::LoanPaymentRecorded { occurred_at, .. }
            | DomainEvent::LoanPaymentLedgerized { occurred_at, .. }
            | DomainEvent::LoanPaidOff { occurred_at, .. }
            | DomainEvent::LoanPaymentReversed { occurred_at, .. }
            | DomainEvent::LoanPaymentReversalLedgerized { occurred_at, .. } => *occurred_at,
        }
    }

    /// Returns the Amazon EventBridge `DetailType` identifier for this event.
    pub fn detail_type(&self) -> &'static str {
        match self {
            DomainEvent::FamilyCreated { .. } => "FamilyCreated",
            DomainEvent::MemberInvited { .. } => "MemberInvited",
            DomainEvent::MemberJoined { .. } => "MemberJoined",
            DomainEvent::MemberRoleChanged { .. } => "MemberRoleChanged",
            DomainEvent::MemberRemoved { .. } => "MemberRemoved",
            DomainEvent::AccountRegistered { .. } => "AccountRegistered",
            DomainEvent::AccountBalanceSnapshotted { .. } => "AccountBalanceSnapshotted",
            DomainEvent::TransactionRecorded { .. } => "TransactionRecorded",
            DomainEvent::TransactionReversed { .. } => "TransactionReversed",
            DomainEvent::TransactionDeleted { .. } => "TransactionDeleted",
            DomainEvent::LoanKindCreated { .. } => "LoanKindCreated",
            DomainEvent::LoanRegistered { .. } => "LoanRegistered",
            DomainEvent::LoanPaymentRecorded { .. } => "LoanPaymentRecorded",
            DomainEvent::LoanPaymentLedgerized { .. } => "LoanPaymentLedgerized",
            DomainEvent::LoanPaidOff { .. } => "LoanPaidOff",
            DomainEvent::LoanPaymentReversed { .. } => "LoanPaymentReversed",
            DomainEvent::LoanPaymentReversalLedgerized { .. } => "LoanPaymentReversalLedgerized",
        }
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn family_created_serializes_typed_fields_as_strings_and_validates_on_deserialize() {
        let family_id = FamilyId::new_v4();
        let occurred_at = Utc::now();
        let event = DomainEvent::FamilyCreated {
            family_id,
            name: FamilyName::try_new("Smith Family").unwrap(),
            home_currency: CurrencyCode::try_new("USD").unwrap(),
            occurred_at,
        };

        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["event_type"], "family_created");
        assert_eq!(json["name"], "Smith Family");
        assert_eq!(json["home_currency"], "USD");

        let round_tripped: DomainEvent = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(round_tripped.family_id(), family_id);
        assert!(matches!(
            round_tripped,
            DomainEvent::FamilyCreated {
                ref name,
                ref home_currency,
                ..
            } if name.as_ref() == "Smith Family" && home_currency.as_str() == "USD"
        ));

        let mut bad_currency = json.clone();
        bad_currency["home_currency"] = serde_json::json!("usd");
        assert!(serde_json::from_value::<DomainEvent>(bad_currency).is_err());

        let mut empty_name = json;
        empty_name["name"] = serde_json::json!("   ");
        assert!(serde_json::from_value::<DomainEvent>(empty_name).is_err());
    }

    #[test]
    fn detail_type_returns_pascal_case_variant_names() {
        for (event, expected) in sample_events_with_detail_types() {
            assert_eq!(event.detail_type(), expected);
        }
    }

    fn sample_events_with_detail_types() -> Vec<(DomainEvent, &'static str)> {
        let family_id = FamilyId::new_v4();
        let member_id = MemberId::new_v4();
        let occurred_at = Utc::now();
        let mut events = sample_family_events(family_id, member_id, occurred_at);
        events.extend(sample_member_events(family_id, member_id, occurred_at));
        events.extend(sample_account_events(family_id, member_id, occurred_at));
        events.extend(sample_ledger_events(family_id, member_id, occurred_at));
        events.extend(sample_debt_events(family_id, member_id, occurred_at));
        events
    }

    fn sample_family_events(
        family_id: FamilyId,
        member_id: MemberId,
        occurred_at: DateTime<Utc>,
    ) -> Vec<(DomainEvent, &'static str)> {
        vec![
            (
                DomainEvent::FamilyCreated {
                    family_id,
                    name: FamilyName::try_new("Smith").unwrap(),
                    home_currency: CurrencyCode::try_new("USD").unwrap(),
                    occurred_at,
                },
                "FamilyCreated",
            ),
            (
                DomainEvent::MemberInvited {
                    family_id,
                    invite_id: InviteId::new_v4(),
                    invite_token_hash: InviteTokenHash::from_token_id(
                        crate::shared_kernel::InviteTokenId::new_v4(),
                    ),
                    role: Role::Member,
                    permissions: vec![],
                    created_by: member_id,
                    occurred_at,
                },
                "MemberInvited",
            ),
        ]
    }

    fn sample_member_events(
        family_id: FamilyId,
        member_id: MemberId,
        occurred_at: DateTime<Utc>,
    ) -> Vec<(DomainEvent, &'static str)> {
        vec![
            (
                DomainEvent::MemberJoined {
                    family_id,
                    member_id,
                    user_id: UserId::new_v4(),
                    role: Role::Member,
                    occurred_at,
                },
                "MemberJoined",
            ),
            (
                DomainEvent::MemberRoleChanged {
                    family_id,
                    member_id,
                    old_role: Role::Member,
                    new_role: Role::Child,
                    permissions: vec![],
                    changed_by: member_id,
                    occurred_at,
                },
                "MemberRoleChanged",
            ),
            (
                DomainEvent::MemberRemoved {
                    family_id,
                    member_id,
                    removed_by: member_id,
                    occurred_at,
                },
                "MemberRemoved",
            ),
        ]
    }

    fn sample_account_events(
        family_id: FamilyId,
        member_id: MemberId,
        occurred_at: DateTime<Utc>,
    ) -> Vec<(DomainEvent, &'static str)> {
        let usd = CurrencyCode::try_new("USD").unwrap();
        let account_id = AccountId::new_v4();
        vec![
            (
                DomainEvent::AccountRegistered {
                    family_id,
                    account_id,
                    owner_member_id: member_id,
                    kind: AccountKind::BankAccount,
                    currency: usd.clone(),
                    occurred_at,
                },
                "AccountRegistered",
            ),
            (
                DomainEvent::AccountBalanceSnapshotted {
                    family_id,
                    account_id,
                    snapshot_id: SnapshotId::now_v7(),
                    year_month: YearMonth::from_ym(2026, 11).unwrap(),
                    closing_balance: SignedMoney::zero(usd),
                    as_of: occurred_at,
                    occurred_at,
                },
                "AccountBalanceSnapshotted",
            ),
        ]
    }

    fn sample_ledger_events(
        family_id: FamilyId,
        member_id: MemberId,
        occurred_at: DateTime<Utc>,
    ) -> Vec<(DomainEvent, &'static str)> {
        let usd = CurrencyCode::try_new("USD").unwrap();
        let amount = PositiveMoney::new(rust_decimal_macros::dec!(25.00), usd).unwrap();
        let tx_id = TransactionId::now_v7();
        vec![
            (
                DomainEvent::TransactionRecorded {
                    family_id,
                    transaction_id: tx_id,
                    recorded_by: member_id,
                    kind: TransactionKind::Expense,
                    amount: amount.clone(),
                    destination_amount: None,
                    source_account_id: Some(AccountId::new_v4()),
                    destination_account_id: None,
                    category_id: Some(CategoryId::new_v4()),
                    amendment_of_id: None,
                    occurred_at,
                },
                "TransactionRecorded",
            ),
            (
                DomainEvent::TransactionReversed {
                    family_id,
                    reversal_transaction_id: TransactionId::now_v7(),
                    corrected_transaction_id: TransactionId::now_v7(),
                    amendment_of_id: tx_id,
                    original_kind: TransactionKind::Expense,
                    category_id: None,
                    source_account_id: None,
                    destination_account_id: Some(AccountId::new_v4()),
                    amount: amount.clone(),
                    destination_amount: None,
                    original_occurred_at: occurred_at,
                    corrected_occurred_at: occurred_at,
                    reversed_by: member_id,
                    occurred_at,
                },
                "TransactionReversed",
            ),
            (
                DomainEvent::TransactionDeleted {
                    family_id,
                    transaction_id: tx_id,
                    kind: TransactionKind::Expense,
                    amount,
                    destination_amount: None,
                    category_id: None,
                    source_account_id: Some(AccountId::new_v4()),
                    destination_account_id: None,
                    original_occurred_at: occurred_at,
                    deleted_by: member_id,
                    occurred_at,
                },
                "TransactionDeleted",
            ),
        ]
    }

    fn sample_debt_events(
        family_id: FamilyId,
        member_id: MemberId,
        occurred_at: DateTime<Utc>,
    ) -> Vec<(DomainEvent, &'static str)> {
        let eur = CurrencyCode::try_new("EUR").unwrap();
        let principal =
            PositiveMoney::new(rust_decimal_macros::dec!(10000.00), eur.clone()).unwrap();
        let amount = PositiveMoney::new(rust_decimal_macros::dec!(250.00), eur.clone()).unwrap();
        let part = NonNegativeMoney::new(rust_decimal_macros::dec!(200.00), eur.clone()).unwrap();
        let interest =
            NonNegativeMoney::new(rust_decimal_macros::dec!(50.00), eur.clone()).unwrap();
        let remaining = NonNegativeMoney::new(rust_decimal_macros::dec!(9800.00), eur).unwrap();
        let loan_id = LoanId::new_v4();
        let loan_kind_id = LoanKindId::new_v4();
        let payment_id = LoanPaymentId::now_v7();
        let account_id = AccountId::new_v4();
        let tx_id = TransactionId::now_v7();
        let loan_name = LoanName::try_new("Mortgage").unwrap();
        vec![
            (
                DomainEvent::LoanKindCreated {
                    family_id,
                    loan_kind_id,
                    code: "custom_0123456789ab".to_owned(),
                    name: LoanKindName::try_new("Credit Prima Casa").unwrap(),
                    occurred_at,
                },
                "LoanKindCreated",
            ),
            (
                DomainEvent::LoanRegistered {
                    family_id,
                    loan_id,
                    name: loan_name.clone(),
                    loan_kind_id,
                    principal,
                    occurred_at,
                },
                "LoanRegistered",
            ),
            (
                DomainEvent::LoanPaymentRecorded {
                    family_id,
                    loan_id,
                    loan_name,
                    payment_id,
                    recorded_by: member_id,
                    source_account_id: account_id,
                    destination_account_id: None,
                    paid_date: NaiveDate::from_ymd_opt(2026, 12, 10).unwrap(),
                    amount: amount.clone(),
                    source_amount: None,
                    principal_portion: part.clone(),
                    interest_portion: interest,
                    remaining_balance: remaining,
                    occurred_at,
                },
                "LoanPaymentRecorded",
            ),
            (
                DomainEvent::LoanPaymentLedgerized {
                    family_id,
                    payment_id,
                    transaction_id: tx_id,
                    occurred_at,
                },
                "LoanPaymentLedgerized",
            ),
            (
                DomainEvent::LoanPaidOff {
                    family_id,
                    loan_id,
                    occurred_at,
                },
                "LoanPaidOff",
            ),
            (
                DomainEvent::LoanPaymentReversed {
                    family_id,
                    loan_id,
                    payment_id,
                    source_account_id: account_id,
                    amount: amount.clone(),
                    principal_portion: part,
                    reversed_by: member_id,
                    occurred_at,
                },
                "LoanPaymentReversed",
            ),
            (
                DomainEvent::LoanPaymentReversalLedgerized {
                    family_id,
                    payment_id,
                    reversal_transaction_id: TransactionId::now_v7(),
                    amendment_of_id: tx_id,
                    source_account_id: None,
                    destination_account_id: Some(account_id),
                    amount,
                    original_occurred_at: occurred_at,
                    reversed_by: member_id,
                    occurred_at,
                },
                "LoanPaymentReversalLedgerized",
            ),
        ]
    }
}
