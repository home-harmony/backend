//! Layer 2a cross-context PostgreSQL 16 integration tests for the watermarked
//! [`DsqlAccountSnapshotRepository`] (ADR-0006) combined with [`DsqlPaymentAccountRepository`],
//! [`DsqlTransactionRepository`], [`derive_current_balance`], and [`compute_snapshots_forward`].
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
    accounts::{
        AccountBalanceSnapshot, AccountKind, AccountName, AccountSnapshotRepository,
        PaymentAccount, PaymentAccountRepository, RebuildScope, RegisterAccountParams,
        compute_snapshots_forward, derive_current_balance,
    },
    errors::DomainError,
    family::{Family, FamilyName, FamilyRepository, MemberDisplayName},
    ledger::{
        AmendOutcome, AmendTransactionParams, AmendedPair, RecordExpenseParams, RecordIncomeParams,
        RecordOutcome, RecordTransferParams, Transaction, TransactionIdempotencyPayload,
        TransactionKind, TransactionRepository,
    },
    shared_kernel::{
        AccountId, CategoryId, CurrencyCode, FamilyId, MemberId, PositiveMoney, Role, SignedMoney,
        TransactionId, UserId, YearMonth,
    },
};
use infrastructure::{
    db::{
        migrations::run_postgres_migrations,
        seed::{SYSTEM_CATEGORIES, seed_system_categories},
    },
    repositories::{
        DsqlAccountSnapshotRepository, DsqlFamilyRepository, DsqlPaymentAccountRepository,
        DsqlTransactionRepository,
    },
};

struct CrossContextRepos {
    families: DsqlFamilyRepository,
    accounts: DsqlPaymentAccountRepository,
    transactions: DsqlTransactionRepository,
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

    let salary_id = CategoryId::from_uuid_unchecked(SYSTEM_CATEGORIES[0].id);
    let groceries_id = CategoryId::from_uuid_unchecked(SYSTEM_CATEGORIES[4].id);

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

    let mdl_balance = current_balance(&repos, &mdl_acct).await?;
    let eur_balance = current_balance(&repos, &eur_acct).await?;

    assert_eq!(mdl_balance.amount(), Decimal::new(585000, 2));
    assert_eq!(mdl_balance.currency().as_str(), "MDL");
    assert_eq!(eur_balance.amount(), Decimal::new(32500, 2));
    assert_eq!(eur_balance.currency().as_str(), "EUR");
    Ok(())
}

/// T1/T2/T15: month-end close, backdated amendment (formula (b)), folded-then-deleted row
/// (formula (c)), sweep detection, forward rebuild keeping persisted ids, and `D7`.
#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn watermarked_snapshots_stay_exact_across_backdated_writes_and_rebuilds() -> Result<()> {
    let (_container, repos) = start_repos().await?;
    let fam = seed_family(&repos.families, "Snapshot Watermark Home").await?;
    let acct = register_account(
        &repos.accounts,
        &fam,
        "Primary Checking",
        AccountKind::BankAccount,
        "USD",
        Decimal::new(100000, 2),
        utc(2026, 10, 1, 0, 0, 0)?,
    )
    .await?;
    let (income, oct_expense) = seed_october_activity(&repos, &fam, &acct).await?;

    let oct_snap = assert_october_close_is_idempotent(&repos, &acct).await?;

    let groceries_id = CategoryId::from_uuid_unchecked(SYSTEM_CATEGORIES[4].id);
    let oct_15 = utc(2026, 10, 15, 10, 0, 0)?;
    amend_expense(
        &repos.transactions,
        &fam,
        oct_expense.id(),
        acct.id(),
        groceries_id,
        usd(25000)?,
        oct_15,
        utc(2026, 11, 5, 10, 0, 0)?,
    )
    .await?;
    record_expense(
        &repos.transactions,
        &fam,
        acct.id(),
        groceries_id,
        usd(10000)?,
        utc(2026, 11, 10, 10, 0, 0)?,
    )
    .await?;
    assert_eq!(
        current_balance(&repos, &acct).await?.amount(),
        Decimal::new(115000, 2)
    );

    soft_delete_tx(
        &repos.transactions,
        &fam,
        income.id(),
        utc(2026, 11, 12, 9, 0, 0)?,
    )
    .await?;
    assert_eq!(
        current_balance(&repos, &acct).await?.amount(),
        Decimal::new(65000, 2)
    );

    let stale = repos
        .snapshots
        .find_stale_accounts(utc(2026, 11, 20, 0, 0, 0)?)
        .await?;
    assert_eq!(stale.len(), 1);
    assert_eq!(stale[0].account_id, acct.id());
    assert_eq!(stale[0].from_month, YearMonth::from_ym(2026, 10)?);

    let oct = YearMonth::from_ym(2026, 10)?;
    let rebuilt = rebuild(
        &repos,
        &acct,
        RebuildScope::FromMonth(oct),
        utc(2026, 11, 20, 0, 0, 0)?,
    )
    .await?;
    assert_eq!(rebuilt.len(), 1);
    assert_eq!(rebuilt[0].id(), oct_snap.id(), "R6: persisted id kept");
    assert_eq!(
        rebuilt[0].closing_balance().amount(),
        Decimal::new(75000, 2)
    );
    assert_eq!(
        current_balance(&repos, &acct).await?.amount(),
        Decimal::new(65000, 2)
    );
    assert!(
        repos
            .snapshots
            .find_stale_accounts(utc(2026, 11, 20, 0, 0, 0)?)
            .await?
            .is_empty()
    );

    assert_november_close_and_month_not_closed(&repos, &fam, &acct).await
}

