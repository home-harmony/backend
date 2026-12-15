//! Domain events — immutable records of things that happened in the domain.
//!
//! These events are emitted by aggregate methods and consumed by:
//! - The infrastructure layer (published directly to Amazon EventBridge per ADR-0017)
//! - Other aggregates within the same transaction (for cross-context consistency)
//!
//! Events carry only the data needed to describe what happened — no logic.
//!
//! Each bounded context owns its event enum (`family::events::FamilyEvent`, …; ADR-0023
//! amendment 2026-12-14, `S6-P0-4` A). [`DomainEvent`] wraps them, one variant per context, and is
//! `#[serde(untagged)]`: every inner enum carries the `event_type` tag itself, so the JSON is the
//! same as before the split (`event_wire_format` goldens). This module imports context modules
//! only for the wrapper variants.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::accounts::events::AccountsEvent;
use crate::budget::events::BudgetEvent;
use crate::debt::events::DebtEvent;
use crate::family::events::FamilyEvent;
use crate::ledger::events::LedgerEvent;
use crate::planning::events::PlanningEvent;
use crate::recurring::events::RecurringEvent;
use crate::shared_kernel::ids::FamilyId;

/// All domain events emitted across all bounded contexts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DomainEvent {
    /// Family Workspace (Sprint 1–2).
    Family(FamilyEvent),
    /// Payment Accounts (Sprint 3).
    Accounts(AccountsEvent),
    /// Ledger (Sprint 3).
    Ledger(LedgerEvent),
    /// Debt & Loans (Sprint 4–5).
    Debt(DebtEvent),
    /// Recurring Payments (Sprint 6 B1).
    Recurring(RecurringEvent),
    /// Monthly Budget (Sprint 6 B3).
    Budget(BudgetEvent),
    /// Future Planning / Savings Goals (Sprint 6 B5).
    Planning(PlanningEvent),
}

impl DomainEvent {
    /// Returns the family ID associated with this event.
    /// All events in FamilyLedger belong to a family.
    pub fn family_id(&self) -> FamilyId {
        match self {
            Self::Family(event) => event.family_id(),
            Self::Accounts(event) => event.family_id(),
            Self::Ledger(event) => event.family_id(),
            Self::Debt(event) => event.family_id(),
            Self::Recurring(event) => event.family_id(),
            Self::Budget(event) => event.family_id(),
            Self::Planning(event) => event.family_id(),
        }
    }

    /// Returns the timestamp when this event occurred.
    pub fn occurred_at(&self) -> DateTime<Utc> {
        match self {
            Self::Family(event) => event.occurred_at(),
            Self::Accounts(event) => event.occurred_at(),
            Self::Ledger(event) => event.occurred_at(),
            Self::Debt(event) => event.occurred_at(),
            Self::Recurring(event) => event.occurred_at(),
            Self::Budget(event) => event.occurred_at(),
            Self::Planning(event) => event.occurred_at(),
        }
    }

