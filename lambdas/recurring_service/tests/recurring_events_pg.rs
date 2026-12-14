//! Layer 2a PostgreSQL 16 tests for the `recurring_events` consumer and reconciliation sweep
//! (`RC-33`, `RC-34`).
//!
//! Run with Docker active:
//! `cargo test -p recurring_service --test recurring_events_pg -- --ignored`

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use aws_lambda_events::event::sqs::{SqsEvent, SqsMessage};
use chrono::{DateTime, Duration, NaiveDate, SubsecRound, Utc};
use rust_decimal::Decimal;
use serde_json::json;
use sqlx::{PgPool, postgres::PgPoolOptions};
use testcontainers_modules::{
    postgres::Postgres,
    testcontainers::{ContainerAsync, ImageExt, runners::AsyncRunner},
};
use uuid::Uuid;

use domain::{
    accounts::{
        AccountKind, AccountName, PaymentAccount, PaymentAccountRepository, RegisterAccountParams,
    },
    events::DomainEvent,
    family::{Family, FamilyName, FamilyRepository, MemberDisplayName},
    ledger::{CategoryKind, LedgerEvent},
    recurring::{
        PaymentFrequency, RawDueDay, RawFrequencyConfig, RecordIdempotencyPayload,
        RecordLedgerStatus, RecordListFilter, RecordPaymentInput, RecordPaymentOutcome,
        RecurringEvent, RecurringKind, RecurringName, RecurringPayment, RecurringPaymentParams,
        RecurringPaymentRecord, RecurringPaymentRepository, Schedule,
    },
    shared_kernel::{
        AccountId, CategoryId, CurrencyCode, FamilyActor, FamilyId, PositiveMoney,
        RecurringPaymentId, RecurringPaymentRecordId, Role, SignedMoney, TransactionId, UserId,
    },
};
use infrastructure::{
    db::{
        migrations::run_postgres_migrations,
        seed::{SYSTEM_CATEGORIES, seed_system_categories},
    },
    events::SpyPublisher,
    repositories::{
        DsqlFamilyRepository, DsqlPaymentAccountRepository, DsqlRecurringPaymentRepository,
    },
};
use recurring_service::events::{handle_sqs_batch, run_reconciliation_sweep};

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p recurring_service --test recurring_events_pg -- --ignored)"]
async fn rc_33_recurring_events_links_expense_and_reversal_rows_once_and_resets_bookkeeping()
-> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let repo = DsqlRecurringPaymentRepository::new(pool.clone());
    let f = seed_fixture(&pool, "RC33 Family").await?;
    let item = insert_item(&repo, &f, "Water").await?;
    let p = record(&repo, &f, &item).await?;
    let now = Utc::now().trunc_subsecs(6);
    set_bookkeeping(&pool, p.id(), (3, Some(now - Duration::minutes(15)), None)).await?;

    // (a) RecurringPaymentLedgerized with T1, T1 again, then T2.
    let (t1, t2) = (expense_row(&pool, &f).await?, expense_row(&pool, &f).await?);
    for (idx, transaction_id) in [t1, t1, t2].into_iter().enumerate() {
        let event = DomainEvent::Ledger(LedgerEvent::RecurringPaymentLedgerized {
            family_id: f.family_id,
            recurring_payment_id: item.id(),
            record_id: p.id(),
            transaction_id,
            occurred_at: now,
        });
        assert_acknowledged(&repo, &format!("link-{idx}"), &event).await;
        assert_eq!(
            stored_record(&repo, &f, &item, p.id())
                .await?
                .linked_transaction_id(),
            Some(t1),
            "RC-33: the first stored expense row id stays"
        );
        assert_eq!(
            bookkeeping(&pool, p.id()).await?,
            (0, None, None),
            "RC-33: the first store resets the sweep bookkeeping"
        );
    }

    // (b) P reversed with no reversal row; RecurringPaymentReversalLedgerized X1 twice, then X2.
    reverse(&repo, &f, &item, &p).await?;
    set_bookkeeping(&pool, p.id(), (3, Some(now - Duration::minutes(15)), None)).await?;
    let (x1, x2) = (expense_row(&pool, &f).await?, expense_row(&pool, &f).await?);
    for (idx, reversal_transaction_id) in [x1, x1, x2].into_iter().enumerate() {
        let event = DomainEvent::Ledger(LedgerEvent::RecurringPaymentReversalLedgerized {
            family_id: f.family_id,
            recurring_payment_id: item.id(),
            record_id: p.id(),
            reversal_transaction_id,
            amendment_of_id: t1,
            source_account_id: Some(f.account_id),
            destination_account_id: None,
            amount: eur(4_500),
            original_occurred_at: now,
            reversed_by: f.owner.member_id(),
            occurred_at: now,
        });
        assert_acknowledged(&repo, &format!("reversal-{idx}"), &event).await;
        let stored = stored_record(&repo, &f, &item, p.id()).await?;
        assert_eq!(
            stored.reversal_transaction_id(),
            Some(x1),
            "RC-33: the first stored reversal row id stays"
        );
        assert_eq!(stored.linked_transaction_id(), Some(t1));
        assert_eq!(
            bookkeeping(&pool, p.id()).await?,
            (0, None, None),
            "RC-33: the first reversal store resets the sweep bookkeeping"
        );
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p recurring_service --test recurring_events_pg -- --ignored)"]
async fn rc_34_sweep_republishes_pending_records_and_reversals_and_marks_exhausted_failed()
-> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let repo = DsqlRecurringPaymentRepository::new(pool.clone());
    let f = seed_fixture(&pool, "RC34 Family").await?;
    let item = insert_item(&repo, &f, "Water").await?;
    let mut records = Vec::new();
    for _ in 0..7 {
        records.push(record(&repo, &f, &item).await?.id());
    }
    let [p1, p2, p3, p4, p5, p6, p7] = records[..] else {
        anyhow::bail!("seven records");
    };
    let now = Utc::now().trunc_subsecs(6);
    let ago = |minutes: i64| now - Duration::minutes(minutes);
    for (id, created) in [
        (p1, ago(11)),
        (p2, ago(5)),
        (p3, ago(11)),
        (p4, ago(11)),
        (p5, ago(11)),
        (p6, ago(60)),
        (p7, ago(11)),
    ] {
        set_created_at(&pool, id, created).await?;
    }
    link(&pool, p3, expense_row(&pool, &f).await?).await?;
    set_reversed(&pool, p4, ago(11), &f).await?;
    link(&pool, p5, expense_row(&pool, &f).await?).await?;
    set_reversed(&pool, p5, ago(11), &f).await?;
    set_bookkeeping(&pool, p6, (8, None, None)).await?;
    set_bookkeeping(&pool, p7, (0, None, Some(ago(30)))).await?;

    let spy = SpyPublisher::new();
    let report = run_reconciliation_sweep(&repo, &spy, now).await?;

    assert_eq!(
        report.republished_record_ids,
        vec![p1, p4],
        "RC-34: RecurringPaymentRecorded for P1 and P4, in created_at, id order"
    );
    assert_eq!(report.republished_reversal_record_ids, vec![p5]);
    assert_eq!(report.pending_count, 3);
    assert_eq!(
        report.failed_record_ids,
        vec![p6],
        "RC-34: P6 counted in the failed-ledgerization metric"
    );
    for republished in [p1, p4, p5] {
        assert_eq!(
            bookkeeping(&pool, republished).await?,
            (1, Some(now), None),
            "RC-34: each republish sets ledger_attempts += 1, last_republished_at = now"
        );
    }
    assert_eq!(
        bookkeeping(&pool, p2).await?,
        (0, None, None),
        "P2 untouched"
    );
    assert_eq!(
        bookkeeping(&pool, p3).await?,
        (0, None, None),
        "P3 untouched"
    );
    assert_eq!(
        bookkeeping(&pool, p6).await?,
        (8, None, Some(now)),
        "RC-34: P6 not republished, ledger_failed_at = now"
    );
    assert_eq!(
        bookkeeping(&pool, p7).await?,
        (0, None, Some(ago(30))),
        "P7 skipped"
    );

    let published = spy.events().await;
    assert_eq!(published.len(), 3);
    let mut recorded = Vec::new();
    let mut reversed = Vec::new();
    for event in &published {
        match event {
            DomainEvent::Recurring(RecurringEvent::RecurringPaymentRecorded {
                record_id,
                recurring_payment_name,
                ..
            }) => {
                assert_eq!(recurring_payment_name.as_ref(), "Water");
                recorded.push(*record_id);
            }
            DomainEvent::Recurring(RecurringEvent::RecurringPaymentRecordReversed {
                record_id,
                ..
            }) => reversed.push(*record_id),
            other => anyhow::bail!("unexpected republished event {other:?}"),
        }
    }
    assert_eq!(recorded, vec![p1, p4]);
    assert_eq!(reversed, vec![p5]);

    let statuses = ledger_statuses(&repo, &f, &item).await?;
    for (id, expected) in [
        (p1, RecordLedgerStatus::Pending),
        (p2, RecordLedgerStatus::Pending),
        (p3, RecordLedgerStatus::Ledgerized),
        (p4, RecordLedgerStatus::Pending),
        (p5, RecordLedgerStatus::Ledgerized),
        (p6, RecordLedgerStatus::Failed),
        (p7, RecordLedgerStatus::Failed),
    ] {
        assert_eq!(
            statuses.get(&id).copied(),
            Some(expected),
            "RC-34: ledger_status"
        );
    }

    // Operator reset makes P6 a candidate again (NULL last_republished_at first).
    operator_reset(&pool, &f, p6).await?;
    let later = now + Duration::minutes(15);
    let report = run_reconciliation_sweep(&repo, &SpyPublisher::new(), later).await?;
    assert_eq!(
        report.republished_record_ids.first().copied(),
        Some(p6),
        "RC-34: an operator reset makes a record a candidate again"
    );
    assert!(report.failed_record_ids.is_empty());
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p recurring_service --test recurring_events_pg -- --ignored)"]
async fn recurring_events_acknowledges_unrelated_events_and_unknown_records() -> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let repo = DsqlRecurringPaymentRepository::new(pool.clone());
    let f = seed_fixture(&pool, "Unrelated Family").await?;
    let item = insert_item(&repo, &f, "Water").await?;
    let p = record(&repo, &f, &item).await?;
    let now = Utc::now().trunc_subsecs(6);

    let unrelated = p.to_recorded_event(item.name(), now);
    assert_acknowledged(&repo, "unrelated", &unrelated).await;
    let unknown = DomainEvent::Ledger(LedgerEvent::RecurringPaymentLedgerized {
        family_id: f.family_id,
        recurring_payment_id: item.id(),
        record_id: RecurringPaymentRecordId::now_v7(),
        transaction_id: TransactionId::now_v7(),
        occurred_at: now,
    });
    assert_acknowledged(&repo, "unknown", &unknown).await;
    assert_eq!(
        stored_record(&repo, &f, &item, p.id())
            .await?
            .linked_transaction_id(),
        None
    );
    Ok(())
}

