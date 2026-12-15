//! Wire-format contract for `DomainEvent` (EventBridge `detail`, consumed by `snapshot_worker`).
//!
//! These golden JSON documents pin the serialized form of every event so structural refactors
//! of the `domain` crate (module moves, per-context event enums) cannot change what is published.
//! Not a behaviour spec: it carries no `AC-`/`LD-` rule IDs on purpose.

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use serde_json::{Value, json};
use uuid::Uuid;

use domain::{
    accounts::{AccountKind, AccountsEvent},
    budget::BudgetEvent,
    debt::{DebtEvent, LoanKindName, LoanName},
    events::DomainEvent,
    family::{FamilyEvent, FamilyName, InviteTokenHash},
    ledger::{LedgerEvent, TransactionKind},
    planning::{GoalName, PlanningEvent},
    recurring::{RecurringEvent, RecurringName},
    shared_kernel::{
        AccountId, BudgetId, CategoryId, CurrencyCode, FamilyId, GoalContributionId, GoalId,
        InviteId, InviteTokenId, LoanId, LoanKindId, LoanPaymentId, MemberId, NonNegativeMoney,
        PositiveMoney, RecurringPaymentId, RecurringPaymentRecordId, Role, SignedMoney, SnapshotId,
        TransactionId, UserId, YearMonth,
    },
};

/// Fixture UUID carrying version 4 (and the RFC 9562 variant), so it survives checked parsing.
fn v4(n: u128) -> Uuid {
    Uuid::from_u128(0x0000_0000_0000_4000_8000_0000_0000_0000 | n)
}

/// Fixture UUID carrying version 7 (and the RFC 9562 variant), so it survives checked parsing.
fn v7(n: u128) -> Uuid {
    Uuid::from_u128(0x0000_0000_0000_7000_8000_0000_0000_0000 | n)
}

fn at() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 5, 10, 30, 0)
        .single()
        .unwrap_or(DateTime::UNIX_EPOCH)
}

fn usd() -> CurrencyCode {
    CurrencyCode::try_new("USD").unwrap_or_else(|_| panic!("USD"))
}

fn money(whole: i64) -> PositiveMoney {
    PositiveMoney::new(rust_decimal::Decimal::new(whole * 100, 2), usd())
        .unwrap_or_else(|_| panic!("money"))
}

fn non_neg(whole: i64) -> NonNegativeMoney {
    NonNegativeMoney::new(rust_decimal::Decimal::new(whole * 100, 2), usd())
        .unwrap_or_else(|_| panic!("non_neg"))
}

/// `source_amount` of a cross-currency loan payment: what left an `MDL` payer account.
fn mdl_4875() -> PositiveMoney {
    let mdl = CurrencyCode::try_new("MDL").unwrap_or_else(|_| panic!("MDL"));
    PositiveMoney::new(rust_decimal::Decimal::new(487_500, 2), mdl)
        .unwrap_or_else(|_| panic!("mdl money"))
}

fn family() -> FamilyId {
    FamilyId::from_uuid_unchecked(v4(1))
}

fn member() -> MemberId {
    MemberId::from_uuid_unchecked(v4(2))
}

fn samples() -> Vec<(&'static str, DomainEvent)> {
    let mut all = family_events();
    all.extend(account_events());
    all.extend(ledger_events());
    all.extend(debt_events());
    all.extend(recurring_events());
    all.extend(budget_events());
    all.extend(planning_events());
    all
}