async fn seed_october_activity(
    repos: &CrossContextRepos,
    fam: &FamilyFixture,
    acct: &PaymentAccount,
) -> Result<(Transaction, Transaction)> {
    let salary_id = CategoryId::from_uuid_unchecked(SYSTEM_CATEGORIES[0].id);
    let groceries_id = CategoryId::from_uuid_unchecked(SYSTEM_CATEGORIES[4].id);
    let income = record_income(
        &repos.transactions,
        fam,
        acct.id(),
        salary_id,
        usd(50000)?,
        utc(2026, 10, 5, 10, 0, 0)?,
    )
    .await?;
    let expense = record_expense(
        &repos.transactions,
        fam,
        acct.id(),
        groceries_id,
        usd(20000)?,
        utc(2026, 10, 15, 10, 0, 0)?,
    )
    .await?;
    Ok((income, expense))
}

async fn assert_october_close_is_idempotent(
    repos: &CrossContextRepos,
    acct: &PaymentAccount,
) -> Result<AccountBalanceSnapshot> {
    let oct = YearMonth::from_ym(2026, 10)?;
    let first = rebuild(
        repos,
        acct,
        RebuildScope::CloseMonth(oct),
        utc(2026, 11, 1, 0, 10, 0)?,
    )
    .await?;
    assert_eq!(first.len(), 1);
    let snap = first[0].clone();
    assert_eq!(snap.id().as_uuid().get_version_num(), 7);
    assert_eq!(snap.closing_balance().amount(), Decimal::new(130000, 2));
    assert_eq!(snap.as_of(), utc(2026, 11, 1, 0, 4, 0)?);

    let rerun_at = utc(2026, 11, 1, 1, 0, 0)?;
    let second = rebuild(repos, acct, RebuildScope::CloseMonth(oct), rerun_at).await?;
    assert_eq!(second.len(), 1);
    assert_eq!(
        second[0].id(),
        snap.id(),
        "R6: upsert keeps the persisted id"
    );
    assert_eq!(second[0].computed_at(), rerun_at);
    assert_eq!(second[0].closing_balance(), snap.closing_balance());
    Ok(snap)
}