// ─── Fixtures ────────────────────────────────────────────────────────────────

struct Fixture {
    family_id: FamilyId,
    owner: FamilyActor,
    account_id: AccountId,
    category_id: CategoryId,
    now: DateTime<Utc>,
}

type Bookkeeping = (i16, Option<DateTime<Utc>>, Option<DateTime<Utc>>);

async fn assert_acknowledged(
    repo: &DsqlRecurringPaymentRepository,
    message_id: &str,
    event: &DomainEvent,
) {
    let envelope = json!({ "detail-type": event.detail_type(), "detail": event }).to_string();
    let mut msg = SqsMessage::default();
    msg.message_id = Some(message_id.to_owned());
    msg.body = Some(envelope);
    let mut batch = SqsEvent::default();
    batch.records = vec![msg];
    let response = handle_sqs_batch(repo, &batch).await;
    assert!(
        response.batch_item_failures.is_empty(),
        "RC-33: message {message_id} must be acknowledged"
    );
}

async fn insert_item(
    repo: &DsqlRecurringPaymentRepository,
    f: &Fixture,
    name: &str,
) -> Result<RecurringPayment> {
    let item = RecurringPayment::reconstitute(RecurringPaymentParams {
        id: RecurringPaymentId::new_v4(),
        family_id: f.family_id,
        name: RecurringName::try_new(name)?,
        kind: RecurringKind::Utility,
        amount: eur(4_500),
        is_variable_amount: false,
        schedule: Schedule::try_new(
            PaymentFrequency::Monthly,
            Some(RawFrequencyConfig {
                due_day: Some(RawDueDay::Number(15)),
                anchor_month: None,
            }),
        )?,
        payment_account_id: f.account_id,
        category_id: f.category_id,
        linked_loan_id: None,
        next_due_date: NaiveDate::from_ymd_opt(2026, 12, 15),
        is_active: true,
        notes: None,
        created_at: f.now - Duration::days(30),
        deleted_at: None,
    });
    repo.insert_new(&item).await?;
    Ok(item)
}

