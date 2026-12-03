//! Layer 2a cross-context PostgreSQL 16 integration tests for
//! [`DsqlAccountLedgerDeltaReader`] and [`DsqlAccountSnapshotRepository`]
//! combined with [`DsqlPaymentAccountRepository`], [`DsqlTransactionRepository`],
//! [`derive_current_balance`], and [`compute_month_end_snapshot`].
//!
//! Run with Docker active:
//! `cargo test -p infrastructure -- --ignored`

use anyhow::{Context, Result};
use chrono::{DateTime, SubsecRound, TimeZone, Utc};
use sqlx::{PgPool, postgres::PgPoolOptions, types::Decimal};
use testcontainers_modules::{
    postgres::Postgres,
    testcontainers::{ContainerAsync, ImageExt, runners::AsyncRunner},
};
use uuid::Uuid;

use domain::{
    entities::{
        AccountBalanceSnapshot, AmendTransactionParams, AmendedPair, Family, PaymentAccount,
        RecordExpenseParams, RecordIncomeParams, RecordTransferParams, RegisterAccountParams,
        Transaction, TransactionIdempotencyPayload, compute_month_end_snapshot,
        derive_current_balance,
    },
    errors::DomainError,
    events::DomainEvent,
    ports::{
        AccountLedgerDeltaReader, AccountSnapshotRepository, AmendOutcome, FamilyRepository,
        PaymentAccountRepository, RecordOutcome, TransactionRepository,
    },
    value_objects::{
        AccountId, AccountKind, AccountName, CategoryId, CurrencyCode, FamilyId, FamilyName,
        MemberDisplayName, MemberId, PositiveMoney, Role, SignedMoney, TransactionId,
        TransactionKind, UserId, YearMonth,
    },
};
use infrastructure::{
    db::{
        migrations::run_postgres_migrations,
        seed::{SYSTEM_CATEGORIES, seed_system_categories},
    },
    repositories::{
        DsqlAccountLedgerDeltaReader, DsqlAccountSnapshotRepository, DsqlFamilyRepository,
        DsqlPaymentAccountRepository, DsqlTransactionRepository,
    },
};

struct CrossContextRepos {
    families: DsqlFamilyRepository,
    accounts: DsqlPaymentAccountRepository,
    transactions: DsqlTransactionRepository,
    deltas: DsqlAccountLedgerDeltaReader,
    snapshots: DsqlAccountSnapshotRepository,
}