async fn assert_november_close_and_month_not_closed(
    repos: &CrossContextRepos,
    fam: &FamilyFixture,
    acct: &PaymentAccount,
) -> Result<()> {
    let nov = YearMonth::from_ym(2026, 11)?;
    let dec = YearMonth::from_ym(2026, 12)?;
    let close_at = utc(2026, 12, 1, 0, 10, 0)?;
    let nov_snaps = rebuild(repos, acct, RebuildScope::CloseMonth(nov), close_at).await?;
    assert_eq!(year_months(&nov_snaps), vec!["2026-11"]);
    assert_eq!(
        nov_snaps[0].closing_balance().amount(),
        Decimal::new(65000, 2)
    );

    let not_closed = rebuild(repos, acct, RebuildScope::CloseMonth(dec), close_at).await;
    let err = not_closed
        .err()
        .context("December must not close on 2026-12-01")?;
    assert_eq!(
        err.downcast_ref::<DomainError>(),
        Some(&DomainError::MonthNotClosed { year_month: dec })
    );

    let all = repos
        .snapshots
        .list_for_account(fam.family_id, acct.id(), None, 10)
        .await?;
    assert_eq!(year_months(&all), vec!["2026-11", "2026-10"]);
    let keys = repos.snapshots.list_active_account_keys().await?;
    assert!(keys.contains(&(fam.family_id, acct.id())));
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

    let groceries_id = CategoryId::from_uuid_unchecked(SYSTEM_CATEGORIES[4].id);
    record_expense(
        &repos.transactions,
        &fam_a,
        acct_a.id(),
        groceries_id,
        PositiveMoney::new(Decimal::new(5000, 2), CurrencyCode::try_new("USD")?)?,
        utc(2026, 7, 15, 12, 0, 0)?,
    )
    .await?;

    for (month, close_month) in [(7, 8), (8, 9), (9, 10), (10, 11)] {
        let ym = YearMonth::from_ym(2026, month)?;
        let close_at = utc(2026, close_month, 1, 0, 10, 0)?;
        rebuild(&repos, &acct_a, RebuildScope::CloseMonth(ym), close_at).await?;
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

    let foreign = repos
        .snapshots
        .read_balance_inputs(fam_b.family_id, acct_a.id())
        .await?;
    assert!(foreign.latest_snapshot.is_none());
    assert!(foreign.movements.is_empty());
    assert!(
        repos
            .snapshots
            .list_for_account(fam_b.family_id, acct_a.id(), None, 10)
            .await?
            .is_empty()
    );
    let foreign_rebuild = repos
        .snapshots
        .rebuild_forward(
            fam_b.family_id,
            acct_a.id(),
            RebuildScope::FromMonth(YearMonth::from_ym(2026, 7)?),
            utc(2026, 12, 1, 0, 10, 0)?,
            |_| {
                Err(DomainError::Internal {
                    message: "must not be called".to_owned(),
                })
            },
        )
        .await?;
    assert!(foreign_rebuild.is_empty());
    Ok(())
}

async fn start_repos() -> Result<(ContainerAsync<Postgres>, CrossContextRepos)> {
    let (container, pool) = start_migrated_postgres().await?;
    seed_system_categories(&pool).await?;
    let repos = CrossContextRepos {
        families: DsqlFamilyRepository::new(pool.clone()),
        accounts: DsqlPaymentAccountRepository::new(pool.clone()),
        transactions: DsqlTransactionRepository::new(pool.clone()),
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

/// Runs `rebuild_forward` with the pure `compute_snapshots_forward` builder.
async fn rebuild(
    repos: &CrossContextRepos,
    account: &PaymentAccount,
    scope: RebuildScope,
    now: DateTime<Utc>,
) -> Result<Vec<AccountBalanceSnapshot>> {
    let snapshots = repos
        .snapshots
        .rebuild_forward(account.family_id(), account.id(), scope, now, |inputs| {
            compute_snapshots_forward(
                account,
                inputs.from_month,
                inputs.through_month,
                &inputs.movements,
                inputs.as_of,
                now,
            )
            .map(|(snapshots, _)| snapshots)
        })
        .await?;
    Ok(snapshots)
}

/// The balance read path used by `GET /accounts/{id}`: one read transaction, then the pure formula.
async fn current_balance(
    repos: &CrossContextRepos,
    account: &PaymentAccount,
) -> Result<SignedMoney> {
    let inputs = repos
        .snapshots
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
                    occurred_at,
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
                    occurred_at,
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

#[allow(clippy::too_many_arguments)]
async fn amend_expense(
    repo: &DsqlTransactionRepository,
    fam: &FamilyFixture,
    target_id: TransactionId,
    source_id: AccountId,
    cat_id: CategoryId,
    amount: PositiveMoney,
    occurred_at: DateTime<Utc>,
    now: DateTime<Utc>,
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
                    now,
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