async fn record(
    repo: &DsqlRecurringPaymentRepository,
    f: &Fixture,
    item: &RecurringPayment,
) -> Result<RecurringPaymentRecord> {
    let key = Uuid::new_v4();
    let paid_date = f.now.date_naive();
    let expected = RecordIdempotencyPayload {
        recurring_payment_id: item.id(),
        recorded_by: f.owner.member_id(),
        actual_amount: eur(4_500),
        paid_date,
    };
    let (actor, now) = (f.owner, f.now);
    let (outcome, _) = repo
        .record_payment(
            f.family_id,
            item.id(),
            key,
            &expected,
            |current, account, category| {
                current.record_payment_at(
                    actor,
                    account,
                    category,
                    RecordPaymentInput {
                        actual_amount: SignedMoney::new(Decimal::new(4_500, 2), eur_code()),
                        paid_date,
                        idempotency_key: key,
                    },
                    now,
                )
            },
        )
        .await?;
    match outcome {
        RecordPaymentOutcome::Created(record) => Ok(record),
        RecordPaymentOutcome::Replayed(_) => anyhow::bail!("expected a new record"),
    }
}

async fn reverse(
    repo: &DsqlRecurringPaymentRepository,
    f: &Fixture,
    item: &RecurringPayment,
    target: &RecurringPaymentRecord,
) -> Result<()> {
    let actor = f.owner;
    let now = Utc::now().trunc_subsecs(6);
    repo.reverse_record(
        f.family_id,
        item.id(),
        target.id(),
        |current, record, latest, account| {
            current.reverse_latest_record_at(actor, latest, record, account, now)
        },
    )
    .await?;
    Ok(())
}