struct FamilyFixture {
    family_id: FamilyId,
    owner_member_id: MemberId,
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn derived_balance_reflects_cross_currency_transfers_amendments_and_soft_deletes()
-> Result<()> {
    let (_container, repos) = start_repos().await?;
    let fam = seed_family(&repos.families, "Cross Context Home").await?;
    let t0 = utc(2026, 10, 1, 9, 0, 0)?;

    let mdl_acct = register_account(
        &repos.accounts,
        &fam,
        "Moldova Checking",
        AccountKind::BankAccount,
        "MDL",
        Decimal::new(1000000, 2),
        t0,
    )
    .await?;
    let eur_acct = register_account(
        &repos.accounts,
        &fam,
        "Euro Travel Card",
        AccountKind::DebitCard,
        "EUR",
        Decimal::new(10000, 2),
        t0,
    )
    .await?;

    let salary_id = CategoryId::from_uuid(SYSTEM_CATEGORIES[0].id);
    let groceries_id = CategoryId::from_uuid(SYSTEM_CATEGORIES[4].id);

    record_fx_transfer(
        &repos.transactions,
        &fam,
        mdl_acct.id(),
        eur_acct.id(),
        PositiveMoney::new(Decimal::new(380000, 2), CurrencyCode::try_new("MDL")?)?,
        PositiveMoney::new(Decimal::new(20000, 2), CurrencyCode::try_new("EUR")?)?,
        utc(2026, 10, 4, 12, 0, 0)?,
    )
    .await?;

    let orig_mdl_exp = record_expense(
        &repos.transactions,
        &fam,
        mdl_acct.id(),
        groceries_id,
        PositiveMoney::new(Decimal::new(50000, 2), CurrencyCode::try_new("MDL")?)?,
        utc(2026, 10, 6, 14, 0, 0)?,
    )
    .await?;
    let _amended = amend_expense(
        &repos.transactions,
        &fam,
        orig_mdl_exp.id(),
        mdl_acct.id(),
        groceries_id,
        PositiveMoney::new(Decimal::new(35000, 2), CurrencyCode::try_new("MDL")?)?,
        utc(2026, 10, 7, 15, 0, 0)?,
    )
    .await?;

    let deleted_eur_exp = record_expense(
        &repos.transactions,
        &fam,
        eur_acct.id(),
        groceries_id,
        PositiveMoney::new(Decimal::new(4550, 2), CurrencyCode::try_new("EUR")?)?,
        utc(2026, 10, 8, 10, 0, 0)?,
    )
    .await?;
    soft_delete_tx(
        &repos.transactions,
        &fam,
        deleted_eur_exp.id(),
        utc(2026, 10, 8, 11, 0, 0)?,
    )
    .await?;

    record_income(
        &repos.transactions,
        &fam,
        eur_acct.id(),
        salary_id,
        PositiveMoney::new(Decimal::new(2500, 2), CurrencyCode::try_new("EUR")?)?,
        utc(2026, 10, 9, 10, 0, 0)?,
    )
    .await?;

    let mdl_movements = repos
        .deltas
        .list_active_movements_after(fam.family_id, mdl_acct.id(), None, None)
        .await?;
    let eur_movements = repos
        .deltas
        .list_active_movements_after(fam.family_id, eur_acct.id(), None, None)
        .await?;

    let mdl_balance = derive_current_balance(&mdl_acct, None, &mdl_movements)?;
    let eur_balance = derive_current_balance(&eur_acct, None, &eur_movements)?;

    assert_eq!(mdl_balance.amount(), Decimal::new(585000, 2));
    assert_eq!(mdl_balance.currency().as_str(), "MDL");
    assert_eq!(eur_balance.amount(), Decimal::new(32500, 2));
    assert_eq!(eur_balance.currency().as_str(), "EUR");
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn month_end_snapshots_upsert_idempotently_chain_months_and_handle_ac13_amendment()
-> Result<()> {
    let (_container, repos) = start_repos().await?;
    let fam = seed_family(&repos.families, "Snapshot Chain Home").await?;
    let usd_acct = register_account(
        &repos.accounts,
        &fam,
        "Primary Checking",
        AccountKind::BankAccount,
        "USD",
        Decimal::new(100000, 2),
        utc(2026, 10, 1, 0, 0, 0)?,
    )
    .await?;

    let salary_id = CategoryId::from_uuid(SYSTEM_CATEGORIES[0].id);
    let groceries_id = CategoryId::from_uuid(SYSTEM_CATEGORIES[4].id);

    record_income(
        &repos.transactions,
        &fam,
        usd_acct.id(),
        salary_id,
        PositiveMoney::new(Decimal::new(50000, 2), CurrencyCode::try_new("USD")?)?,
        utc(2026, 10, 5, 10, 0, 0)?,
    )
    .await?;
    let oct_expense = record_expense(
        &repos.transactions,
        &fam,
        usd_acct.id(),
        groceries_id,
        PositiveMoney::new(Decimal::new(20000, 2), CurrencyCode::try_new("USD")?)?,
        utc(2026, 10, 15, 10, 0, 0)?,
    )
    .await?;

    let oct = YearMonth::from_ym(2026, 10)?;
    let nov = YearMonth::from_ym(2026, 11)?;

    let oct_snap = compute_and_upsert_snapshot(
        &repos,
        &usd_acct,
        oct,
        utc(2026, 11, 1, 0, 5, 0)?,
    )
    .await?;
    assert_eq!(oct_snap.id().as_uuid().get_version_num(), 7);
    assert_eq!(oct_snap.closing_balance().amount(), Decimal::new(130000, 2));

    let recomputed_at = utc(2026, 11, 1, 1, 0, 0)?;
    let _recomputed = compute_and_upsert_snapshot(&repos, &usd_acct, oct, recomputed_at).await?;
    let after_upsert = repos
        .snapshots
        .list_for_account(fam.family_id, usd_acct.id(), None, 10)
        .await?;
    assert_eq!(after_upsert.len(), 1);
    assert_eq!(after_upsert[0].id(), oct_snap.id());
    assert_eq!(after_upsert[0].computed_at(), recomputed_at);
    assert_eq!(
        after_upsert[0].closing_balance().amount(),
        Decimal::new(130000, 2)
    );

    // AC-13: Post-snapshot amendment in November targeting October's expense (+200 - 250 = -50).
    let _ac13_pair = amend_expense(
        &repos.transactions,
        &fam,
        oct_expense.id(),
        usd_acct.id(),
        groceries_id,
        PositiveMoney::new(Decimal::new(25000, 2), CurrencyCode::try_new("USD")?)?,
        utc(2026, 11, 5, 10, 0, 0)?,
    )
    .await?;
    record_expense(
        &repos.transactions,
        &fam,
        usd_acct.id(),
        groceries_id,
        PositiveMoney::new(Decimal::new(10000, 2), CurrencyCode::try_new("USD")?)?,
        utc(2026, 11, 10, 10, 0, 0)?,
    )
    .await?;

    let closed_oct = repos
        .snapshots
        .find_latest(fam.family_id, usd_acct.id())
        .await?
        .context("closed October snapshot must still exist")?;
    assert_eq!(closed_oct.year_month(), oct);
    assert_eq!(
        closed_oct.closing_balance().amount(),
        Decimal::new(130000, 2)
    );

    let nov_deltas = repos
        .deltas
        .list_active_movements_after(
            fam.family_id,
            usd_acct.id(),
            Some(closed_oct.year_month().end_of_month_utc()),
            None,
        )
        .await?;
    let live_nov_balance = derive_current_balance(&usd_acct, Some(&closed_oct), &nov_deltas)?;
    assert_eq!(live_nov_balance.amount(), Decimal::new(115000, 2));

    let nov_snap = compute_and_upsert_snapshot(
        &repos,
        &usd_acct,
        nov,
        utc(2026, 12, 1, 0, 5, 0)?,
    )
    .await?;
    assert_eq!(nov_snap.year_month(), nov);
    assert_eq!(nov_snap.closing_balance().amount(), Decimal::new(115000, 2));

    let latest = repos
        .snapshots
        .find_latest(fam.family_id, usd_acct.id())
        .await?
        .context("latest snapshot should be November")?;
    assert_eq!(latest.year_month(), nov);

    let prior = repos
        .snapshots
        .find_latest_before(fam.family_id, usd_acct.id(), nov)
        .await?
        .context("prior snapshot before November should be October")?;
    assert_eq!(prior.year_month(), oct);
    assert!(
        repos
            .snapshots
            .find_latest_before(fam.family_id, usd_acct.id(), oct)
            .await?
            .is_none()
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn snapshot_keyset_pagination_and_cross_tenant_isolation() -> Result<()> {
    let (_container, repos) = start_repos().await?;
    let fam_a = seed_family(&repos.families, "Snapshot Tenant A").await?;
    let fam_b = seed_family(&repos.families, "Snapshot Tenant B").await?;
    let acct_a = register_account(
        &repos.accounts,
        &fam_a,
        "Tenant A Checking",
        AccountKind::BankAccount,
        "USD",
        Decimal::new(50000, 2),
        utc(2026, 6, 1, 0, 0, 0)?,
    )
    .await?;

    let groceries_id = CategoryId::from_uuid(SYSTEM_CATEGORIES[4].id);
    record_expense(
        &repos.transactions,
        &fam_a,
        acct_a.id(),
        groceries_id,
        PositiveMoney::new(Decimal::new(5000, 2), CurrencyCode::try_new("USD")?)?,
        utc(2026, 7, 15, 12, 0, 0)?,
    )
    .await?;

    for (month, computed_month) in [(7, 8), (8, 9), (9, 10), (10, 11)] {
        let ym = YearMonth::from_ym(2026, month)?;
        compute_and_upsert_snapshot(
            &repos,
            &acct_a,
            ym,
            utc(2026, computed_month, 1, 0, 5, 0)?,
        )
        .await?;
    }

    let page1 = repos
        .snapshots
        .list_for_account(fam_a.family_id, acct_a.id(), None, 2)
        .await?;
    assert_eq!(year_months(&page1), vec!["2026-10", "2026-09"]);

    let page2 = repos
        .snapshots
        .list_for_account(fam_a.family_id, acct_a.id(), Some(page1[1].year_month()), 2)
        .await?;
    assert_eq!(year_months(&page2), vec!["2026-08", "2026-07"]);

    let page3 = repos
        .snapshots
        .list_for_account(fam_a.family_id, acct_a.id(), Some(page2[1].year_month()), 2)
        .await?;
    assert!(page3.is_empty());

    assert!(
        repos
            .snapshots
            .find_latest(fam_b.family_id, acct_a.id())
            .await?
            .is_none()
    );
    assert!(
        repos
            .snapshots
            .find_latest_before(fam_b.family_id, acct_a.id(), YearMonth::from_ym(2026, 12)?)
            .await?
            .is_none()
    );
    assert!(
        repos
            .snapshots
            .list_for_account(fam_b.family_id, acct_a.id(), None, 10)
            .await?
            .is_empty()
    );
    assert!(
        repos
            .deltas
            .list_active_movements_after(fam_b.family_id, acct_a.id(), None, None)
            .await?
            .is_empty()
    );
    Ok(())
}

async fn start_repos() -> Result<(ContainerAsync<Postgres>, CrossContextRepos)> {
    let (container, pool) = start_migrated_postgres().await?;
    seed_system_categories(&pool).await?;
    let repos = CrossContextRepos {
        families: DsqlFamilyRepository::new(pool.clone()),
        accounts: DsqlPaymentAccountRepository::new(pool.clone()),
        transactions: DsqlTransactionRepository::new(pool.clone()),
        deltas: DsqlAccountLedgerDeltaReader::new(pool.clone()),
        snapshots: DsqlAccountSnapshotRepository::new(pool),
    };
    Ok((container, repos))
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
    Ok((container, pool))
}

async fn seed_family(repo: &DsqlFamilyRepository, name: &str) -> Result<FamilyFixture> {
    let now = Utc::now().trunc_subsecs(6);
    let owner_user_id = UserId::new_v4();
    let (family, _) = Family::create_at(
        FamilyName::try_new(name)?,
        CurrencyCode::try_new("USD")?,
        owner_user_id,
        MemberDisplayName::try_new("Owner")?,
        now,
    )?;
    let owner_member_id = family.members()[0].id();
    repo.insert_new(&family).await?;
    Ok(FamilyFixture {
        family_id: family.id(),
        owner_member_id,
    })
}

async fn register_account(
    repo: &DsqlPaymentAccountRepository,
    fam: &FamilyFixture,
    name: &str,
    kind: AccountKind,
    currency: &str,
    opening: Decimal,
    now: DateTime<Utc>,
) -> Result<PaymentAccount> {
    let cur = CurrencyCode::try_new(currency)?;
    let (account, _) = PaymentAccount::register_at(
        RegisterAccountParams {
            family_id: fam.family_id,
            caller_member_id: fam.owner_member_id,
            caller_role: Role::Owner,
            caller_permissions: vec![],
            owner_member_id: fam.owner_member_id,
            name: AccountName::try_new(name)?,
            kind,
            currency: cur.clone(),
            opening_balance: SignedMoney::new(opening, cur),
            credit_limit: None,
            last_four: None,
            bank_name: None,
            color: None,
            included_in_budget: true,
        },
        now,
    )?;
    repo.insert_new(&account).await?;
    Ok(account)
}

async fn compute_and_upsert_snapshot(
    repos: &CrossContextRepos,
    account: &PaymentAccount,
    target_month: YearMonth,
    now: DateTime<Utc>,
) -> Result<AccountBalanceSnapshot> {
    let prior = repos
        .snapshots
        .find_latest_before(account.family_id(), account.id(), target_month)
        .await?;
    let after = prior.as_ref().map(|s| s.year_month().end_of_month_utc());
    let movements = repos
        .deltas
        .list_active_movements_after(
            account.family_id(),
            account.id(),
            after,
            Some(target_month.end_of_month_utc()),
        )
        .await?;
    let (snapshot, events) =
        compute_month_end_snapshot(account, prior.as_ref(), target_month, &movements, now)?;
    assert!(matches!(
        events.as_slice(),
        [DomainEvent::AccountBalanceSnapshotted { .. }]
    ));
    repos.snapshots.upsert(&snapshot).await?;
    Ok(snapshot)
}

async fn record_income(
    repo: &DsqlTransactionRepository,
    fam: &FamilyFixture,
    dest_id: AccountId,
    cat_id: CategoryId,
    amount: PositiveMoney,
    occurred_at: DateTime<Utc>,
) -> Result<Transaction> {
    let key = Uuid::new_v4();
    let expected = TransactionIdempotencyPayload {
        kind: TransactionKind::Income,
        amount: amount.clone(),
        destination_amount: None,
        source_account_id: None,
        destination_account_id: Some(dest_id),
        category_id: Some(cat_id),
        tags: vec![],
        description: None,
        occurred_at,
    };
    let (owner, family_id) = (fam.owner_member_id, fam.family_id);
    let (outcome, _) = repo
        .record(family_id, key, &expected, None, Some(dest_id), Some(cat_id), move |ctx| {
            let dst = ctx
                .destination_account
                .as_ref()
                .ok_or(DomainError::AccountNotFound { account_id: dest_id })?;
            Transaction::record_income_at(
                RecordIncomeParams {
                    family_id,
                    caller_member_id: owner,
                    caller_role: Role::Owner,
                    caller_permissions: &[],
                    destination_account: dst,
                    category: ctx.category.as_ref(),
                    amount: amount.clone(),
                    tags: vec![],
                    description: None,
                    occurred_at,
                    idempotency_key: key,
                },
                occurred_at,
            )
        })
        .await?;
    match outcome {
        RecordOutcome::Created(tx) => Ok(tx),
        RecordOutcome::Replayed(_) => anyhow::bail!("expected Created income"),
    }
}

async fn record_expense(
    repo: &DsqlTransactionRepository,
    fam: &FamilyFixture,
    source_id: AccountId,
    cat_id: CategoryId,
    amount: PositiveMoney,
    occurred_at: DateTime<Utc>,
) -> Result<Transaction> {
    let key = Uuid::new_v4();
    let expected = TransactionIdempotencyPayload {
        kind: TransactionKind::Expense,
        amount: amount.clone(),
        destination_amount: None,
        source_account_id: Some(source_id),
        destination_account_id: None,
        category_id: Some(cat_id),
        tags: vec![],
        description: None,
        occurred_at,
    };
    let (owner, family_id) = (fam.owner_member_id, fam.family_id);
    let (outcome, _) = repo
        .record(family_id, key, &expected, Some(source_id), None, Some(cat_id), move |ctx| {
            let src = ctx
                .source_account
                .as_ref()
                .ok_or(DomainError::AccountNotFound { account_id: source_id })?;
            Transaction::record_expense_at(
                RecordExpenseParams {
                    family_id,
                    caller_member_id: owner,
                    caller_role: Role::Owner,
                    caller_permissions: &[],
                    source_account: src,
                    category: ctx.category.as_ref(),
                    amount: amount.clone(),
                    tags: vec![],
                    description: None,
                    occurred_at,
                    idempotency_key: key,
                },
                occurred_at,
            )
        })
        .await?;
    match outcome {
        RecordOutcome::Created(tx) => Ok(tx),
        RecordOutcome::Replayed(_) => anyhow::bail!("expected Created expense"),
    }
}

async fn record_fx_transfer(
    repo: &DsqlTransactionRepository,
    fam: &FamilyFixture,
    source_id: AccountId,
    dest_id: AccountId,
    amount: PositiveMoney,
    destination_amount: PositiveMoney,
    occurred_at: DateTime<Utc>,
) -> Result<Transaction> {
    let key = Uuid::new_v4();
    let expected = TransactionIdempotencyPayload {
        kind: TransactionKind::Transfer,
        amount: amount.clone(),
        destination_amount: Some(destination_amount.clone()),
        source_account_id: Some(source_id),
        destination_account_id: Some(dest_id),
        category_id: None,
        tags: vec![],
        description: None,
        occurred_at,
    };
    let (owner, family_id) = (fam.owner_member_id, fam.family_id);
    let (outcome, _) = repo
        .record(family_id, key, &expected, Some(source_id), Some(dest_id), None, move |ctx| {
            let src = ctx
                .source_account
                .as_ref()
                .ok_or(DomainError::AccountNotFound { account_id: source_id })?;
            let dst = ctx
                .destination_account
                .as_ref()
                .ok_or(DomainError::AccountNotFound { account_id: dest_id })?;
            Transaction::record_transfer_at(
                RecordTransferParams {
                    family_id,
                    caller_member_id: owner,
                    caller_role: Role::Owner,
                    caller_permissions: &[],
                    source_account: src,
                    destination_account: dst,
                    category: ctx.category.as_ref(),
                    amount: amount.clone(),
                    destination_amount: Some(destination_amount.clone()),
                    tags: vec![],
                    description: None,
                    occurred_at,
                    idempotency_key: key,
                },
                occurred_at,
            )
        })
        .await?;
    match outcome {
        RecordOutcome::Created(tx) => Ok(tx),
        RecordOutcome::Replayed(_) => anyhow::bail!("expected Created fx transfer"),
    }
}

async fn amend_expense(
    repo: &DsqlTransactionRepository,
    fam: &FamilyFixture,
    target_id: TransactionId,
    source_id: AccountId,
    cat_id: CategoryId,
    amount: PositiveMoney,
    occurred_at: DateTime<Utc>,
) -> Result<AmendedPair> {
    let key = Uuid::new_v4();
    let expected = TransactionIdempotencyPayload {
        kind: TransactionKind::Expense,
        amount: amount.clone(),
        destination_amount: None,
        source_account_id: Some(source_id),
        destination_account_id: None,
        category_id: Some(cat_id),
        tags: vec![],
        description: None,
        occurred_at,
    };
    let (owner, family_id) = (fam.owner_member_id, fam.family_id);
    let (outcome, _) = repo
        .amend(
            family_id,
            target_id,
            key,
            &expected,
            Some(source_id),
            None,
            Some(cat_id),
            move |original, state, ctx| {
                Transaction::amend_at(
                    AmendTransactionParams {
                        original,
                        is_already_amended: state.is_already_amended,
                        original_accounts: &state.touched_accounts,
                        caller_member_id: owner,
                        caller_role: Role::Owner,
                        caller_permissions: &[],
                        corrected_kind: TransactionKind::Expense,
                        source_account: ctx.source_account.as_ref(),
                        destination_account: ctx.destination_account.as_ref(),
                        category: ctx.category.as_ref(),
                        amount: amount.clone(),
                        destination_amount: None,
                        tags: vec![],
                        description: None,
                        occurred_at,
                        idempotency_key: key,
                    },
                    occurred_at,
                )
            },
        )
        .await?;
    match outcome {
        AmendOutcome::Created(pair) => Ok(pair),
        AmendOutcome::Replayed(_) => anyhow::bail!("expected Created amendment"),
    }
}

async fn soft_delete_tx(
    repo: &DsqlTransactionRepository,
    fam: &FamilyFixture,
    target_id: TransactionId,
    now: DateTime<Utc>,
) -> Result<()> {
    let owner = fam.owner_member_id;
    repo.soft_delete(fam.family_id, target_id, move |tx, state| {
        tx.soft_delete_at(
            owner,
            Role::Owner,
            &[],
            state.is_already_amended,
            &state.touched_accounts,
            now,
        )
    })
    .await?;
    Ok(())
}

fn utc(year: i32, month: u32, day: u32, h: u32, m: u32, s: u32) -> Result<DateTime<Utc>> {
    Utc.with_ymd_and_hms(year, month, day, h, m, s)
        .single()
        .context("invalid UTC timestamp")
}

fn year_months(snaps: &[AccountBalanceSnapshot]) -> Vec<String> {
    snaps.iter().map(|s| s.year_month().as_str()).collect()
}
