//! Layer 2a PostgreSQL 16 integration tests for [`DsqlRecurringPaymentRepository`].
//!
//! Run with Docker active:
//! `cargo test -p infrastructure --test recurring_payment_repository_pg -- --ignored`

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, NaiveDate, SubsecRound, Utc};
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgPoolOptions, types::Decimal};
use testcontainers_modules::{
    postgres::Postgres,
    testcontainers::{ContainerAsync, ImageExt, runners::AsyncRunner},
};
use uuid::Uuid;

use domain::{
    accounts::{
        AccountKind, AccountName, PaymentAccount, PaymentAccountRepository, RegisterAccountParams,
    },
    debt::{
        AnnualInterestRate, LinkedObligationsReader, Loan, LoanName, LoanRepository,
        RegisterLoanParams,
    },
    errors::DomainError,
    family::{Family, FamilyName, FamilyRepository, MemberDisplayName},
    ledger::CategoryKind,
    recurring::{
        PaymentFrequency, RawDueDay, RawFrequencyConfig, RecordIdempotencyPayload,
        RecordListFilter, RecordPaymentInput, RecordPaymentOutcome, RecurringError, RecurringKind,
        RecurringListFilter, RecurringName, RecurringNotes, RecurringPayment,
        RecurringPaymentParams, RecurringPaymentRecord, RecurringPaymentRepository, Schedule,
    },
    shared_kernel::{
        AccountId, CategoryId, CurrencyCode, FamilyActor, FamilyId, LoanId, NonNegativeMoney,
        PositiveMoney, Role, SignedMoney, UserId,
    },
};
use infrastructure::{
    db::{
        migrations::run_postgres_migrations,
        seed::{
            SYSTEM_CATEGORIES, SYSTEM_LOAN_KINDS, seed_system_categories, seed_system_loan_kinds,
        },
    },
    repositories::{
        DsqlFamilyRepository, DsqlLinkedObligationsReader, DsqlLoanKindRepository,
        DsqlLoanRepository, DsqlPaymentAccountRepository, DsqlRecurringPaymentRepository,
    },
};

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn rc_14_list_and_find_filter_inactive_and_deleted_isolate_families_and_round_trip()
-> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let repo = DsqlRecurringPaymentRepository::new(pool.clone());
    let f1 = seed_fixture(&pool, "RC14 One").await?;
    let f2 = seed_fixture(&pool, "RC14 Two").await?;

    let mut r1 = f1.item("Water", d(2027, 2, 28));
    r1.schedule = annual_last_day_of_february()?;
    r1.kind = RecurringKind::Utility;
    r1.notes = Some(RecurringNotes::try_new("Paid by card")?);
    r1.is_variable_amount = true;
    let r1 = RecurringPayment::reconstitute(r1);
    let mut r2 = f1.item("Gym", d(2027, 3, 1));
    r2.is_active = false;
    let r2 = RecurringPayment::reconstitute(r2);
    let mut r3 = f1.item("Old rent", d(2027, 1, 1));
    r3.deleted_at = Some(f1.now);
    let r3 = RecurringPayment::reconstitute(r3);
    let r4 = RecurringPayment::reconstitute(f2.item("Other family", d(2027, 1, 1)));
    for item in [&r1, &r2, &r3, &r4] {
        repo.insert_new(item).await?;
    }

    let active = repo
        .list_for_family(f1.family_id, RecurringListFilter::default())
        .await?;
    assert_eq!(ids(&active), vec![r1.id()], "RC-14: include_inactive=false");
    let all = repo
        .list_for_family(
            f1.family_id,
            RecurringListFilter {
                include_inactive: true,
                linked_loan_id: None,
            },
        )
        .await?;
    assert_eq!(
        ids(&all),
        vec![r1.id(), r2.id()],
        "RC-14: soft-deleted never listed"
    );

    let found_r3 = repo
        .find_by_id(f1.family_id, r3.id())
        .await?
        .context("RC-14: soft-deleted item stays findable")?;
    assert_eq!(found_r3.deleted_at(), Some(f1.now));
    assert_eq!(
        found_r3.ensure_not_deleted(),
        Err(DomainError::Recurring(
            RecurringError::RecurringPaymentDeleted {
                recurring_payment_id: r3.id()
            }
        ))
    );
    assert!(
        repo.find_by_id(f1.family_id, r4.id()).await?.is_none(),
        "RC-14: another family's item is None"
    );

    let loaded_r1 = repo
        .find_by_id(f1.family_id, r1.id())
        .await?
        .context("R1 must load")?;
    assert_eq!(loaded_r1, r1, "RC-14: every field round-trips");
    assert_eq!(
        stored_frequency_config(&pool, &r1).await?,
        json!({"due_day": "last", "anchor_month": 2}),
        "RC-14: frequency_config stays that JSON"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn list_orders_by_due_date_nulls_last_then_name_and_stores_irregular_as_empty_config()
-> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let repo = DsqlRecurringPaymentRepository::new(pool.clone());
    let f = seed_fixture(&pool, "Order Family").await?;

    let water = RecurringPayment::reconstitute(f.item("Water", d(2027, 1, 5)));
    let insurance = RecurringPayment::reconstitute(f.item("Home insurance", d(2026, 12, 20)));
    let mut repair = f.item("Car repair", d(2026, 12, 1));
    repair.schedule = Schedule::try_new(PaymentFrequency::Irregular, None)?;
    repair.next_due_date = None;
    let repair = RecurringPayment::reconstitute(repair);
    let internet = RecurringPayment::reconstitute(f.item("Internet", d(2026, 12, 20)));
    for item in [&water, &insurance, &repair, &internet] {
        repo.insert_new(item).await?;
    }

    let listed = repo
        .list_for_family(f.family_id, RecurringListFilter::default())
        .await?;
    assert_eq!(
        ids(&listed),
        vec![insurance.id(), internet.id(), water.id(), repair.id()]
    );
    assert_eq!(stored_frequency_config(&pool, &repair).await?, json!({}));
    let loaded = repo
        .find_by_id(f.family_id, repair.id())
        .await?
        .context("irregular item must load")?;
    assert_eq!(loaded, repair);
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn update_persists_changes_rolls_back_on_error_and_is_scoped_to_the_family() -> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let repo = DsqlRecurringPaymentRepository::new(pool.clone());
    let f1 = seed_fixture(&pool, "Update One").await?;
    let f2 = seed_fixture(&pool, "Update Two").await?;
    let item = RecurringPayment::reconstitute(f1.item("Rent", d(2027, 1, 15)));
    repo.insert_new(&item).await?;

    let actor = f1.owner;
    let now = f1.now;
    let updated = repo
        .update(f1.family_id, item.id(), |current| {
            let events = current.soft_delete_at(actor, now)?;
            Ok((current.clone(), events))
        })
        .await?;
    assert!(updated.events.is_empty());
    assert_eq!(updated.value.deleted_at(), Some(now));

    let rollback = repo
        .update(f1.family_id, item.id(), |_| {
            Err::<((), _), DomainError>(DomainError::InvariantViolation {
                message: "abort".to_owned(),
            })
        })
        .await;
    assert!(matches!(
        rollback,
        Err(DomainError::InvariantViolation { .. })
    ));

    let reloaded = repo
        .find_by_id(f1.family_id, item.id())
        .await?
        .context("item must reload")?;
    assert_eq!(reloaded, updated.value);

    let foreign = repo
        .update(f2.family_id, item.id(), |current| {
            Ok((current.clone(), Vec::new()))
        })
        .await;
    assert_eq!(
        foreign.err(),
        Some(DomainError::Recurring(
            RecurringError::RecurringPaymentNotFound {
                recurring_payment_id: item.id()
            }
        ))
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn record_payment_creates_record_advances_due_date_and_replays_by_idempotency_key()
-> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let repo = DsqlRecurringPaymentRepository::new(pool.clone());
    let f = seed_fixture(&pool, "Record Family").await?;
    let item = RecurringPayment::reconstitute(f.item("Water", d(2026, 12, 15)));
    repo.insert_new(&item).await?;

    let key = Uuid::new_v4();
    let (outcome, events) = record(&repo, &f, &item, 4_500, key).await?;
    let RecordPaymentOutcome::Created(created) = outcome else {
        anyhow::bail!("first record must be Created");
    };
    assert_eq!(events.len(), 1);
    assert_eq!(created.prev_next_due_date(), Some(d(2026, 12, 15)));
    assert_eq!(created.linked_transaction_id(), None);
    let reloaded = repo
        .find_by_id(f.family_id, item.id())
        .await?
        .context("item reload")?;
    assert_eq!(reloaded.next_due_date(), Some(d(2027, 1, 15)));

    let (replayed, replay_events) = record(&repo, &f, &item, 4_500, key).await?;
    assert_eq!(replayed, RecordPaymentOutcome::Replayed(created.clone()));
    assert!(replay_events.is_empty());
    let after_replay = repo
        .find_by_id(f.family_id, item.id())
        .await?
        .context("item reload")?;
    assert_eq!(after_replay.next_due_date(), Some(d(2027, 1, 15)));

    let conflict = record(&repo, &f, &item, 4_600, key).await;
    assert_eq!(
        conflict.err(),
        Some(DomainError::IdempotencyConflict {
            idempotency_key: key
        })
    );

    let records = list_records(&repo, &f, &item, None, 10).await?;
    assert_eq!(records, vec![created]);
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn reverse_record_allows_only_the_latest_restores_due_date_and_scopes_to_the_item()
-> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let repo = DsqlRecurringPaymentRepository::new(pool.clone());
    let f = seed_fixture(&pool, "Reverse Family").await?;
    let item = RecurringPayment::reconstitute(f.item("Water", d(2026, 12, 15)));
    let other = RecurringPayment::reconstitute(f.item("Gas", d(2026, 12, 15)));
    repo.insert_new(&item).await?;
    repo.insert_new(&other).await?;
    let p1 = created(record(&repo, &f, &item, 4_500, Uuid::new_v4()).await?)?;
    let p2 = created(record(&repo, &f, &item, 4_500, Uuid::new_v4()).await?)?;

    let not_latest = reverse(&repo, &f, &item, &p1).await;
    assert_eq!(
        not_latest.err(),
        Some(DomainError::Recurring(
            RecurringError::RecordNotReversible { record_id: p1.id() }
        ))
    );
    let foreign_item = reverse(&repo, &f, &other, &p2).await;
    assert_eq!(
        foreign_item.err(),
        Some(DomainError::Recurring(
            RecurringError::RecurringPaymentNotFound {
                recurring_payment_id: other.id()
            }
        ))
    );

    let (reversed, events) = reverse(&repo, &f, &item, &p2).await?;
    assert_eq!(events.len(), 1);
    assert_eq!(reversed.reversed_at(), Some(f.now));
    assert_eq!(reversed.reversed_by(), Some(f.owner.member_id()));
    let reloaded = repo
        .find_by_id(f.family_id, item.id())
        .await?
        .context("item reload")?;
    assert_eq!(reloaded.next_due_date(), p2.prev_next_due_date());

    let stored = list_records(&repo, &f, &item, None, 10).await?;
    assert_eq!(stored[0], reversed);
    assert!(
        reverse(&repo, &f, &item, &p1).await.is_ok(),
        "P1 is now latest"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn list_records_keyset_pages_newest_first_by_id_and_links_once() -> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let repo = DsqlRecurringPaymentRepository::new(pool.clone());
    let f = seed_fixture(&pool, "Keyset Family").await?;
    let item = RecurringPayment::reconstitute(f.item("Water", d(2026, 12, 15)));
    repo.insert_new(&item).await?;
    let mut ids = Vec::new();
    for _ in 0..5 {
        ids.push(created(record(&repo, &f, &item, 4_500, Uuid::new_v4()).await?)?.id());
    }

    let first = list_records(&repo, &f, &item, None, 3).await?;
    let first_ids: Vec<_> = first.iter().map(RecurringPaymentRecord::id).collect();
    assert_eq!(first_ids, vec![ids[4], ids[3], ids[2]]);
    let second = list_records(&repo, &f, &item, Some(ids[2]), 3).await?;
    let second_ids: Vec<_> = second.iter().map(RecurringPaymentRecord::id).collect();
    assert_eq!(second_ids, vec![ids[1], ids[0]]);

    let t1 = insert_expense_row(&pool, &f).await?;
    let t2 = insert_expense_row(&pool, &f).await?;
    repo.link_record_transaction(f.family_id, ids[0], t1)
        .await?;
    repo.link_record_transaction(f.family_id, ids[0], t2)
        .await?;
    let linked = list_records(&repo, &f, &item, Some(ids[1]), 1).await?;
    assert_eq!(linked[0].linked_transaction_id(), Some(t1));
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

impl Fixture {
    /// A monthly (due day 15) EUR 45.00 item created 30 days ago.
    fn item(&self, name: &str, next_due_date: NaiveDate) -> RecurringPaymentParams {
        RecurringPaymentParams {
            id: domain::shared_kernel::RecurringPaymentId::new_v4(),
            family_id: self.family_id,
            name: RecurringName::try_new(name).unwrap_or_else(|err| panic!("valid name: {err}")),
            kind: RecurringKind::Utility,
            amount: eur(4_500),
            is_variable_amount: false,
            schedule: monthly_on_15th().unwrap_or_else(|err| panic!("valid schedule: {err}")),
            payment_account_id: self.account_id,
            category_id: self.category_id,
            linked_loan_id: None,
            next_due_date: Some(next_due_date),
            is_active: true,
            notes: None,
            created_at: self.now - Duration::days(30),
            deleted_at: None,
        }
    }
}

async fn record(
    repo: &DsqlRecurringPaymentRepository,
    f: &Fixture,
    item: &RecurringPayment,
    cents: i64,
    key: Uuid,
) -> Result<(RecordPaymentOutcome, Vec<domain::events::DomainEvent>), DomainError> {
    let paid_date = f.now.date_naive();
    let expected = RecordIdempotencyPayload {
        recurring_payment_id: item.id(),
        recorded_by: f.owner.member_id(),
        actual_amount: eur(cents),
        paid_date,
    };
    let (actor, now) = (f.owner, f.now);
    repo.record_payment(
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
                    actual_amount: SignedMoney::new(Decimal::new(cents, 2), eur_code()),
                    paid_date,
                    idempotency_key: key,
                },
                now,
            )
        },
    )
    .await
}