    /// Returns the Amazon EventBridge `DetailType` identifier for this event.
    pub fn detail_type(&self) -> &'static str {
        match self {
            Self::Family(event) => event.detail_type(),
            Self::Accounts(event) => event.detail_type(),
            Self::Ledger(event) => event.detail_type(),
            Self::Debt(event) => event.detail_type(),
            Self::Recurring(event) => event.detail_type(),
            Self::Budget(event) => event.detail_type(),
            Self::Planning(event) => event.detail_type(),
        }
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod tests {
    use chrono::NaiveDate;

    use super::*;
    use crate::accounts::AccountKind;
    use crate::debt::{LoanKindName, LoanName};
    use crate::family::value_objects::{FamilyName, InviteTokenHash};
    use crate::ledger::TransactionKind;
    use crate::planning::GoalName;
    use crate::shared_kernel::{
        CurrencyCode, NonNegativeMoney, PositiveMoney, Role, SignedMoney, YearMonth,
        ids::{
            AccountId, CategoryId, GoalContributionId, GoalId, InviteId, LoanId, LoanKindId,
            LoanPaymentId, MemberId, SnapshotId, TransactionId, UserId,
        },
    };

    #[test]
    fn family_created_serializes_typed_fields_as_strings_and_validates_on_deserialize() {
        let family_id = FamilyId::new_v4();
        let occurred_at = Utc::now();
        let event: DomainEvent = FamilyEvent::FamilyCreated {
            family_id,
            name: FamilyName::try_new("Smith Family").unwrap(),
            home_currency: CurrencyCode::try_new("USD").unwrap(),
            occurred_at,
        }
        .into();

        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["event_type"], "family_created");
        assert_eq!(json["name"], "Smith Family");
        assert_eq!(json["home_currency"], "USD");

        let round_tripped: DomainEvent = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(round_tripped.family_id(), family_id);
        assert!(matches!(
            round_tripped,
            DomainEvent::Family(FamilyEvent::FamilyCreated {
                ref name,
                ref home_currency,
                ..
            }) if name.as_ref() == "Smith Family" && home_currency.as_str() == "USD"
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

    /// The untagged wrapper must pick the right context for every `event_type` and serialize back
    /// to the same JSON (`S6-P0-4`: the split leaves the wire format alone).
    #[test]
    fn every_event_round_trips_through_the_wrapper_unchanged() {
        for (event, _) in sample_events_with_detail_types() {
            let json = serde_json::to_value(&event).unwrap();
            let back: DomainEvent = serde_json::from_value(json.clone()).unwrap();
            assert_eq!(back, event);
            assert_eq!(serde_json::to_value(&back).unwrap(), json);
        }
    }

    #[test]
    fn unknown_event_type_is_rejected() {
        let json =
            serde_json::json!({ "event_type": "no_such_event", "family_id": FamilyId::new_v4() });
        assert!(serde_json::from_value::<DomainEvent>(json).is_err());
    }

    fn wrap<E: Into<DomainEvent>>(
        events: Vec<(E, &'static str)>,
    ) -> Vec<(DomainEvent, &'static str)> {
        events
            .into_iter()
            .map(|(event, detail_type)| (event.into(), detail_type))
            .collect()
    }

    fn sample_events_with_detail_types() -> Vec<(DomainEvent, &'static str)> {
        let family_id = FamilyId::new_v4();
        let member_id = MemberId::new_v4();
        let occurred_at = Utc::now();
        let mut events = wrap(sample_family_events(family_id, member_id, occurred_at));
        events.extend(wrap(sample_member_events(
            family_id,
            member_id,
            occurred_at,
        )));
        events.extend(wrap(sample_account_events(
            family_id,
            member_id,
            occurred_at,
        )));
        events.extend(wrap(sample_ledger_events(
            family_id,
            member_id,
            occurred_at,
        )));
        events.extend(wrap(sample_debt_events(family_id, member_id, occurred_at)));
        events.extend(wrap(sample_loan_ledgerization_events(
            family_id,
            member_id,
            occurred_at,
        )));
        events.extend(wrap(sample_planning_events(
            family_id,
            member_id,
            occurred_at,
        )));
        events
    }

    fn sample_family_events(
        family_id: FamilyId,
        member_id: MemberId,
        occurred_at: DateTime<Utc>,
    ) -> Vec<(FamilyEvent, &'static str)> {
        vec![
            (
                FamilyEvent::FamilyCreated {
                    family_id,
                    name: FamilyName::try_new("Smith").unwrap(),
                    home_currency: CurrencyCode::try_new("USD").unwrap(),
                    occurred_at,
                },
                "FamilyCreated",
            ),
            (
                FamilyEvent::MemberInvited {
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
    ) -> Vec<(FamilyEvent, &'static str)> {
        vec![
            (
                FamilyEvent::MemberJoined {
                    family_id,
                    member_id,
                    user_id: UserId::new_v4(),
                    role: Role::Member,
                    occurred_at,
                },
                "MemberJoined",
            ),
            (
                FamilyEvent::MemberRoleChanged {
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
                FamilyEvent::MemberRemoved {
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
    ) -> Vec<(AccountsEvent, &'static str)> {
        let usd = CurrencyCode::try_new("USD").unwrap();
        let account_id = AccountId::new_v4();
        vec![
            (
                AccountsEvent::AccountRegistered {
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
                AccountsEvent::AccountBalanceSnapshotted {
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
    ) -> Vec<(LedgerEvent, &'static str)> {
        let usd = CurrencyCode::try_new("USD").unwrap();
        let amount = PositiveMoney::new(rust_decimal_macros::dec!(25.00), usd).unwrap();
        let tx_id = TransactionId::now_v7();
        vec![
            (
                LedgerEvent::TransactionRecorded {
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
                LedgerEvent::TransactionReversed {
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
                LedgerEvent::TransactionDeleted {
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
    ) -> Vec<(DebtEvent, &'static str)> {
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
        let loan_name = LoanName::try_new("Mortgage").unwrap();
        vec![
            (
                DebtEvent::LoanKindCreated {
                    family_id,
                    loan_kind_id,
                    code: "custom_0123456789ab".to_owned(),
                    name: LoanKindName::try_new("Credit Prima Casa").unwrap(),
                    occurred_at,
                },
                "LoanKindCreated",
            ),
            (
                DebtEvent::LoanRegistered {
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
                DebtEvent::LoanPaymentRecorded {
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
                DebtEvent::LoanPaidOff {
                    family_id,
                    loan_id,
                    occurred_at,
                },
                "LoanPaidOff",
            ),
            (
                DebtEvent::LoanPaymentReversed {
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
        ]
    }

    fn sample_loan_ledgerization_events(
        family_id: FamilyId,
        member_id: MemberId,
        occurred_at: DateTime<Utc>,
    ) -> Vec<(LedgerEvent, &'static str)> {
        let eur = CurrencyCode::try_new("EUR").unwrap();
        let amount = PositiveMoney::new(rust_decimal_macros::dec!(250.00), eur).unwrap();
        let payment_id = LoanPaymentId::now_v7();
        let tx_id = TransactionId::now_v7();
        vec![
            (
                LedgerEvent::LoanPaymentLedgerized {
                    family_id,
                    payment_id,
                    transaction_id: tx_id,
                    occurred_at,
                },
                "LoanPaymentLedgerized",
            ),
            (
                LedgerEvent::LoanPaymentReversalLedgerized {
                    family_id,
                    payment_id,
                    reversal_transaction_id: TransactionId::now_v7(),
                    amendment_of_id: tx_id,
                    source_account_id: None,
                    destination_account_id: Some(AccountId::new_v4()),
                    amount,
                    original_occurred_at: occurred_at,
                    reversed_by: member_id,
                    occurred_at,
                },
                "LoanPaymentReversalLedgerized",
            ),
        ]
    }

    fn sample_planning_events(
        family_id: FamilyId,
        member_id: MemberId,
        occurred_at: DateTime<Utc>,
    ) -> Vec<(PlanningEvent, &'static str)> {
        let eur = CurrencyCode::try_new("EUR").unwrap();
        let amount = PositiveMoney::new(rust_decimal_macros::dec!(100.00), eur).unwrap();
        vec![
            (
                PlanningEvent::GoalContributionRecorded {
                    family_id,
                    goal_id: GoalId::new_v4(),
                    goal_name: GoalName::try_new("Summer trip").unwrap(),
                    contribution_id: GoalContributionId::now_v7(),
                    source_account_id: Some(AccountId::new_v4()),
                    destination_account_id: Some(AccountId::new_v4()),
                    amount,
                    contributed_date: NaiveDate::from_ymd_opt(2026, 12, 7).unwrap(),
                    recorded_by: member_id,
                    occurred_at,
                },
                "GoalContributionRecorded",
            ),
            (
                PlanningEvent::GoalContributionReversed {
                    family_id,
                    goal_id: GoalId::new_v4(),
                    contribution_id: GoalContributionId::now_v7(),
                    source_account_id: Some(AccountId::new_v4()),
                    destination_account_id: Some(AccountId::new_v4()),
                    reversed_by: member_id,
                    occurred_at,
                },
                "GoalContributionReversed",
            ),
        ]
    }
}
