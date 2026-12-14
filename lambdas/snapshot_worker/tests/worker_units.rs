//! Pure-function tests for `snapshot_worker`: invocation parsing, batch collapsing, month math.

use std::collections::BTreeMap;

use chrono::{DateTime, TimeZone, Utc};
use rust_decimal::Decimal;
use serde_json::{Value, json};

use domain::{
    events::DomainEvent,
    family::FamilyEvent,
    ledger::{LedgerEvent, TransactionKind},
    shared_kernel::{
        AccountId, CategoryId, CurrencyCode, FamilyId, MemberId, PositiveMoney, TransactionId,
        YearMonth,
    },
};
use snapshot_worker::{
    JobKind, ScheduledJob, WorkerInput, parse_input,
    targets::{affected_accounts, merge_earliest},
    worker::{plan_batch, previous_month},
};

fn utc(y: i32, m: u32, d: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, m, d, 12, 0, 0)
        .single()
        .unwrap_or(DateTime::UNIX_EPOCH)
}

fn ym(raw: &str) -> YearMonth {
    YearMonth::try_new(raw).unwrap_or_else(|_| panic!("invalid year month {raw}"))
}

fn usd(cents: i64) -> PositiveMoney {
    let code = CurrencyCode::try_new("USD").unwrap_or_else(|_| panic!("USD"));
    PositiveMoney::new(Decimal::new(cents, 2), code).unwrap_or_else(|_| panic!("money"))
}

fn deleted_event(family_id: FamilyId, account: AccountId, original: DateTime<Utc>) -> DomainEvent {
    DomainEvent::Ledger(LedgerEvent::TransactionDeleted {
        family_id,
        transaction_id: TransactionId::now_v7(),
        kind: TransactionKind::Expense,
        amount: usd(1_000),
        destination_amount: None,
        category_id: Some(CategoryId::new_v4()),
        source_account_id: Some(account),
        destination_account_id: None,
        original_occurred_at: original,
        deleted_by: MemberId::new_v4(),
        occurred_at: utc(2026, 12, 3),
    })
}

fn recorded_transfer(
    family_id: FamilyId,
    src: AccountId,
    dst: AccountId,
    at: DateTime<Utc>,
) -> DomainEvent {
    DomainEvent::Ledger(LedgerEvent::TransactionRecorded {
        family_id,
        transaction_id: TransactionId::now_v7(),
        recorded_by: MemberId::new_v4(),
        kind: TransactionKind::Transfer,
        amount: usd(5_000),
        destination_amount: None,
        source_account_id: Some(src),
        destination_account_id: Some(dst),
        category_id: None,
        amendment_of_id: None,
        occurred_at: at,
    })
}

fn sqs_record(message_id: &str, event: &DomainEvent) -> Value {
    let envelope = json!({
        "version": "0",
        "detail-type": event.detail_type(),
        "source": "familyledger.ledger_service",
        "detail": event,
    });
    json!({ "messageId": message_id, "body": envelope.to_string() })
}

fn records_of(input: WorkerInput) -> Vec<aws_lambda_events::event::sqs::SqsMessage> {
    match input {
        WorkerInput::Sqs(event) => event.records,
        WorkerInput::Job(job) => panic!("expected SQS input, got {job:?}"),
    }
}

#[test]
fn parse_input_distinguishes_scheduler_jobs_from_sqs_batches() {
    let sweep = parse_input(json!({ "job": "nightly_sweep" })).ok();
    assert!(matches!(
        sweep,
        Some(WorkerInput::Job(ScheduledJob {
            job: JobKind::NightlySweep
        }))
    ));
    let close = parse_input(json!({ "job": "month_end_close" })).ok();
    assert!(matches!(
        close,
        Some(WorkerInput::Job(ScheduledJob {
            job: JobKind::MonthEndClose
        }))
    ));
    assert!(parse_input(json!({ "job": "unknown" })).is_err());
    assert!(matches!(
        parse_input(json!({ "Records": [] })),
        Ok(WorkerInput::Sqs(_))
    ));
}

#[test]
fn affected_accounts_uses_original_business_month_for_deletes_and_both_legs_for_transfers() {
    let family_id = FamilyId::new_v4();
    let (a, b) = (AccountId::new_v4(), AccountId::new_v4());

    let deleted = affected_accounts(&deleted_event(family_id, a, utc(2026, 8, 20)));
    assert_eq!(deleted.ok(), Some(vec![((family_id, a), ym("2026-08"))]));

    let transfer = affected_accounts(&recorded_transfer(family_id, a, b, utc(2026, 11, 2)));
    assert_eq!(
        transfer.ok(),
        Some(vec![
            ((family_id, a), ym("2026-11")),
            ((family_id, b), ym("2026-11"))
        ])
    );

    let reversal_ledgerized = DomainEvent::Ledger(LedgerEvent::LoanPaymentReversalLedgerized {
        family_id,
        payment_id: domain::shared_kernel::LoanPaymentId::now_v7(),
        reversal_transaction_id: TransactionId::now_v7(),
        amendment_of_id: TransactionId::now_v7(),
        source_account_id: None,
        destination_account_id: Some(a),
        amount: usd(25_000),
        original_occurred_at: utc(2026, 9, 10),
        reversed_by: MemberId::new_v4(),
        occurred_at: utc(2026, 12, 3),
    });
    assert_eq!(
        affected_accounts(&reversal_ledgerized).ok(),
        Some(vec![((family_id, a), ym("2026-09"))])
    );

    let unrelated = DomainEvent::Family(FamilyEvent::MemberRemoved {
        family_id,
        member_id: MemberId::new_v4(),
        removed_by: MemberId::new_v4(),
        occurred_at: utc(2026, 11, 2),
    });
    assert_eq!(affected_accounts(&unrelated).ok(), Some(Vec::new()));
}

#[test]
fn merge_earliest_keeps_the_minimum_month_per_account() {
    let key = (FamilyId::new_v4(), AccountId::new_v4());
    let mut targets = BTreeMap::new();
    merge_earliest(&mut targets, key, ym("2026-10"));
    merge_earliest(&mut targets, key, ym("2026-08"));
    merge_earliest(&mut targets, key, ym("2026-11"));
    assert_eq!(targets.get(&key), Some(&ym("2026-08")));
}

#[test]
fn plan_batch_collapses_per_account_and_flags_unparseable_messages() {
    let family_id = FamilyId::new_v4();
    let (a, b) = (AccountId::new_v4(), AccountId::new_v4());
    let payload = json!({ "Records": [
        sqs_record("m1", &recorded_transfer(family_id, a, b, utc(2026, 11, 2))),
        sqs_record("m2", &deleted_event(family_id, a, utc(2026, 9, 5))),
        { "messageId": "m3", "body": "not json" },
    ]});
    let records = parse_input(payload).map(records_of).unwrap_or_default();
    let plan = plan_batch(&records);

    assert_eq!(plan.targets.get(&(family_id, a)), Some(&ym("2026-09")));
    assert_eq!(plan.targets.get(&(family_id, b)), Some(&ym("2026-11")));
    let a_messages: Vec<&str> = plan.messages_by_account[&(family_id, a)]
        .iter()
        .map(String::as_str)
        .collect();
    assert_eq!(a_messages, vec!["m1", "m2"]);
    assert_eq!(
        plan.unparseable
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        vec!["m3"]
    );
}

#[test]
fn previous_month_wraps_across_year_boundary() {
    assert_eq!(previous_month(utc(2026, 12, 1)).ok(), Some(ym("2026-11")));
    assert_eq!(previous_month(utc(2027, 1, 1)).ok(), Some(ym("2026-12")));
}