async fn reverse(
    repo: &DsqlRecurringPaymentRepository,
    f: &Fixture,
    item: &RecurringPayment,
    target: &RecurringPaymentRecord,
) -> Result<(RecurringPaymentRecord, Vec<domain::events::DomainEvent>), DomainError> {
    let (actor, now) = (f.owner, f.now);
    repo.reverse_record(
        f.family_id,
        item.id(),
        target.id(),
        |current, record, latest, account| {
            current.reverse_latest_record_at(actor, latest, record, account, now)
        },
    )
    .await
}

async fn list_records(
    repo: &DsqlRecurringPaymentRepository,
    f: &Fixture,
    item: &RecurringPayment,
    cursor: Option<domain::shared_kernel::RecurringPaymentRecordId>,
    fetch_limit: u32,
) -> Result<Vec<RecurringPaymentRecord>> {
    Ok(repo
        .list_records_keyset(
            f.family_id,
            item.id(),
            RecordListFilter {
                cursor,
                fetch_limit,
            },
        )
        .await?)
}

fn created(
    result: (RecordPaymentOutcome, Vec<domain::events::DomainEvent>),
) -> Result<RecurringPaymentRecord> {
    match result.0 {
        RecordPaymentOutcome::Created(record) => Ok(record),
        RecordPaymentOutcome::Replayed(_) => anyhow::bail!("expected a new record"),
    }
}