fn planning_events() -> Vec<(&'static str, DomainEvent)> {
    let goal_id = GoalId::from_uuid_unchecked(v4(0x15));
    let contribution_id = GoalContributionId::from_uuid_unchecked(v7(0x16));
    let source_account_id = Some(AccountId::from_uuid_unchecked(v4(6)));
    let destination_account_id = Some(AccountId::from_uuid_unchecked(v4(0x17)));
    vec![
        (
            "GoalContributionRecorded",
            DomainEvent::Planning(PlanningEvent::GoalContributionRecorded {
                family_id: family(),
                goal_id,
                goal_name: GoalName::try_new("Summer trip").unwrap_or_else(|_| panic!("goal_name")),
                contribution_id,
                source_account_id,
                destination_account_id,
                amount: money(100),
                contributed_date: NaiveDate::from_ymd_opt(2026, 12, 14).unwrap_or_default(),
                recorded_by: member(),
                occurred_at: at(),
            }),
        ),
        (
            "GoalContributionLedgerized",
            DomainEvent::Ledger(LedgerEvent::GoalContributionLedgerized {
                family_id: family(),
                goal_id,
                contribution_id,
                transaction_id: TransactionId::from_uuid_unchecked(v7(8)),
                occurred_at: at(),
            }),
        ),
        (
            "GoalContributionReversed",
            DomainEvent::Planning(PlanningEvent::GoalContributionReversed {
                family_id: family(),
                goal_id,
                contribution_id,
                source_account_id,
                destination_account_id,
                reversed_by: member(),
                occurred_at: at(),
            }),
        ),
        (
            "GoalContributionReversalLedgerized",
            DomainEvent::Ledger(LedgerEvent::GoalContributionReversalLedgerized {
                family_id: family(),
                goal_id,
                contribution_id,
                reversal_transaction_id: TransactionId::from_uuid_unchecked(v7(15)),
                amendment_of_id: TransactionId::from_uuid_unchecked(v7(8)),
                source_account_id: destination_account_id,
                destination_account_id: source_account_id,
                amount: money(100),
                original_occurred_at: at(),
                reversed_by: member(),
                occurred_at: at(),
            }),
        ),
    ]
}

fn budget_events() -> Vec<(&'static str, DomainEvent)> {
    let budget_id = BudgetId::from_uuid_unchecked(v4(0x14));
    let year_month = YearMonth::from_ym(2027, 1).unwrap_or_else(|_| panic!("ym"));
    vec![
        (
            "BudgetDraftCreated",
            DomainEvent::Budget(BudgetEvent::BudgetDraftCreated {
                family_id: family(),
                budget_id,
                year_month,
                created_by: member(),
                occurred_at: at(),
            }),
        ),
        (
            "BudgetApproved",
            DomainEvent::Budget(BudgetEvent::BudgetApproved {
                family_id: family(),
                budget_id,
                year_month,
                approved_by: member(),
                occurred_at: at(),
            }),
        ),
    ]
}

fn recurring_events() -> Vec<(&'static str, DomainEvent)> {
    let recurring_payment_id = RecurringPaymentId::from_uuid_unchecked(v4(0x10));
    let record_id = RecurringPaymentRecordId::from_uuid_unchecked(v7(0x11));
    let account_id = AccountId::from_uuid_unchecked(v4(6));
    vec![
        (
            "RecurringPaymentRecorded",
            DomainEvent::Recurring(RecurringEvent::RecurringPaymentRecorded {
                family_id: family(),
                recurring_payment_id,
                recurring_payment_name: RecurringName::try_new("Rent")
                    .unwrap_or_else(|_| panic!("name")),
                record_id,
                payment_account_id: account_id,
                category_id: CategoryId::from_uuid_unchecked(v4(0x12)),
                actual_amount: money(250),
                paid_date: NaiveDate::from_ymd_opt(2026, 12, 5).unwrap_or_default(),
                recorded_by: member(),
                occurred_at: at(),
            }),
        ),
        (
            "RecurringPaymentLedgerized",
            DomainEvent::Ledger(LedgerEvent::RecurringPaymentLedgerized {
                family_id: family(),
                recurring_payment_id,
                record_id,
                transaction_id: TransactionId::from_uuid_unchecked(v7(8)),
                occurred_at: at(),
            }),
        ),
        (
            "RecurringPaymentRecordReversed",
            DomainEvent::Recurring(RecurringEvent::RecurringPaymentRecordReversed {
                family_id: family(),
                recurring_payment_id,
                record_id,
                reversed_by: member(),
                occurred_at: at(),
            }),
        ),
        (
            "RecurringPaymentReversalLedgerized",
            DomainEvent::Ledger(LedgerEvent::RecurringPaymentReversalLedgerized {
                family_id: family(),
                recurring_payment_id,
                record_id,
                reversal_transaction_id: TransactionId::from_uuid_unchecked(v7(15)),
                amendment_of_id: TransactionId::from_uuid_unchecked(v7(8)),
                source_account_id: None,
                destination_account_id: Some(account_id),
                amount: money(250),
                original_occurred_at: at(),
                reversed_by: member(),
                occurred_at: at(),
            }),
        ),
    ]
}