async fn all_records(
    repo: &DsqlRecurringPaymentRepository,
    f: &Fixture,
    item: &RecurringPayment,
) -> Result<Vec<RecurringPaymentRecord>> {
    Ok(repo
        .list_records_keyset(
            f.family_id,
            item.id(),
            RecordListFilter {
                cursor: None,
                fetch_limit: 50,
            },
        )
        .await?)
}

async fn stored_record(
    repo: &DsqlRecurringPaymentRepository,
    f: &Fixture,
    item: &RecurringPayment,
    id: RecurringPaymentRecordId,
) -> Result<RecurringPaymentRecord> {
    all_records(repo, f, item)
        .await?
        .into_iter()
        .find(|record| record.id() == id)
        .context("stored record")
}

async fn ledger_statuses(
    repo: &DsqlRecurringPaymentRepository,
    f: &Fixture,
    item: &RecurringPayment,
) -> Result<BTreeMap<RecurringPaymentRecordId, RecordLedgerStatus>> {
    Ok(all_records(repo, f, item)
        .await?
        .into_iter()
        .map(|record| (record.id(), record.ledger_status()))
        .collect())
}

/// Reads `(ledger_attempts, last_republished_at, ledger_failed_at)` of one record.
async fn bookkeeping(pool: &PgPool, id: RecurringPaymentRecordId) -> Result<Bookkeeping> {
    Ok(sqlx::query_as(
        "SELECT ledger_attempts, last_republished_at, ledger_failed_at \
         FROM recurring_payment_records WHERE id = $1",
    )
    .bind(id.into_inner())
    .fetch_one(pool)
    .await?)
}

async fn set_bookkeeping(
    pool: &PgPool,
    id: RecurringPaymentRecordId,
    (attempts, last_republished_at, failed_at): Bookkeeping,
) -> Result<()> {
    sqlx::query(
        "UPDATE recurring_payment_records \
         SET ledger_attempts = $2, last_republished_at = $3, ledger_failed_at = $4 \
         WHERE id = $1",
    )
    .bind(id.into_inner())
    .bind(attempts)
    .bind(last_republished_at)
    .bind(failed_at)
    .execute(pool)
    .await?;
    Ok(())
}

async fn set_created_at(
    pool: &PgPool,
    id: RecurringPaymentRecordId,
    created_at: DateTime<Utc>,
) -> Result<()> {
    sqlx::query("UPDATE recurring_payment_records SET created_at = $2 WHERE id = $1")
        .bind(id.into_inner())
        .bind(created_at)
        .execute(pool)
        .await?;
    Ok(())
}

async fn set_reversed(
    pool: &PgPool,
    id: RecurringPaymentRecordId,
    reversed_at: DateTime<Utc>,
    f: &Fixture,
) -> Result<()> {
    sqlx::query(
        "UPDATE recurring_payment_records SET reversed_at = $2, reversed_by = $3 WHERE id = $1",
    )
    .bind(id.into_inner())
    .bind(reversed_at)
    .bind(f.owner.member_id().into_inner())
    .execute(pool)
    .await?;
    Ok(())
}