fn ids(items: &[RecurringPayment]) -> Vec<domain::shared_kernel::RecurringPaymentId> {
    items.iter().map(RecurringPayment::id).collect()
}

async fn stored_frequency_config(pool: &PgPool, item: &RecurringPayment) -> Result<Value> {
    Ok(sqlx::query_scalar::<_, Value>(
        "SELECT frequency_config FROM recurring_payments WHERE family_id = $1 AND id = $2",
    )
    .bind(item.family_id().into_inner())
    .bind(item.id().into_inner())
    .fetch_one(pool)
    .await?)
}

/// A plain `expense` ledger row the record links can point at (FK target).
async fn insert_expense_row(
    pool: &PgPool,
    f: &Fixture,
) -> Result<domain::shared_kernel::TransactionId> {
    let id = domain::shared_kernel::TransactionId::now_v7();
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

fn monthly_on_15th() -> Result<Schedule, DomainError> {
    Schedule::try_new(
        PaymentFrequency::Monthly,
        Some(RawFrequencyConfig {
            due_day: Some(RawDueDay::Number(15)),
            anchor_month: None,
        }),
    )
}

fn annual_last_day_of_february() -> Result<Schedule, DomainError> {
    Schedule::try_new(
        PaymentFrequency::Annual,
        Some(RawFrequencyConfig {
            due_day: Some(RawDueDay::Text("last".to_owned())),
            anchor_month: Some(2),
        }),
    )
}

fn eur_code() -> CurrencyCode {
    CurrencyCode::try_new("EUR").unwrap_or_else(|err| panic!("valid currency: {err}"))
}

fn eur(cents: i64) -> PositiveMoney {
    PositiveMoney::new(Decimal::new(cents, 2), eur_code())
        .unwrap_or_else(|err| panic!("positive amount: {err}"))
}

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap_or(NaiveDate::MIN)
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
    seed_system_loan_kinds(&pool).await?;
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

async fn seed_loan(pool: &PgPool, f: &Fixture, name: &str, currency: &str) -> Result<LoanId> {
    use domain::debt::LoanKindRepository;

    let kind_id = domain::shared_kernel::LoanKindId::from_uuid_unchecked(SYSTEM_LOAN_KINDS[0].id);
    let kind = DsqlLoanKindRepository::new(pool.clone())
        .find_visible_by_id(f.family_id, kind_id)
        .await?
        .context("seeded system loan kind")?;
    let code = CurrencyCode::try_new(currency)?;
    let (loan, _) = Loan::register_at(
        RegisterLoanParams {
            family_id: f.family_id,
            actor: f.owner,
            name: LoanName::try_new(name)?,
            lender: None,
            principal: PositiveMoney::new(Decimal::new(1_000_000, 2), code.clone())?,
            current_balance: Some(PositiveMoney::new(
                Decimal::new(1_000_000, 2),
                code.clone(),
            )?),
            annual_interest_rate: AnnualInterestRate::from_percent_str("12")?,
            monthly_payment: PositiveMoney::new(Decimal::new(25_000, 2), code)?,
            next_payment_date: d(2027, 1, 15),
            payment_due_day: Some(15),
            opened_date: d(2025, 1, 1),
            expected_payoff_date: None,
        },
        &kind,
        f.now,
    )?;
    let id = loan.id();
    DsqlLoanRepository::new(pool.clone())
        .insert_new(&loan)
        .await?;
    Ok(id)
}

fn schedule_for(freq: PaymentFrequency) -> Result<Schedule, DomainError> {
    match freq {
        PaymentFrequency::Monthly => monthly_on_15th(),
        PaymentFrequency::Quarterly | PaymentFrequency::Annual => Schedule::try_new(
            freq,
            Some(RawFrequencyConfig {
                due_day: Some(RawDueDay::Number(1)),
                anchor_month: Some(3),
            }),
        ),
        PaymentFrequency::Irregular => Schedule::try_new(PaymentFrequency::Irregular, None),
    }
}

struct ItemSpec<'a> {
    name: &'a str,
    kind: RecurringKind,
    freq: PaymentFrequency,
    amount_cents: i64,
    currency: &'a str,
    linked_loan_id: Option<LoanId>,
    is_active: bool,
    deleted: bool,
}