fn family_events() -> Vec<(&'static str, DomainEvent)> {
    vec![
        (
            "FamilyCreated",
            DomainEvent::Family(FamilyEvent::FamilyCreated {
                family_id: family(),
                name: FamilyName::try_new("Smith").unwrap_or_else(|_| panic!("name")),
                home_currency: usd(),
                occurred_at: at(),
            }),
        ),
        (
            "MemberInvited",
            DomainEvent::Family(FamilyEvent::MemberInvited {
                family_id: family(),
                invite_id: InviteId::from_uuid_unchecked(v4(3)),
                // Only the hash is on the wire, so the token keeps the value the pinned hash
                // was computed from.
                invite_token_hash: InviteTokenHash::from_token_id(
                    InviteTokenId::from_uuid_unchecked(Uuid::from_u128(4)),
                ),
                role: Role::Member,
                permissions: vec![],
                created_by: member(),
                occurred_at: at(),
            }),
        ),
        (
            "MemberJoined",
            DomainEvent::Family(FamilyEvent::MemberJoined {
                family_id: family(),
                member_id: member(),
                user_id: UserId::from_uuid_unchecked(v4(5)),
                role: Role::Member,
                occurred_at: at(),
            }),
        ),
        (
            "MemberRoleChanged",
            DomainEvent::Family(FamilyEvent::MemberRoleChanged {
                family_id: family(),
                member_id: member(),
                old_role: Role::Member,
                new_role: Role::Child,
                permissions: vec![],
                changed_by: member(),
                occurred_at: at(),
            }),
        ),
        (
            "MemberRemoved",
            DomainEvent::Family(FamilyEvent::MemberRemoved {
                family_id: family(),
                member_id: member(),
                removed_by: member(),
                occurred_at: at(),
            }),
        ),
    ]
}

fn account_events() -> Vec<(&'static str, DomainEvent)> {
    vec![
        (
            "AccountRegistered",
            DomainEvent::Accounts(AccountsEvent::AccountRegistered {
                family_id: family(),
                account_id: AccountId::from_uuid_unchecked(v4(6)),
                owner_member_id: member(),
                kind: AccountKind::BankAccount,
                currency: usd(),
                occurred_at: at(),
            }),
        ),
        (
            "AccountBalanceSnapshotted",
            DomainEvent::Accounts(AccountsEvent::AccountBalanceSnapshotted {
                family_id: family(),
                account_id: AccountId::from_uuid_unchecked(v4(6)),
                snapshot_id: SnapshotId::from_uuid_unchecked(v7(7)),
                year_month: YearMonth::from_ym(2026, 10).unwrap_or_else(|_| panic!("ym")),
                closing_balance: SignedMoney::zero(usd()),
                as_of: at(),
                occurred_at: at(),
            }),
        ),
    ]
}

fn ledger_events() -> Vec<(&'static str, DomainEvent)> {
    vec![
        (
            "TransactionRecorded",
            DomainEvent::Ledger(LedgerEvent::TransactionRecorded {
                family_id: family(),
                transaction_id: TransactionId::from_uuid_unchecked(v7(8)),
                recorded_by: member(),
                kind: TransactionKind::Expense,
                amount: money(25),
                destination_amount: None,
                source_account_id: Some(AccountId::from_uuid_unchecked(v4(6))),
                destination_account_id: None,
                category_id: Some(CategoryId::from_uuid_unchecked(v4(9))),
                amendment_of_id: None,
                occurred_at: at(),
            }),
        ),
        (
            "TransactionReversed",
            DomainEvent::Ledger(LedgerEvent::TransactionReversed {
                family_id: family(),
                reversal_transaction_id: TransactionId::from_uuid_unchecked(v7(10)),
                corrected_transaction_id: TransactionId::from_uuid_unchecked(v7(11)),
                amendment_of_id: TransactionId::from_uuid_unchecked(v7(8)),
                original_kind: TransactionKind::Expense,
                category_id: None,
                source_account_id: None,
                destination_account_id: Some(AccountId::from_uuid_unchecked(v4(6))),
                amount: money(25),
                destination_amount: None,
                original_occurred_at: at(),
                corrected_occurred_at: at(),
                reversed_by: member(),
                occurred_at: at(),
            }),
        ),
        (
            "TransactionDeleted",
            DomainEvent::Ledger(LedgerEvent::TransactionDeleted {
                family_id: family(),
                transaction_id: TransactionId::from_uuid_unchecked(v7(8)),
                kind: TransactionKind::Expense,
                amount: money(25),
                destination_amount: None,
                category_id: None,
                source_account_id: Some(AccountId::from_uuid_unchecked(v4(6))),
                destination_account_id: None,
                original_occurred_at: at(),
                deleted_by: member(),
                occurred_at: at(),
            }),
        ),
    ]
}

