//! Layer 2a cross-context PostgreSQL 16 integration tests for
//! [`DsqlAccountBalanceReader`], [`DsqlAccountLedgerDeltaReader`], and [`DsqlAccountSnapshotRepository`]
//! combined with [`DsqlPaymentAccountRepository`], [`DsqlTransactionRepository`],
//! [`derive_current_balance`], and [`compute_snapshots_forward`] (`T1`–`T4`, `T6`, `T7`, `T10`–`T16`).
//!
//! Run with Docker active:
//! `cargo test -p infrastructure -- --ignored`

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, SubsecRound, TimeZone, Utc};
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
        Transaction, TransactionIdempotencyPayload, compute_snapshots_forward,
        derive_current_balance, ensure_month_closed,
    },
    errors::DomainError,
    events::DomainEvent,
    ports::{
        AccountBalanceReader, AccountLedgerDeltaReader, AccountSnapshotRepository, AmendOutcome,
        FamilyRepository, PaymentAccountRepository, RebuildScope, RecordOutcome,
        SnapshotMaintenanceReader, TransactionRepository,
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
        DsqlAccountBalanceReader, DsqlAccountLedgerDeltaReader, DsqlAccountSnapshotRepository,
        DsqlFamilyRepository, DsqlPaymentAccountRepository, DsqlTransactionRepository,
    },
};

struct CrossContextRepos {
    pool: PgPool,
    families: DsqlFamilyRepository,
    accounts: DsqlPaymentAccountRepository,
    transactions: DsqlTransactionRepository,
    deltas: DsqlAccountLedgerDeltaReader,
    balance_reader: DsqlAccountBalanceReader,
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

    let oct_snap =
        compute_and_upsert_snapshot(&repos, &usd_acct, oct, utc(2026, 11, 1, 0, 10, 0)?).await?;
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