async fn insert_item(
    repo: &DsqlRecurringPaymentRepository,
    f: &Fixture,
    spec: ItemSpec<'_>,
) -> Result<()> {
    let mut params = f.item(spec.name, d(2027, 1, 15));
    params.kind = spec.kind;
    params.schedule = schedule_for(spec.freq)?;
    params.amount = PositiveMoney::new(
        Decimal::new(spec.amount_cents, 2),
        CurrencyCode::try_new(spec.currency)?,
    )?;
    params.linked_loan_id = spec.linked_loan_id;
    params.is_active = spec.is_active;
    params.deleted_at = spec.deleted.then_some(f.now);
    if spec.freq == PaymentFrequency::Irregular {
        params.next_due_date = None;
    }
    repo.insert_new(&RecurringPayment::reconstitute(params))
        .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn rc_21_obligations_by_loan_rounds_per_item_and_isolates_families() -> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let repo = DsqlRecurringPaymentRepository::new(pool.clone());
    let reader = DsqlLinkedObligationsReader::new(pool.clone());
    let f1 = seed_fixture(&pool, "RC21 One").await?;
    let f2 = seed_fixture(&pool, "RC21 Two").await?;

    let l1 = seed_loan(&pool, &f1, "L1", "EUR").await?;
    let l2 = seed_loan(&pool, &f1, "L2", "MDL").await?;
    let l3 = seed_loan(&pool, &f1, "L3", "EUR").await?;
    let l4 = seed_loan(&pool, &f1, "L4", "EUR").await?;
    let l9 = seed_loan(&pool, &f2, "L9", "EUR").await?;

    let f1_specs = [
        // I1, I2: Annual 1000.00 EUR -> 83.33 each; I3: Monthly 25.50 EUR -> 192.16 (not 192.17).
        ItemSpec {
            name: "I1",
            kind: RecurringKind::Insurance,
            freq: PaymentFrequency::Annual,
            amount_cents: 100_000,
            currency: "EUR",
            linked_loan_id: Some(l1),
            is_active: true,
            deleted: false,
        },
        ItemSpec {
            name: "I2",
            kind: RecurringKind::Insurance,
            freq: PaymentFrequency::Annual,
            amount_cents: 100_000,
            currency: "EUR",
            linked_loan_id: Some(l1),
            is_active: true,
            deleted: false,
        },
        ItemSpec {
            name: "I3",
            kind: RecurringKind::Insurance,
            freq: PaymentFrequency::Monthly,
            amount_cents: 2_550,
            currency: "EUR",
            linked_loan_id: Some(l1),
            is_active: true,
            deleted: false,
        },
        // I4: inactive, I5: soft-deleted -> excluded.
        ItemSpec {
            name: "I4",
            kind: RecurringKind::Insurance,
            freq: PaymentFrequency::Quarterly,
            amount_cents: 10_000,
            currency: "EUR",
            linked_loan_id: Some(l1),
            is_active: false,
            deleted: false,
        },
        ItemSpec {
            name: "I5",
            kind: RecurringKind::Insurance,
            freq: PaymentFrequency::Monthly,
            amount_cents: 4_000,
            currency: "EUR",
            linked_loan_id: Some(l1),
            is_active: true,
            deleted: true,
        },
        // I6: Quarterly 250.00 MDL -> 83.33 MDL.
        ItemSpec {
            name: "I6",
            kind: RecurringKind::Insurance,
            freq: PaymentFrequency::Quarterly,
            amount_cents: 25_000,
            currency: "MDL",
            linked_loan_id: Some(l2),
            is_active: true,
            deleted: false,
        },
        // I7: Irregular 500.00 EUR -> share 0, L3 absent.
        ItemSpec {
            name: "I7",
            kind: RecurringKind::Insurance,
            freq: PaymentFrequency::Irregular,
            amount_cents: 50_000,
            currency: "EUR",
            linked_loan_id: Some(l3),
            is_active: true,
            deleted: false,
        },
        // I8: unlinked subscription -> excluded.
        ItemSpec {
            name: "I8",
            kind: RecurringKind::Subscription,
            freq: PaymentFrequency::Monthly,
            amount_cents: 999,
            currency: "EUR",
            linked_loan_id: None,
            is_active: true,
            deleted: false,
        },
    ];
    for spec in f1_specs {
        insert_item(&repo, &f1, spec).await?;
    }
    // I9: family F2 -> isolated.
    insert_item(
        &repo,
        &f2,
        ItemSpec {
            name: "I9",
            kind: RecurringKind::Insurance,
            freq: PaymentFrequency::Monthly,
            amount_cents: 7_000,
            currency: "EUR",
            linked_loan_id: Some(l9),
            is_active: true,
            deleted: false,
        },
    )
    .await?;

    let map = reader.obligations_by_loan(f1.family_id).await?;
    assert_eq!(map.len(), 2);
    assert_eq!(
        map.get(&l1),
        Some(&NonNegativeMoney::new(
            Decimal::new(19_216, 2),
            CurrencyCode::try_new("EUR")?
        )?)
    );
    assert_eq!(
        map.get(&l2),
        Some(&NonNegativeMoney::new(
            Decimal::new(8_333, 2),
            CurrencyCode::try_new("MDL")?
        )?)
    );
    assert!(!map.contains_key(&l3), "irregular-only loan is absent");
    assert!(
        !map.contains_key(&l4),
        "loan without linked insurance is absent"
    );
    assert!(!map.contains_key(&l9), "other family's loan is isolated");
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn ln_58_linked_obligations_and_counts_match_insurance_set_s() -> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let repo = DsqlRecurringPaymentRepository::new(pool.clone());
    let reader = DsqlLinkedObligationsReader::new(pool.clone());
    let f = seed_fixture(&pool, "LN58 One").await?;
    let f2 = seed_fixture(&pool, "LN58 Two").await?;

    let l1 = seed_loan(&pool, &f, "L1", "EUR").await?;
    let l2 = seed_loan(&pool, &f, "L2", "EUR").await?;
    let l3 = seed_loan(&pool, &f, "L3", "EUR").await?;
    let l_other = seed_loan(&pool, &f2, "LO", "EUR").await?;

    // Insurance set S:
    let specs = [
        ItemSpec {
            name: "I1",
            kind: RecurringKind::Insurance,
            freq: PaymentFrequency::Monthly,
            amount_cents: 2_500,
            currency: "EUR",
            linked_loan_id: Some(l1),
            is_active: true,
            deleted: false,
        },
        ItemSpec {
            name: "I2",
            kind: RecurringKind::Insurance,
            freq: PaymentFrequency::Annual,
            amount_cents: 100_000,
            currency: "EUR",
            linked_loan_id: Some(l1),
            is_active: true,
            deleted: false,
        },
        ItemSpec {
            name: "I3",
            kind: RecurringKind::Insurance,
            freq: PaymentFrequency::Quarterly,
            amount_cents: 30_000,
            currency: "EUR",
            linked_loan_id: Some(l1),
            is_active: false,
            deleted: false,
        },
        ItemSpec {
            name: "I4",
            kind: RecurringKind::Insurance,
            freq: PaymentFrequency::Monthly,
            amount_cents: 4_000,
            currency: "EUR",
            linked_loan_id: Some(l1),
            is_active: true,
            deleted: true,
        },
        ItemSpec {
            name: "I5",
            kind: RecurringKind::Insurance,
            freq: PaymentFrequency::Irregular,
            amount_cents: 50_000,
            currency: "EUR",
            linked_loan_id: Some(l2),
            is_active: true,
            deleted: false,
        },
        ItemSpec {
            name: "I6",
            kind: RecurringKind::Insurance,
            freq: PaymentFrequency::Quarterly,
            amount_cents: 30_000,
            currency: "EUR",
            linked_loan_id: Some(l2),
            is_active: true,
            deleted: false,
        },
    ];
    for spec in specs {
        insert_item(&repo, &f, spec).await?;
    }
    insert_item(
        &repo,
        &f2,
        ItemSpec {
            name: "IO",
            kind: RecurringKind::Insurance,
            freq: PaymentFrequency::Monthly,
            amount_cents: 5_000,
            currency: "EUR",
            linked_loan_id: Some(l_other),
            is_active: true,
            deleted: false,
        },
    )
    .await?;

    let obligations = reader.obligations_by_loan(f.family_id).await?;
    assert_eq!(obligations.len(), 2);
    assert_eq!(
        obligations.get(&l1),
        Some(&NonNegativeMoney::new(Decimal::new(10_833, 2), eur_code())?)
    );
    assert_eq!(
        obligations.get(&l2),
        Some(&NonNegativeMoney::new(Decimal::new(10_000, 2), eur_code())?)
    );
    assert!(!obligations.contains_key(&l3));
    assert!(!obligations.contains_key(&l_other));

    let counts = reader.linked_insurance_counts(f.family_id).await?;
    assert_eq!(counts.get(&l1).copied(), Some(2));
    assert_eq!(counts.get(&l2).copied(), Some(2));
    assert!(!counts.contains_key(&l3));
    assert!(!counts.contains_key(&l_other));
    Ok(())
}