fn debt_events() -> Vec<(&'static str, DomainEvent)> {
    let loan_kind_id = LoanKindId::from_uuid_unchecked(v4(12));
    let loan_id = LoanId::from_uuid_unchecked(v4(13));
    let payment_id = LoanPaymentId::from_uuid_unchecked(v7(14));
    let account_id = AccountId::from_uuid_unchecked(v4(6));
    let loan_name = LoanName::try_new("Mortgage").unwrap_or_else(|_| panic!("loan_name"));
    let paid_date = NaiveDate::from_ymd_opt(2026, 12, 10).unwrap_or_else(|| panic!("paid_date"));
    vec![
        (
            "LoanKindCreated",
            DomainEvent::Debt(DebtEvent::LoanKindCreated {
                family_id: family(),
                loan_kind_id,
                code: "custom_0123456789ab".to_owned(),
                name: LoanKindName::try_new("Credit Prima Casa").unwrap_or_else(|_| panic!("kind")),
                occurred_at: at(),
            }),
        ),
        (
            "LoanRegistered",
            DomainEvent::Debt(DebtEvent::LoanRegistered {
                family_id: family(),
                loan_id,
                name: loan_name.clone(),
                loan_kind_id,
                principal: money(10000),
                occurred_at: at(),
            }),
        ),
        (
            "LoanPaymentRecorded",
            DomainEvent::Debt(DebtEvent::LoanPaymentRecorded {
                family_id: family(),
                loan_id,
                loan_name,
                payment_id,
                recorded_by: member(),
                source_account_id: account_id,
                destination_account_id: None,
                paid_date,
                amount: money(250),
                source_amount: Some(mdl_4875()),
                principal_portion: non_neg(200),
                interest_portion: non_neg(50),
                remaining_balance: non_neg(9800),
                occurred_at: at(),
            }),
        ),
        (
            "LoanPaymentLedgerized",
            DomainEvent::Ledger(LedgerEvent::LoanPaymentLedgerized {
                family_id: family(),
                payment_id,
                transaction_id: TransactionId::from_uuid_unchecked(v7(8)),
                occurred_at: at(),
            }),
        ),
        (
            "LoanPaidOff",
            DomainEvent::Debt(DebtEvent::LoanPaidOff {
                family_id: family(),
                loan_id,
                occurred_at: at(),
            }),
        ),
        (
            "LoanPaymentReversed",
            DomainEvent::Debt(DebtEvent::LoanPaymentReversed {
                family_id: family(),
                loan_id,
                payment_id,
                source_account_id: account_id,
                amount: money(250),
                principal_portion: non_neg(200),
                reversed_by: member(),
                occurred_at: at(),
            }),
        ),
        (
            "LoanPaymentReversalLedgerized",
            DomainEvent::Ledger(LedgerEvent::LoanPaymentReversalLedgerized {
                family_id: family(),
                payment_id,
                reversal_transaction_id: TransactionId::from_uuid_unchecked(v7(15)),
                amendment_of_id: TransactionId::from_uuid_unchecked(v7(8)),
                source_account_id: None,
                destination_account_id: Some(account_id),
                amount: money(250),
                original_occurred_at: at(),
                reversed_by: member(),
                occurred_at: at(),
            }),
        ),
    ]
}