    // T1/T2: November amendment of October expense dated back in October, plus November expense.
    let _pair = amend_expense_at(
        &repos.transactions,
        &fam,
        oct_expense.id(),
        usd_acct.id(),
        groceries_id,
        PositiveMoney::new(Decimal::new(25000, 2), CurrencyCode::try_new("USD")?)?,
        utc(2026, 10, 15, 10, 0, 0)?,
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

    let inputs = repos
        .balance_reader
        .read_balance_inputs(fam.family_id, usd_acct.id())
        .await?;
    let closed_oct = inputs
        .latest_snapshot
        .as_ref()
        .context("closed October snapshot must still exist")?;
    assert_eq!(closed_oct.year_month(), oct);
    assert_eq!(
        closed_oct.closing_balance().amount(),
        Decimal::new(130000, 2)
    );

    let live_nov_balance = derive_current_balance(
        &usd_acct,
        inputs.latest_snapshot.as_ref(),
        &inputs.movements,
    )?;
    assert_eq!(live_nov_balance.amount(), Decimal::new(115000, 2));

    let nov_snap =
        compute_and_upsert_snapshot(&repos, &usd_acct, nov, utc(2026, 12, 1, 0, 10, 0)?).await?;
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
        compute_and_upsert_snapshot(&repos, &acct_a, ym, utc(2026, computed_month, 1, 0, 10, 0)?)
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
        pool: pool.clone(),
        families: DsqlFamilyRepository::new(pool.clone()),
        accounts: DsqlPaymentAccountRepository::new(pool.clone()),
        transactions: DsqlTransactionRepository::new(pool.clone()),
        deltas: DsqlAccountLedgerDeltaReader::new(pool.clone()),
        balance_reader: DsqlAccountBalanceReader::new(pool.clone()),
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
    ensure_month_closed(target_month, now)?;
    let persisted = repos
        .snapshots
        .rebuild_forward(
            account.family_id(),
            account.id(),
            target_month,
            RebuildScope::CloseMonth,
            now,
            compute_snapshots_forward,
        )
        .await?;
    let snap = persisted
        .into_iter()
        .find(|s| s.year_month() == target_month)
        .context("rebuild_forward must return target_month snapshot")?;
    assert!(matches!(
        snap.snapshotted_event(),
        DomainEvent::AccountBalanceSnapshotted { .. }
    ));
    Ok(snap)
}

async fn record_income(
    repo: &DsqlTransactionRepository,
    fam: &FamilyFixture,
    dest_id: AccountId,
    cat_id: CategoryId,
    amount: PositiveMoney,
    occurred_at: DateTime<Utc>,
) -> Result<Transaction> {
    record_income_at(repo, fam, dest_id, cat_id, amount, occurred_at, occurred_at).await
}

async fn record_income_at(
    repo: &DsqlTransactionRepository,
    fam: &FamilyFixture,
    dest_id: AccountId,
    cat_id: CategoryId,
    amount: PositiveMoney,
    occurred_at: DateTime<Utc>,
    created_at: DateTime<Utc>,
) -> Result<Transaction> {
    let key = Uuid::new_v4();
    let expected = TransactionIdempotencyPayload {
        recorded_by: fam.owner_member_id,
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
        .record(
            family_id,
            key,
            &expected,
            None,
            Some(dest_id),
            Some(cat_id),
            move |ctx| {
                let dst = ctx
                    .destination_account
                    .as_ref()
                    .ok_or(DomainError::AccountNotFound {
                        account_id: dest_id,
                    })?;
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
                    created_at,
                )
            },
        )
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
    record_expense_at(
        repo,
        fam,
        source_id,
        cat_id,
        amount,
        occurred_at,
        occurred_at,
    )
    .await
}

async fn record_expense_at(
    repo: &DsqlTransactionRepository,
    fam: &FamilyFixture,
    source_id: AccountId,
    cat_id: CategoryId,
    amount: PositiveMoney,
    occurred_at: DateTime<Utc>,
    created_at: DateTime<Utc>,
) -> Result<Transaction> {
    let key = Uuid::new_v4();
    let expected = TransactionIdempotencyPayload {
        recorded_by: fam.owner_member_id,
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
        .record(
            family_id,
            key,
            &expected,
            Some(source_id),
            None,
            Some(cat_id),
            move |ctx| {
                let src = ctx
                    .source_account
                    .as_ref()
                    .ok_or(DomainError::AccountNotFound {
                        account_id: source_id,
                    })?;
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
                    created_at,
                )
            },
        )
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
        recorded_by: fam.owner_member_id,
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
        .record(
            family_id,
            key,
            &expected,
            Some(source_id),
            Some(dest_id),
            None,
            move |ctx| {
                let src = ctx
                    .source_account
                    .as_ref()
                    .ok_or(DomainError::AccountNotFound {
                        account_id: source_id,
                    })?;
                let dst = ctx
                    .destination_account
                    .as_ref()
                    .ok_or(DomainError::AccountNotFound {
                        account_id: dest_id,
                    })?;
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
            },
        )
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
    amend_expense_at(
        repo,
        fam,
        target_id,
        source_id,
        cat_id,
        amount,
        occurred_at,
        occurred_at,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn amend_expense_at(
    repo: &DsqlTransactionRepository,
    fam: &FamilyFixture,
    target_id: TransactionId,
    source_id: AccountId,
    cat_id: CategoryId,
    amount: PositiveMoney,
    occurred_at: DateTime<Utc>,
    created_at: DateTime<Utc>,
) -> Result<AmendedPair> {
    let key = Uuid::new_v4();
    let expected = TransactionIdempotencyPayload {
        recorded_by: fam.owner_member_id,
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
            move |original, is_already_amended, original_accounts, ctx| {
                Transaction::amend_at(
                    AmendTransactionParams {
                        original,
                        original_accounts,
                        is_already_amended,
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
                    created_at,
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
    repo.soft_delete(
        fam.family_id,
        target_id,
        move |tx, is_already_amended, original_accounts| {
            tx.soft_delete_at(
                owner,
                Role::Owner,
                &[],
                is_already_amended,
                original_accounts,
                now,
            )
        },
    )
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

async fn derive_live_balance(
    repos: &CrossContextRepos,
    account: &PaymentAccount,
) -> Result<SignedMoney> {
    let inputs = repos
        .balance_reader
        .read_balance_inputs(account.family_id(), account.id())
        .await?;
    Ok(derive_current_balance(
        account,
        inputs.latest_snapshot.as_ref(),
        &inputs.movements,
    )?)
}

fn usd(cents: i64) -> Result<PositiveMoney> {
    Ok(PositiveMoney::new(
        Decimal::new(cents, 2),
        CurrencyCode::try_new("USD")?,
    )?)
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn t1_t2_t11_backdated_amend_uses_watermark_b_then_rebuild_preserves_id_and_is_idempotent()
-> Result<()> {
    let (_container, repos) = start_repos().await?;
    let fam = seed_family(&repos.families, "T1 T2 T11 Home").await?;
    let acct = register_account(
        &repos.accounts,
        &fam,
        "Checking",
        AccountKind::BankAccount,
        "USD",
        Decimal::new(90000, 2),
        utc(2026, 10, 1, 0, 0, 0)?,
    )
    .await?;
    let groceries = CategoryId::from_uuid(SYSTEM_CATEGORIES[4].id);
    let orig_exp = record_expense(
        &repos.transactions,
        &fam,
        acct.id(),
        groceries,
        usd(10000)?,
        utc(2026, 10, 15, 10, 0, 0)?,
    )
    .await?;

    let oct = YearMonth::from_ym(2026, 10)?;
    let s_oct =
        compute_and_upsert_snapshot(&repos, &acct, oct, utc(2026, 11, 1, 0, 10, 0)?).await?;
    assert_eq!(s_oct.closing_balance().amount(), Decimal::new(80000, 2));

    // T1: Amend October -100 expense to -60 dated in October on Nov 5 (worker not run).
    let nov5 = utc(2026, 11, 5, 10, 0, 0)?;
    let pair = amend_expense_at(
        &repos.transactions,
        &fam,
        orig_exp.id(),
        acct.id(),
        groceries,
        usd(6000)?,
        utc(2026, 10, 15, 10, 0, 0)?,
        nov5,
    )
    .await?;
    assert_eq!(pair.reversal.occurred_at(), orig_exp.occurred_at());
    assert_eq!(
        derive_live_balance(&repos, &acct).await?.amount(),
        Decimal::new(84000, 2)
    );
    let still_oct = repos
        .snapshots
        .find_latest(fam.family_id, acct.id())
        .await?
        .context("Oct snapshot must still exist")?;
    assert_eq!(still_oct.closing_balance().amount(), Decimal::new(80000, 2));

    // T2 & T11: Worker rebuilds October forward, updates balance & as_of, preserves id, idempotent on re-run.
    let worker_now = utc(2026, 11, 5, 10, 5, 0)?;
    let rebuilt1 = repos
        .snapshots
        .rebuild_forward(
            fam.family_id,
            acct.id(),
            oct,
            RebuildScope::ExistingOnly,
            worker_now,
            compute_snapshots_forward,
        )
        .await?;
    assert_eq!(rebuilt1.len(), 1);
    assert_eq!(rebuilt1[0].id(), s_oct.id());
    assert_eq!(
        rebuilt1[0].closing_balance().amount(),
        Decimal::new(84000, 2)
    );
    assert_eq!(rebuilt1[0].as_of(), worker_now - Duration::minutes(6));
    assert_eq!(
        derive_live_balance(&repos, &acct).await?.amount(),
        Decimal::new(84000, 2)
    );

    let rebuilt2 = repos
        .snapshots
        .rebuild_forward(
            fam.family_id,
            acct.id(),
            oct,
            RebuildScope::ExistingOnly,
            worker_now + Duration::minutes(5),
            compute_snapshots_forward,
        )
        .await?;
    assert_eq!(rebuilt2[0].id(), s_oct.id());
    assert_eq!(rebuilt2[0].closing_balance(), rebuilt1[0].closing_balance());
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn t3_t4_t6_open_month_term_c_delete_and_multi_month_carry_forward() -> Result<()> {
    let (_container, repos) = start_repos().await?;
    let fam = seed_family(&repos.families, "T3 T4 T6 Home").await?;
    let acct = register_account(
        &repos.accounts,
        &fam,
        "Checking",
        AccountKind::BankAccount,
        "USD",
        Decimal::new(100000, 2),
        utc(2026, 7, 1, 0, 0, 0)?,
    )
    .await?;
    let salary = CategoryId::from_uuid(SYSTEM_CATEGORIES[0].id);
    let groceries = CategoryId::from_uuid(SYSTEM_CATEGORIES[4].id);

    let oct_inc = record_income(
        &repos.transactions,
        &fam,
        acct.id(),
        salary,
        usd(5000)?,
        utc(2026, 10, 12, 10, 0, 0)?,
    )
    .await?;

    // Close Jul, Aug, Sep, Oct snapshots (Jul=1000, Aug=1000, Sep=1000, Oct=1050).
    let mut month_ids = Vec::new();
    for (m, close_m) in [(7, 8), (8, 9), (9, 10), (10, 11)] {
        let s = compute_and_upsert_snapshot(
            &repos,
            &acct,
            YearMonth::from_ym(2026, m)?,
            utc(2026, close_m, 1, 0, 10, 0)?,
        )
        .await?;
        month_ids.push(s.id());
    }

    // T4: Soft-delete October +50 income on Nov 6 -> balance drops to 1000 immediately (term c), then rebuild Oct drops Oct to 1000.
    soft_delete_tx(
        &repos.transactions,
        &fam,
        oct_inc.id(),
        utc(2026, 11, 6, 8, 0, 0)?,
    )
    .await?;
    assert_eq!(
        derive_live_balance(&repos, &acct).await?.amount(),
        Decimal::new(100000, 2)
    );
    let t4_rebuilt = repos
        .snapshots
        .rebuild_forward(
            fam.family_id,
            acct.id(),
            YearMonth::from_ym(2026, 10)?,
            RebuildScope::ExistingOnly,
            utc(2026, 11, 6, 8, 10, 0)?,
            compute_snapshots_forward,
        )
        .await?;
    assert_eq!(
        t4_rebuilt[0].closing_balance().amount(),
        Decimal::new(100000, 2)
    );
    assert_eq!(
        derive_live_balance(&repos, &acct).await?.amount(),
        Decimal::new(100000, 2)
    );

    // T6: Record -30 backdated to 2026-08-20 on Nov 7 -> balance 970; rebuild Aug -> Aug/Sep/Oct drop by 30, Jul untouched.
    record_expense_at(
        &repos.transactions,
        &fam,
        acct.id(),
        groceries,
        usd(3000)?,
        utc(2026, 8, 20, 10, 0, 0)?,
        utc(2026, 11, 7, 9, 0, 0)?,
    )
    .await?;
    assert_eq!(
        derive_live_balance(&repos, &acct).await?.amount(),
        Decimal::new(97000, 2)
    );
    let t6_rebuilt = repos
        .snapshots
        .rebuild_forward(
            fam.family_id,
            acct.id(),
            YearMonth::from_ym(2026, 8)?,
            RebuildScope::ExistingOnly,
            utc(2026, 11, 7, 9, 10, 0)?,
            compute_snapshots_forward,
        )
        .await?;
    assert_eq!(
        year_months(&t6_rebuilt),
        vec!["2026-08", "2026-09", "2026-10"]
    );
    for snap in &t6_rebuilt {
        assert_eq!(snap.closing_balance().amount(), Decimal::new(97000, 2));
    }
    let jul = repos
        .snapshots
        .find_latest_before(fam.family_id, acct.id(), YearMonth::from_ym(2026, 8)?)
        .await?
        .context("July snapshot must exist")?;
    assert_eq!(jul.id(), month_ids[0]);
    assert_eq!(jul.closing_balance().amount(), Decimal::new(100000, 2));

    // T3: Amend in open month (Dec) with no Dec snapshot -> net balance exact, ExistingOnly rebuild is no-op.
    let dec_exp = record_expense(
        &repos.transactions,
        &fam,
        acct.id(),
        groceries,
        usd(2000)?,
        utc(2026, 12, 1, 10, 0, 0)?,
    )
    .await?;
    let _dec_amend = amend_expense(
        &repos.transactions,
        &fam,
        dec_exp.id(),
        acct.id(),
        groceries,
        usd(1500)?,
        utc(2026, 12, 2, 10, 0, 0)?,
    )
    .await?;
    assert_eq!(
        derive_live_balance(&repos, &acct).await?.amount(),
        Decimal::new(95500, 2)
    );
    let dec_noop = repos
        .snapshots
        .rebuild_forward(
            fam.family_id,
            acct.id(),
            YearMonth::from_ym(2026, 12)?,
            RebuildScope::ExistingOnly,
            utc(2026, 12, 2, 10, 10, 0)?,
            compute_snapshots_forward,
        )
        .await?;
    assert!(dec_noop.is_empty());
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn t7_cross_currency_transfer_amended_across_month_updates_both_accounts() -> Result<()> {
    let (_container, repos) = start_repos().await?;
    let fam = seed_family(&repos.families, "T7 FX Home").await?;
    let usd_card = register_account(
        &repos.accounts,
        &fam,
        "USD Card",
        AccountKind::CreditCard,
        "USD",
        Decimal::ZERO,
        utc(2026, 10, 1, 0, 0, 0)?,
    )
    .await?;
    let eur_acct = register_account(
        &repos.accounts,
        &fam,
        "EUR Checking",
        AccountKind::BankAccount,
        "EUR",
        Decimal::new(50000, 2),
        utc(2026, 10, 1, 0, 0, 0)?,
    )
    .await?;

    let oct_tx = utc(2026, 10, 15, 10, 0, 0)?;
    let orig_xfer = record_fx_transfer(
        &repos.transactions,
        &fam,
        usd_card.id(),
        eur_acct.id(),
        usd(10000)?,
        PositiveMoney::new(Decimal::new(9200, 2), CurrencyCode::try_new("EUR")?)?,
        oct_tx,
    )
    .await?;

    let oct = YearMonth::from_ym(2026, 10)?;
    let close_oct = utc(2026, 11, 1, 0, 10, 0)?;
    compute_and_upsert_snapshot(&repos, &usd_card, oct, close_oct).await?;
    compute_and_upsert_snapshot(&repos, &eur_acct, oct, close_oct).await?;

    // Move transfer from Oct 15 to Nov 05 (amount changed slightly too: 80 USD -> 74 EUR).
    let nov_tx = utc(2026, 11, 5, 10, 0, 0)?;
    let amend_created = utc(2026, 11, 6, 9, 0, 0)?;
    let amend_key = Uuid::new_v4();
    let new_usd = usd(8000)?;
    let new_eur = PositiveMoney::new(Decimal::new(7400, 2), CurrencyCode::try_new("EUR")?)?;
    let expected = TransactionIdempotencyPayload {
        recorded_by: fam.owner_member_id,
        kind: TransactionKind::Transfer,
        amount: new_usd.clone(),
        destination_amount: Some(new_eur.clone()),
        source_account_id: Some(usd_card.id()),
        destination_account_id: Some(eur_acct.id()),
        category_id: None,
        tags: vec![],
        description: None,
        occurred_at: nov_tx,
    };
    let (owner, fam_id, usd_id, eur_id) = (
        fam.owner_member_id,
        fam.family_id,
        usd_card.id(),
        eur_acct.id(),
    );
    repos
        .transactions
        .amend(
            fam_id,
            orig_xfer.id(),
            amend_key,
            &expected,
            Some(usd_id),
            Some(eur_id),
            None,
            move |original, is_already_amended, original_accounts, ctx| {
                Transaction::amend_at(
                    AmendTransactionParams {
                        original,
                        original_accounts,
                        is_already_amended,
                        caller_member_id: owner,
                        caller_role: Role::Owner,
                        caller_permissions: &[],
                        corrected_kind: TransactionKind::Transfer,
                        source_account: ctx.source_account.as_ref(),
                        destination_account: ctx.destination_account.as_ref(),
                        category: None,
                        amount: new_usd.clone(),
                        destination_amount: Some(new_eur.clone()),
                        tags: vec![],
                        description: None,
                        occurred_at: nov_tx,
                        idempotency_key: amend_key,
                    },
                    amend_created,
                )
            },
        )
        .await?;

    assert_eq!(
        derive_live_balance(&repos, &usd_card).await?.amount(),
        Decimal::new(-8000, 2)
    );
    assert_eq!(
        derive_live_balance(&repos, &eur_acct).await?.amount(),
        Decimal::new(57400, 2)
    );

    let rebuild_now = utc(2026, 11, 6, 9, 10, 0)?;
    let usd_rebuilt = repos
        .snapshots
        .rebuild_forward(
            fam_id,
            usd_id,
            oct,
            RebuildScope::ExistingOnly,
            rebuild_now,
            compute_snapshots_forward,
        )
        .await?;
    let eur_rebuilt = repos
        .snapshots
        .rebuild_forward(
            fam_id,
            eur_id,
            oct,
            RebuildScope::ExistingOnly,
            rebuild_now,
            compute_snapshots_forward,
        )
        .await?;
    assert_eq!(usd_rebuilt[0].closing_balance().amount(), Decimal::ZERO);
    assert_eq!(
        eur_rebuilt[0].closing_balance().amount(),
        Decimal::new(50000, 2)
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn t10_t12_t13_watermark_lag_guard_and_commit_ordering_races() -> Result<()> {
    let (_container, repos) = start_repos().await?;
    let fam = seed_family(&repos.families, "T10 T12 T13 Races Home").await?;
    let acct = register_account(
        &repos.accounts,
        &fam,
        "Checking",
        AccountKind::BankAccount,
        "USD",
        Decimal::new(50000, 2),
        utc(2026, 10, 1, 0, 0, 0)?,
    )
    .await?;
    let groceries = CategoryId::from_uuid(SYSTEM_CATEGORIES[4].id);
    let oct = YearMonth::from_ym(2026, 10)?;
    let dec = YearMonth::from_ym(2026, 12)?;

    // T10: Unclosed December on Dec 10 and Jan 01 00:03Z -> MonthNotClosed.
    assert_eq!(
        ensure_month_closed(dec, utc(2026, 12, 10, 12, 0, 0)?),
        Err(DomainError::MonthNotClosed { year_month: dec })
    );
    assert_eq!(
        ensure_month_closed(dec, utc(2027, 1, 1, 0, 3, 0)?),
        Err(DomainError::MonthNotClosed { year_month: dec })
    );

    // T12: Write with created_at = Oct 31 23:59:59Z commits before close at Nov 1 00:10Z (as_of = 00:04Z).
    record_expense_at(
        &repos.transactions,
        &fam,
        acct.id(),
        groceries,
        usd(4000)?,
        utc(2026, 10, 31, 23, 59, 59)?,
        utc(2026, 10, 31, 23, 59, 59)?,
    )
    .await?;
    let s_oct =
        compute_and_upsert_snapshot(&repos, &acct, oct, utc(2026, 11, 1, 0, 10, 0)?).await?;
    assert_eq!(s_oct.closing_balance().amount(), Decimal::new(46000, 2));
    assert_eq!(
        derive_live_balance(&repos, &acct).await?.amount(),
        Decimal::new(46000, 2)
    );

    // T13: Backdated Oct write with created_at = 00:05Z > as_of (00:04Z) stays out of snapshot,
    // is counted by formula (b), and gets folded on subsequent sweep rebuild.
    record_expense_at(
        &repos.transactions,
        &fam,
        acct.id(),
        groceries,
        usd(1500)?,
        utc(2026, 10, 30, 12, 0, 0)?,
        utc(2026, 11, 1, 0, 5, 0)?,
    )
    .await?;
    assert_eq!(
        derive_live_balance(&repos, &acct).await?.amount(),
        Decimal::new(44500, 2)
    );
    let stale = repos.snapshots.find_stale_snapshot_accounts().await?;
    assert_eq!(stale.len(), 1);
    let swept = repos
        .snapshots
        .rebuild_forward(
            fam.family_id,
            acct.id(),
            oct,
            RebuildScope::ExistingOnly,
            utc(2026, 11, 1, 0, 12, 0)?,
            compute_snapshots_forward,
        )
        .await?;
    assert_eq!(swept[0].closing_balance().amount(), Decimal::new(44500, 2));
    assert!(
        repos
            .snapshots
            .find_stale_snapshot_accounts()
            .await?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn t14_two_connection_single_tx_balance_read_resists_concurrent_snapshot_rebuild()
-> Result<()> {
    let (_container, repos) = start_repos().await?;
    let fam = seed_family(&repos.families, "T14 Isolation Home").await?;
    let acct = register_account(
        &repos.accounts,
        &fam,
        "Checking",
        AccountKind::BankAccount,
        "USD",
        Decimal::new(100000, 2),
        utc(2026, 10, 1, 0, 0, 0)?,
    )
    .await?;
    let groceries = CategoryId::from_uuid(SYSTEM_CATEGORIES[4].id);
    let oct = YearMonth::from_ym(2026, 10)?;
    compute_and_upsert_snapshot(&repos, &acct, oct, utc(2026, 11, 1, 0, 10, 0)?).await?;

    // Backdated -100 expense after Oct close (balance must be 900.00).
    record_expense_at(
        &repos.transactions,
        &fam,
        acct.id(),
        groceries,
        usd(10000)?,
        utc(2026, 10, 20, 10, 0, 0)?,
        utc(2026, 11, 5, 9, 0, 0)?,
    )
    .await?;

    // Conn 1 starts a snapshot-isolated read transaction (BEGIN ... REPEATABLE READ READ ONLY,
    // matching Aurora DSQL's BEGIN READ ONLY snapshot isolation) and reads the stale Oct=1000 snapshot.
    let mut tx1 = repos
        .pool
        .begin_with("BEGIN TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
        .await?;
    let (closing_before, as_of_before): (Decimal, DateTime<Utc>) = sqlx::query_as(
        "SELECT closing_balance, as_of FROM account_balance_snapshots \
         WHERE family_id = $1 AND account_id = $2 ORDER BY year_month DESC LIMIT 1",
    )
    .bind(fam.family_id.into_inner())
    .bind(acct.id().into_inner())
    .fetch_one(&mut *tx1)
    .await?;
    assert_eq!(closing_before, Decimal::new(100000, 2));

    // Conn 2 commits a forward rebuild updating Oct snapshot to 900.00 with a newer as_of!
    repos
        .snapshots
        .rebuild_forward(
            fam.family_id,
            acct.id(),
            oct,
            RebuildScope::ExistingOnly,
            utc(2026, 11, 5, 9, 10, 0)?,
            compute_snapshots_forward,
        )
        .await?;

    // Conn 1 queries the movement delta inside the SAME transaction using its snapshotted as_of_before:
    // because everything runs in one snapshot-isolated tx, Conn 1 still sees -100 -> 1000 - 100 = 900!
    let term_b_sum: Option<Decimal> = sqlx::query_scalar(
        "SELECT SUM(-amount_value) FROM ledger_transactions \
         WHERE family_id = $1 AND source_account_id = $2 \
           AND deleted_at IS NULL AND occurred_at <= $3 AND created_at > $4",
    )
    .bind(fam.family_id.into_inner())
    .bind(acct.id().into_inner())
    .bind(oct.end_of_month_utc())
    .bind(as_of_before)
    .fetch_one(&mut *tx1)
    .await?;
    tx1.commit().await?;
    assert_eq!(
        closing_before + term_b_sum.unwrap_or(Decimal::ZERO),
        Decimal::new(90000, 2)
    );

    // Fresh DsqlAccountBalanceReader call after commit also yields exact 900.00.
    assert_eq!(
        derive_live_balance(&repos, &acct).await?.amount(),
        Decimal::new(90000, 2)
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn t15_random_operation_property_test_preserves_balance_and_snap_w() -> Result<()> {
    struct OracleTx {
        id: TransactionId,
        occurred_at: DateTime<Utc>,
        created_at: DateTime<Utc>,
        deleted_at: Option<DateTime<Utc>>,
        signed_cents: i64,
        amended: bool,
    }

    let (_container, repos) = start_repos().await?;
    let fam = seed_family(&repos.families, "T15 Property Home").await?;
    let opening_cents = 50_000_i64;
    let acct = register_account(
        &repos.accounts,
        &fam,
        "Property Checking",
        AccountKind::BankAccount,
        "USD",
        Decimal::new(opening_cents, 2),
        utc(2026, 6, 1, 0, 0, 0)?,
    )
    .await?;
    let salary = CategoryId::from_uuid(SYSTEM_CATEGORIES[0].id);
    let groceries = CategoryId::from_uuid(SYSTEM_CATEGORIES[4].id);

    let mut rng: u64 = 0x5EED_CAFE_BABE_0015;
    let next_u64 = |state: &mut u64| -> u64 {
        let mut x = *state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *state = x;
        x
    };

    let mut oracle: Vec<OracleTx> = Vec::new();
    let mut clock = utc(2026, 7, 15, 12, 0, 0)?;
    let mut next_close_month = YearMonth::from_ym(2026, 6)?;

    for step in 0..24_u32 {
        clock += Duration::days(3);
        let choice = next_u64(&mut rng) % 6;
        match choice {
            0 | 1 => {
                // Record income or expense in a random month (Jun..=Oct), possibly backdated.
                let month = 6 + (next_u64(&mut rng) % 5) as u32;
                let day = 1 + (next_u64(&mut rng) % 27) as u32;
                let occurred_at = utc(2026, month, day, 10, 0, 0)?;
                let cents = 500 + (next_u64(&mut rng) % 4_500) as i64;
                if next_u64(&mut rng).is_multiple_of(2) {
                    let tx = record_income_at(
                        &repos.transactions,
                        &fam,
                        acct.id(),
                        salary,
                        usd(cents)?,
                        occurred_at,
                        clock,
                    )
                    .await?;
                    oracle.push(OracleTx {
                        id: tx.id(),
                        occurred_at,
                        created_at: clock,
                        deleted_at: None,
                        signed_cents: cents,
                        amended: false,
                    });
                } else {
                    let tx = record_expense_at(
                        &repos.transactions,
                        &fam,
                        acct.id(),
                        groceries,
                        usd(cents)?,
                        occurred_at,
                        clock,
                    )
                    .await?;
                    oracle.push(OracleTx {
                        id: tx.id(),
                        occurred_at,
                        created_at: clock,
                        deleted_at: None,
                        signed_cents: -cents,
                        amended: false,
                    });
                }
            }
            2 => {
                // Amend an unamended active expense.
                if let Some(pos) = oracle
                    .iter()
                    .position(|t| !t.amended && t.deleted_at.is_none() && t.signed_cents < 0)
                {
                    let target_id = oracle[pos].id;
                    let orig_occurred = oracle[pos].occurred_at;
                    let orig_signed = oracle[pos].signed_cents;
                    let new_cents = 500 + (next_u64(&mut rng) % 4_500) as i64;
                    let new_month = 6 + (next_u64(&mut rng) % 5) as u32;
                    let corr_occurred = utc(2026, new_month, 12, 10, 0, 0)?;
                    let pair = amend_expense_at(
                        &repos.transactions,
                        &fam,
                        target_id,
                        acct.id(),
                        groceries,
                        usd(new_cents)?,
                        corr_occurred,
                        clock,
                    )
                    .await?;
                    oracle[pos].amended = true;
                    oracle.push(OracleTx {
                        id: pair.reversal.id(),
                        occurred_at: orig_occurred,
                        created_at: clock,
                        deleted_at: None,
                        signed_cents: -orig_signed,
                        amended: true,
                    });
                    oracle.push(OracleTx {
                        id: pair.corrected.id(),
                        occurred_at: corr_occurred,
                        created_at: clock,
                        deleted_at: None,
                        signed_cents: -new_cents,
                        amended: false,
                    });
                }
            }
            3 => {
                // Soft-delete an unamended active transaction.
                if let Some(pos) = oracle
                    .iter()
                    .position(|t| !t.amended && t.deleted_at.is_none())
                {
                    let target_id = oracle[pos].id;
                    soft_delete_tx(&repos.transactions, &fam, target_id, clock).await?;
                    oracle[pos].deleted_at = Some(clock);
                }
            }
            4 => {
                // Close next month if clock can advance cleanly after it.
                if next_close_month <= YearMonth::from_ym(2026, 10)? {
                    let close_clock =
                        clock.max(next_close_month.end_of_month_utc() + Duration::minutes(10));
                    clock = close_clock;
                    compute_and_upsert_snapshot(&repos, &acct, next_close_month, close_clock)
                        .await?;
                    next_close_month = next_close_month.next_month()?;
                }
            }
            _ => {
                // Sweep stale snapshots.
                clock += Duration::minutes(10);
                for stale in repos.snapshots.find_stale_snapshot_accounts().await? {
                    let fm = YearMonth::from_utc(stale.earliest_affected_occurred_at)?;
                    repos
                        .snapshots
                        .rebuild_forward(
                            stale.family_id,
                            stale.account_id,
                            fm,
                            RebuildScope::ExistingOnly,
                            clock,
                            compute_snapshots_forward,
                        )
                        .await?;
                }
            }
        }

        let expected_cents: i64 = opening_cents
            + oracle
                .iter()
                .filter(|t| t.deleted_at.is_none())
                .map(|t| t.signed_cents)
                .sum::<i64>();
        let live = derive_live_balance(&repos, &acct).await?;
        assert_eq!(
            live.amount(),
            Decimal::new(expected_cents, 2),
            "mismatch at step {step}"
        );
    }

    // Final sweep ensures every snapshot satisfies SNAP-W and zero stale accounts remain.
    clock += Duration::minutes(10);
    for stale in repos.snapshots.find_stale_snapshot_accounts().await? {
        let fm = YearMonth::from_utc(stale.earliest_affected_occurred_at)?;
        repos
            .snapshots
            .rebuild_forward(
                stale.family_id,
                stale.account_id,
                fm,
                RebuildScope::ExistingOnly,
                clock,
                compute_snapshots_forward,
            )
            .await?;
    }
    assert!(
        repos
            .snapshots
            .find_stale_snapshot_accounts()
            .await?
            .is_empty()
    );

    let snaps = repos
        .snapshots
        .list_for_account(fam.family_id, acct.id(), None, 20)
        .await?;
    for snap in snaps {
        let eom = snap.year_month().end_of_month_utc();
        let snap_expected_cents: i64 = opening_cents
            + oracle
                .iter()
                .filter(|t| {
                    t.occurred_at <= eom
                        && t.created_at <= snap.as_of()
                        && t.deleted_at.is_none_or(|d| d > snap.as_of())
                })
                .map(|t| t.signed_cents)
                .sum::<i64>();
        assert_eq!(
            snap.closing_balance().amount(),
            Decimal::new(snap_expected_cents, 2)
        );
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn t16_dropped_event_drift_detected_and_repaired_by_maintenance_sweep() -> Result<()> {
    let (_container, repos) = start_repos().await?;
    let fam = seed_family(&repos.families, "T16 Sweep Home").await?;
    let acct = register_account(
        &repos.accounts,
        &fam,
        "Checking",
        AccountKind::BankAccount,
        "USD",
        Decimal::new(100000, 2),
        utc(2026, 10, 1, 0, 0, 0)?,
    )
    .await?;
    let groceries = CategoryId::from_uuid(SYSTEM_CATEGORIES[4].id);
    let oct = YearMonth::from_ym(2026, 10)?;
    let s_oct =
        compute_and_upsert_snapshot(&repos, &acct, oct, utc(2026, 11, 1, 0, 10, 0)?).await?;

    // Dropped event: backdated -120 Oct expense written on Nov 5 without triggering worker.
    record_expense_at(
        &repos.transactions,
        &fam,
        acct.id(),
        groceries,
        usd(12000)?,
        utc(2026, 10, 20, 10, 0, 0)?,
        utc(2026, 11, 5, 9, 0, 0)?,
    )
    .await?;

    assert_eq!(
        derive_live_balance(&repos, &acct).await?.amount(),
        Decimal::new(88000, 2)
    );
    let stale = repos.snapshots.find_stale_snapshot_accounts().await?;
    assert_eq!(stale.len(), 1);
    assert_eq!(stale[0].account_id, acct.id());

    let sweep_now = utc(2026, 11, 6, 2, 0, 0)?;
    let repaired = repos
        .snapshots
        .rebuild_forward(
            stale[0].family_id,
            stale[0].account_id,
            YearMonth::from_utc(stale[0].earliest_affected_occurred_at)?,
            RebuildScope::ExistingOnly,
            sweep_now,
            compute_snapshots_forward,
        )
        .await?;
    assert_eq!(repaired.len(), 1);
    assert_eq!(repaired[0].id(), s_oct.id());
    assert_eq!(
        repaired[0].closing_balance().amount(),
        Decimal::new(88000, 2)
    );
    assert!(
        repos
            .snapshots
            .find_stale_snapshot_accounts()
            .await?
            .is_empty()
    );
    assert_eq!(
        derive_live_balance(&repos, &acct).await?.amount(),
        Decimal::new(88000, 2)
    );
    Ok(())
}