async fn link(pool: &PgPool, id: RecurringPaymentRecordId, tx_id: TransactionId) -> Result<()> {
    sqlx::query("UPDATE recurring_payment_records SET linked_transaction_id = $2 WHERE id = $1")
        .bind(id.into_inner())
        .bind(tx_id.into_inner())
        .execute(pool)
        .await?;
    Ok(())
}

/// Operator runbook reset: tenant-qualified, one record.
async fn operator_reset(pool: &PgPool, f: &Fixture, id: RecurringPaymentRecordId) -> Result<()> {
    sqlx::query(
        "UPDATE recurring_payment_records SET ledger_attempts = 0, ledger_failed_at = NULL \
         WHERE family_id = $1 AND id = $2",
    )
    .bind(f.family_id.into_inner())
    .bind(id.into_inner())
    .execute(pool)
    .await?;
    Ok(())
}

/// A plain `expense` ledger row a record link can point at (FK target).
async fn expense_row(pool: &PgPool, f: &Fixture) -> Result<TransactionId> {
    let id = TransactionId::now_v7();
    sqlx::query(
        "INSERT INTO ledger_transactions ( \
            id, family_id, recorded_by, kind, amount_value, amount_currency, \
            source_account_id, category_id, occurred_at, idempotency_key \
         ) VALUES ($1, $2, $3, 'expense', 45, 'EUR', $4, $5, $6, $7)",
    )
    .bind(id.into_inner())
    .bind(f.family_id.into_inner())
    .bind(f.owner.member_id().into_inner())
    .bind(f.account_id.into_inner())
    .bind(f.category_id.into_inner())
    .bind(f.now)
    .bind(Uuid::new_v4())
    .execute(pool)
    .await?;
    Ok(id)
}

fn eur_code() -> CurrencyCode {
    CurrencyCode::try_new("EUR").unwrap_or_else(|err| panic!("valid currency: {err}"))
}

fn eur(cents: i64) -> PositiveMoney {
    PositiveMoney::new(Decimal::new(cents, 2), eur_code())
        .unwrap_or_else(|err| panic!("positive amount: {err}"))
}

async fn start_migrated_postgres() -> Result<(ContainerAsync<Postgres>, PgPool)> {
    let container = Postgres::default().with_tag("16-alpine").start().await?;
    let host = container.get_host().await?;
    let port = container.get_host_port_ipv4(5432).await?;
    let url = format!("postgres://postgres:postgres@{host}:{port}/postgres");
    let pool = PgPoolOptions::new()
        .max_connections(6)
        .connect(&url)
        .await?;
    run_postgres_migrations(&pool).await?;
    seed_system_categories(&pool).await?;
    Ok((container, pool))
}

/// A family with its owner, a EUR bank account and the first system expense category.
async fn seed_fixture(pool: &PgPool, name: &str) -> Result<Fixture> {
    let now = Utc::now().trunc_subsecs(6);
    let (family, _) = Family::create_at(
        FamilyName::try_new(name)?,
        eur_code(),
        UserId::new_v4(),
        MemberDisplayName::try_new("Owner")?,
        now,
    )?;
    let owner = FamilyActor::new(family.members()[0].id(), Role::Owner, &[]);
    let family_id = family.id();
    DsqlFamilyRepository::new(pool.clone())
        .insert_new(&family)
        .await?;
    let (account, _) = PaymentAccount::register_at(
        RegisterAccountParams {
            family_id,
            actor: owner,
            owner_member_id: owner.member_id(),
            name: AccountName::try_new("Checking")?,
            kind: AccountKind::BankAccount,
            currency: eur_code(),
            opening_balance: SignedMoney::zero(eur_code()),
            credit_limit: None,
            last_four: None,
            bank_name: None,
            color: None,
            included_in_budget: true,
        },
        now,
    )?;
    DsqlPaymentAccountRepository::new(pool.clone())
        .insert_new(&account)
        .await?;
    let category = SYSTEM_CATEGORIES
        .iter()
        .find(|c| c.kind == CategoryKind::Expense)
        .context("a system expense category")?;
    Ok(Fixture {
        family_id,
        owner,
        account_id: account.id(),
        category_id: CategoryId::from_uuid_unchecked(category.id),
        now,
    })
}