const F: &str = "00000000-0000-4000-8000-000000000001";
const M: &str = "00000000-0000-4000-8000-000000000002";
const A: &str = "00000000-0000-4000-8000-000000000006";
const T8: &str = "00000000-0000-7000-8000-000000000008";
const AT: &str = "2026-11-05T10:30:00Z";

fn golden_family(name: &str) -> Option<Value> {
    Some(match name {
        "FamilyCreated" => json!({
            "event_type": "family_created", "family_id": F, "name": "Smith",
            "home_currency": "USD", "occurred_at": AT,
        }),
        "MemberInvited" => json!({
            "event_type": "member_invited", "family_id": F, "created_by": M,
            "invite_id": "00000000-0000-4000-8000-000000000003",
            "invite_token_hash": "ca55ceea2bd0618bfde6675690a3dc40b6b9311064e2772f89b60492ca0ee60c",
            "role": "member", "permissions": [], "occurred_at": AT,
        }),
        "MemberJoined" => json!({
            "event_type": "member_joined", "family_id": F, "member_id": M,
            "user_id": "00000000-0000-4000-8000-000000000005", "role": "member", "occurred_at": AT,
        }),
        "MemberRoleChanged" => json!({
            "event_type": "member_role_changed", "family_id": F, "member_id": M,
            "old_role": "member", "new_role": "child", "permissions": [],
            "changed_by": M, "occurred_at": AT,
        }),
        "MemberRemoved" => json!({
            "event_type": "member_removed", "family_id": F, "member_id": M,
            "removed_by": M, "occurred_at": AT,
        }),
        _ => return None,
    })
}

fn golden_accounts(name: &str) -> Option<Value> {
    Some(match name {
        "AccountRegistered" => json!({
            "event_type": "account_registered", "family_id": F, "account_id": A,
            "owner_member_id": M, "kind": "bank_account", "currency": "USD", "occurred_at": AT,
        }),
        "AccountBalanceSnapshotted" => json!({
            "event_type": "account_balance_snapshotted", "family_id": F, "account_id": A,
            "snapshot_id": "00000000-0000-7000-8000-000000000007", "year_month": "2026-10",
            "closing_balance": { "amount": "0", "currency": "USD" },
            "as_of": AT, "occurred_at": AT,
        }),
        _ => return None,
    })
}

fn golden_ledger(name: &str) -> Option<Value> {
    let amount = json!({ "amount": "25.00", "currency": "USD" });
    Some(match name {
        "TransactionRecorded" => json!({
            "event_type": "transaction_recorded", "family_id": F, "transaction_id": T8,
            "recorded_by": M, "kind": "expense", "amount": amount, "destination_amount": null,
            "source_account_id": A, "destination_account_id": null,
            "category_id": "00000000-0000-4000-8000-000000000009",
            "amendment_of_id": null, "occurred_at": AT,
        }),
        "TransactionReversed" => json!({
            "event_type": "transaction_reversed", "family_id": F,
            "reversal_transaction_id": "00000000-0000-7000-8000-00000000000a",
            "corrected_transaction_id": "00000000-0000-7000-8000-00000000000b",
            "amendment_of_id": T8, "original_kind": "expense", "category_id": null,
            "source_account_id": null, "destination_account_id": A,
            "amount": amount, "destination_amount": null,
            "original_occurred_at": AT, "corrected_occurred_at": AT,
            "reversed_by": M, "occurred_at": AT,
        }),
        "TransactionDeleted" => json!({
            "event_type": "transaction_deleted", "family_id": F, "transaction_id": T8,
            "kind": "expense", "amount": amount, "destination_amount": null,
            "category_id": null, "source_account_id": A, "destination_account_id": null,
            "original_occurred_at": AT, "deleted_by": M, "occurred_at": AT,
        }),
        _ => return None,
    })
}

fn golden_debt(name: &str) -> Option<Value> {
    let lk = "00000000-0000-4000-8000-00000000000c";
    let l = "00000000-0000-4000-8000-00000000000d";
    let p = "00000000-0000-7000-8000-00000000000e";
    let r = "00000000-0000-7000-8000-00000000000f";
    let amt250 = json!({ "amount": "250.00", "currency": "USD" });
    Some(match name {
        "LoanKindCreated" => json!({
            "event_type": "loan_kind_created", "family_id": F, "loan_kind_id": lk,
            "code": "custom_0123456789ab", "name": "Credit Prima Casa", "occurred_at": AT,
        }),
        "LoanRegistered" => json!({
            "event_type": "loan_registered", "family_id": F, "loan_id": l,
            "name": "Mortgage", "loan_kind_id": lk,
            "principal": { "amount": "10000.00", "currency": "USD" }, "occurred_at": AT,
        }),
        "LoanPaymentRecorded" => json!({
            "event_type": "loan_payment_recorded", "family_id": F, "loan_id": l,
            "loan_name": "Mortgage", "payment_id": p, "recorded_by": M,
            "source_account_id": A, "destination_account_id": null, "paid_date": "2026-12-10",
            "amount": amt250,
            "source_amount": { "amount": "4875.00", "currency": "MDL" },
            "principal_portion": { "amount": "200.00", "currency": "USD" },
            "interest_portion": { "amount": "50.00", "currency": "USD" },
            "remaining_balance": { "amount": "9800.00", "currency": "USD" },
            "occurred_at": AT,
        }),
        "LoanPaymentLedgerized" => json!({
            "event_type": "loan_payment_ledgerized", "family_id": F, "payment_id": p,
            "transaction_id": T8, "occurred_at": AT,
        }),
        "LoanPaidOff" => json!({
            "event_type": "loan_paid_off", "family_id": F, "loan_id": l, "occurred_at": AT,
        }),
        "LoanPaymentReversed" => json!({
            "event_type": "loan_payment_reversed", "family_id": F, "loan_id": l,
            "payment_id": p, "source_account_id": A, "amount": amt250,
            "principal_portion": { "amount": "200.00", "currency": "USD" },
            "reversed_by": M, "occurred_at": AT,
        }),
        "LoanPaymentReversalLedgerized" => json!({
            "event_type": "loan_payment_reversal_ledgerized", "family_id": F, "payment_id": p,
            "reversal_transaction_id": r, "amendment_of_id": T8,
            "source_account_id": null, "destination_account_id": A, "amount": amt250,
            "original_occurred_at": AT, "reversed_by": M, "occurred_at": AT,
        }),
        _ => return None,
    })
}

fn golden_recurring(name: &str) -> Option<Value> {
    let rp = "00000000-0000-4000-8000-000000000010";
    let rec = "00000000-0000-7000-8000-000000000011";
    let r = "00000000-0000-7000-8000-00000000000f";
    let amt250 = json!({ "amount": "250.00", "currency": "USD" });
    Some(match name {
        "RecurringPaymentRecorded" => json!({
            "event_type": "recurring_payment_recorded", "family_id": F,
            "recurring_payment_id": rp, "recurring_payment_name": "Rent", "record_id": rec,
            "payment_account_id": A, "category_id": "00000000-0000-4000-8000-000000000012",
            "actual_amount": amt250, "paid_date": "2026-12-05", "recorded_by": M,
            "occurred_at": AT,
        }),
        "RecurringPaymentLedgerized" => json!({
            "event_type": "recurring_payment_ledgerized", "family_id": F,
            "recurring_payment_id": rp, "record_id": rec, "transaction_id": T8,
            "occurred_at": AT,
        }),
        "RecurringPaymentRecordReversed" => json!({
            "event_type": "recurring_payment_record_reversed", "family_id": F,
            "recurring_payment_id": rp, "record_id": rec, "reversed_by": M, "occurred_at": AT,
        }),
        "RecurringPaymentReversalLedgerized" => json!({
            "event_type": "recurring_payment_reversal_ledgerized", "family_id": F,
            "recurring_payment_id": rp, "record_id": rec, "reversal_transaction_id": r,
            "amendment_of_id": T8, "source_account_id": null, "destination_account_id": A,
            "amount": amt250, "original_occurred_at": AT, "reversed_by": M, "occurred_at": AT,
        }),
        _ => return None,
    })
}

fn golden_budget(name: &str) -> Option<Value> {
    const B: &str = "00000000-0000-4000-8000-000000000014";
    Some(match name {
        "BudgetDraftCreated" => json!({
            "event_type": "budget_draft_created", "family_id": F, "budget_id": B,
            "year_month": "2027-01", "created_by": M, "occurred_at": AT,
        }),
        "BudgetApproved" => json!({
            "event_type": "budget_approved", "family_id": F, "budget_id": B,
            "year_month": "2027-01", "approved_by": M, "occurred_at": AT,
        }),
        _ => return None,
    })
}

fn golden(name: &str) -> Value {
    golden_family(name)
        .or_else(|| golden_accounts(name))
        .or_else(|| golden_ledger(name))
        .or_else(|| golden_debt(name))
        .or_else(|| golden_recurring(name))
        .or_else(|| golden_budget(name))
        .or_else(|| golden_planning(name))
        .unwrap_or_else(|| panic!("no golden JSON for {name}"))
}

fn golden_planning(name: &str) -> Option<Value> {
    let g = "00000000-0000-4000-8000-000000000015";
    let c = "00000000-0000-7000-8000-000000000016";
    let dst = "00000000-0000-4000-8000-000000000017";
    let rev = "00000000-0000-7000-8000-00000000000f";
    let amt100 = json!({ "amount": "100.00", "currency": "USD" });
    Some(match name {
        "GoalContributionRecorded" => json!({
            "event_type": "goal_contribution_recorded", "family_id": F, "goal_id": g,
            "goal_name": "Summer trip", "contribution_id": c, "source_account_id": A,
            "destination_account_id": dst, "amount": amt100, "contributed_date": "2026-12-14",
            "recorded_by": M, "occurred_at": AT,
        }),
        "GoalContributionLedgerized" => json!({
            "event_type": "goal_contribution_ledgerized", "family_id": F, "goal_id": g,
            "contribution_id": c, "transaction_id": T8, "occurred_at": AT,
        }),
        "GoalContributionReversed" => json!({
            "event_type": "goal_contribution_reversed", "family_id": F, "goal_id": g,
            "contribution_id": c, "source_account_id": A, "destination_account_id": dst,
            "reversed_by": M, "occurred_at": AT,
        }),
        "GoalContributionReversalLedgerized" => json!({
            "event_type": "goal_contribution_reversal_ledgerized", "family_id": F, "goal_id": g,
            "contribution_id": c, "reversal_transaction_id": rev, "amendment_of_id": T8,
            "source_account_id": dst, "destination_account_id": A, "amount": amt100,
            "original_occurred_at": AT, "reversed_by": M, "occurred_at": AT,
        }),
        _ => return None,
    })
}

#[test]
fn every_event_serializes_to_its_golden_json() {
    for (name, event) in samples() {
        let actual = serde_json::to_value(&event).unwrap_or(Value::Null);
        assert_eq!(actual, golden(name), "wire format changed for {name}");
    }
}

#[test]
fn every_golden_json_deserializes_back_to_the_same_event() {
    for (name, event) in samples() {
        let parsed: DomainEvent = serde_json::from_value(golden(name))
            .unwrap_or_else(|err| panic!("{name} no longer deserializes: {err}"));
        assert_eq!(parsed, event, "round trip changed for {name}");
    }
}

/// A `LoanPaymentRecorded` published before Sprint 5 B4 has no `source_amount` key; it must
/// still deserialize (redelivery, sweep backlog) and read as a same-currency payment.
#[test]
fn loan_payment_recorded_without_source_amount_reads_as_none() {
    let mut legacy = golden("LoanPaymentRecorded");
    if let Some(fields) = legacy.as_object_mut() {
        fields.remove("source_amount");
    }
    let parsed: DomainEvent = serde_json::from_value(legacy)
        .unwrap_or_else(|err| panic!("legacy LoanPaymentRecorded no longer parses: {err}"));
    assert!(matches!(
        parsed,
        DomainEvent::Debt(DebtEvent::LoanPaymentRecorded {
            source_amount: None,
            ..
        })
    ));
}

#[test]
fn detail_type_matches_the_published_event_name() {
    let samples = samples();
    assert_eq!(
        samples.len(),
        27,
        "a new DomainEvent variant needs a golden entry"
    );
    for (name, event) in samples {
        assert_eq!(event.detail_type(), name);
        assert_eq!(event.family_id(), family());
        assert_eq!(event.occurred_at(), at());
    }
}
