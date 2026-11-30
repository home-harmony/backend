//! Layer 2a PostgreSQL 16 integration tests for [`DsqlCategoryRepository`],
//! [`DsqlTransactionRepository`], and [`DsqlAccountAccessReader`].
//!
//! Run with Docker active:
//! `cargo test -p infrastructure -- --ignored`

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, SubsecRound, Utc};
use sqlx::{PgPool, postgres::PgPoolOptions, types::Decimal};
use testcontainers_modules::{
    postgres::Postgres,
    testcontainers::{ContainerAsync, ImageExt, runners::AsyncRunner},
};
use uuid::Uuid;

use domain::{
    entities::{
        Category, CategoryParams, CreateCategoryParams, Family, PaymentAccount,
        RecordCashWithdrawalParams, RecordExpenseParams, RecordIncomeParams, RecordTransferParams,
        RegisterAccountParams, Transaction, TransactionIdempotencyPayload, UpdateCategoryParams,
    },
    errors::DomainError,
    ports::{
        AccountAccessReader, CategoryRepository, FamilyRepository, PaymentAccountRepository,
        RecordOutcome, TransactionRepository,
    },
    value_objects::{
        AccountId, AccountKind, AccountName, CategoryIcon, CategoryId, CategoryKind, CategoryName,
        CurrencyCode, FamilyId, FamilyName, HexColor, MemberDisplayName, MemberId, PositiveMoney,
        Role, SignedMoney, Tag, TransactionDescription, UserId,
    },
};
use infrastructure::{
    db::{migrations::run_postgres_migrations, seed::{SYSTEM_CATEGORIES, seed_system_categories}},
    repositories::{
        DsqlAccountAccessReader, DsqlCategoryRepository, DsqlFamilyRepository,
        DsqlPaymentAccountRepository, DsqlTransactionRepository,
    },
};

struct LedgerRepos {
    families: DsqlFamilyRepository,
    accounts: DsqlPaymentAccountRepository,
    categories: DsqlCategoryRepository,
    transactions: DsqlTransactionRepository,
    account_access: DsqlAccountAccessReader,
}

struct FamilyFixture {
    family_id: FamilyId,
    owner_member_id: MemberId,
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn system_categories_are_visible_filtered_and_protected_from_mutation() -> Result<()> {
    let (_container, repos) = start_repos().await?;
    let fam = seed_family(&repos.families, "System Cat Home").await?;

    let all = repos
        .categories
        .list_for_family(fam.family_id, None, false)
        .await?;
    assert_eq!(all.len(), SYSTEM_CATEGORIES.len());
    assert!(all.iter().all(Category::is_system));

    let income = repos
        .categories
        .list_for_family(fam.family_id, Some(CategoryKind::Income), false)
        .await?;
    assert!(!income.is_empty());
    assert!(income.iter().all(|c| c.kind() == CategoryKind::Income));

    let salary_id = CategoryId::from_uuid(SYSTEM_CATEGORIES[0].id);
    let salary = repos
        .categories
        .find_visible_by_id(fam.family_id, salary_id)
        .await?
        .context("seeded Salary system category should be visible")?;
    assert!(salary.is_system());

    assert_system_category_rejected(&repos.categories, fam.family_id, &salary).await
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn custom_category_crud_soft_delete_and_cross_tenant_isolation() -> Result<()> {
    let (_container, repos) = start_repos().await?;
    let fam_a = seed_family(&repos.families, "Cat Tenant A").await?;
    let fam_b = seed_family(&repos.families, "Cat Tenant B").await?;
    let custom = build_custom_category(fam_a.family_id, "Coffee", CategoryKind::Expense)?;

    repos.categories.insert_new(&custom).await?;
    let loaded = repos
        .categories
        .find_visible_by_id(fam_a.family_id, custom.id())
        .await?
        .context("custom category should round-trip")?;
    assert_eq!(loaded, custom);

    rename_custom_category(&repos.categories, fam_a.family_id, custom.id(), "Specialty Coffee")
        .await?;
    let renamed = repos
        .categories
        .find_visible_by_id(fam_a.family_id, custom.id())
        .await?
        .context("renamed category should load")?;
    assert_eq!(renamed.name().as_str(), "Specialty Coffee");
    assert_eq!(renamed.kind(), CategoryKind::Expense);

    assert_cross_tenant_category_isolation(&repos.categories, fam_b.family_id, custom.id()).await?;
    assert_custom_category_soft_delete(&repos.categories, fam_a.family_id, custom.id()).await
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn account_access_reader_returns_trimmed_metadata_deleted_flag_and_tenant_scope() -> Result<()>
{
    let (_container, repos) = start_repos().await?;
    let fam_a = seed_family(&repos.families, "Access Tenant A").await?;
    let fam_b = seed_family(&repos.families, "Access Tenant B").await?;
    let t0 = Utc::now().trunc_subsecs(6);
    let debit = register_account(&repos.accounts, &fam_a, "Main Checking", AccountKind::DebitCard, "USD", t0).await?;

    let active = repos
        .account_access
        .find_account_access(fam_a.family_id, debit.id())
        .await?
        .context("active account access should load")?;
    assert_eq!(active.currency.as_str(), "USD");
    assert_eq!(active.kind, AccountKind::DebitCard);
    assert!(!active.is_deleted);

    assert!(
        repos
            .account_access
            .find_account_access(fam_b.family_id, debit.id())
            .await?
            .is_none()
    );

    soft_delete_account(&repos.accounts, &fam_a, debit.id(), t0 + Duration::seconds(5)).await?;
    let deleted = repos
        .account_access
        .find_account_access(fam_a.family_id, debit.id())
        .await?
        .context("soft-deleted account access should still load")?;
    assert!(deleted.is_deleted);
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn record_persists_income_expense_transfer_and_cash_withdrawal_with_uuid_v7_and_tags()
-> Result<()> {
    let (_container, repos) = start_repos().await?;
    let fam = seed_family(&repos.families, "Ledger All Kinds").await?;
    let other_fam = seed_family(&repos.families, "Other Tenant").await?;
    let t0 = Utc::now().trunc_subsecs(6);

    let checking = register_account(&repos.accounts, &fam, "Checking", AccountKind::DebitCard, "USD", t0).await?;
    let savings = register_account(&repos.accounts, &fam, "Savings", AccountKind::BankAccount, "USD", t0).await?;
    let cash = register_account(&repos.accounts, &fam, "Wallet", AccountKind::Cash, "USD", t0).await?;
    let salary_id = CategoryId::from_uuid(SYSTEM_CATEGORIES[0].id);
    let groceries_id = CategoryId::from_uuid(SYSTEM_CATEGORIES[4].id);
    let atm_id = CategoryId::from_uuid(SYSTEM_CATEGORIES[15].id);

    let inc = record_income(&repos.transactions, &fam, checking.id(), salary_id, Decimal::new(500000, 2), t0, Uuid::new_v4()).await?;
    let exp = record_expense(&repos.transactions, &fam, checking.id(), groceries_id, Decimal::new(4250, 2), t0, Uuid::new_v4()).await?;
    let xfer = record_transfer(&repos.transactions, &fam, checking.id(), savings.id(), None, Decimal::new(30000, 2), t0, Uuid::new_v4()).await?;
    let wd = record_cash_withdrawal(&repos.transactions, &fam, checking.id(), cash.id(), Some(atm_id), Decimal::new(10000, 2), t0, Uuid::new_v4()).await?;

    for tx in [&inc, &exp, &xfer, &wd] {
        assert_eq!(tx.id().as_uuid().get_version_num(), 7);
        let loaded = repos
            .transactions
            .find_by_id(fam.family_id, tx.id())
            .await?
            .context("recorded transaction must round-trip via find_by_id")?;
        assert_eq!(&loaded, tx);
        assert!(repos.transactions.find_by_id(other_fam.family_id, tx.id()).await?.is_none());
    }
    let exp_tags: Vec<&str> = exp.tags().iter().map(Tag::as_str).collect();
    assert_eq!(exp_tags, vec!["groceries", "weekly"]);
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn record_rejects_missing_and_soft_deleted_accounts_and_categories() -> Result<()> {
    let (_container, repos) = start_repos().await?;
    let fam = seed_family(&repos.families, "Guard Checks").await?;
    let t0 = Utc::now().trunc_subsecs(6);
    let acct = register_account(&repos.accounts, &fam, "Checking", AccountKind::DebitCard, "USD", t0).await?;
    let custom_cat = build_custom_category(fam.family_id, "Snacks", CategoryKind::Expense)?;
    repos.categories.insert_new(&custom_cat).await?;

    let missing_acct = AccountId::new_v4();
    let err = record_expense_raw(&repos.transactions, &fam, missing_acct, custom_cat.id(), Decimal::new(1000, 2), t0, Uuid::new_v4())
        .await
        .expect_err("unknown account must fail");
    assert_eq!(err, DomainError::AccountNotFound { account_id: missing_acct });

    let missing_cat = CategoryId::new_v4();
    let err = record_expense_raw(&repos.transactions, &fam, acct.id(), missing_cat, Decimal::new(1000, 2), t0, Uuid::new_v4())
        .await
        .expect_err("unknown category must fail");
    assert_eq!(err, DomainError::CategoryNotFound { category_id: missing_cat });

    soft_delete_category(&repos.categories, fam.family_id, custom_cat.id(), t0).await?;
    let err = record_expense_raw(&repos.transactions, &fam, acct.id(), custom_cat.id(), Decimal::new(1000, 2), t0, Uuid::new_v4())
        .await
        .expect_err("soft-deleted category must fail");
    assert_eq!(err, DomainError::CategoryDeleted { category_id: custom_cat.id() });

    let active_cat = CategoryId::from_uuid(SYSTEM_CATEGORIES[4].id);
    soft_delete_account(&repos.accounts, &fam, acct.id(), t0).await?;
    let err = record_expense_raw(&repos.transactions, &fam, acct.id(), active_cat, Decimal::new(1000, 2), t0, Uuid::new_v4())
        .await
        .expect_err("soft-deleted account must fail");
    assert_eq!(err, DomainError::AccountDeleted { account_id: acct.id() });
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn idempotency_replays_exact_payload_with_zero_events_and_rejects_modified_payload()
-> Result<()> {
    let (_container, repos) = start_repos().await?;
    let fam = seed_family(&repos.families, "Idempotency Home").await?;
    let t0 = Utc::now().trunc_subsecs(6);
    let acct = register_account(&repos.accounts, &fam, "Checking", AccountKind::DebitCard, "USD", t0).await?;
    let groceries = CategoryId::from_uuid(SYSTEM_CATEGORIES[4].id);
    let idem_key = Uuid::new_v4();

    let (first_outcome, first_events) = record_expense_raw(
        &repos.transactions,
        &fam,
        acct.id(),
        groceries,
        Decimal::new(2500, 2),
        t0,
        idem_key,
    )
    .await?;
    let RecordOutcome::Created(created_tx) = first_outcome else {
        anyhow::bail!("first record must return Created");
    };
    assert_eq!(first_events.len(), 1);

    let (replay_outcome, replay_events) = record_expense_raw(
        &repos.transactions,
        &fam,
        acct.id(),
        groceries,
        Decimal::new(2500, 2),
        t0 + Duration::nanoseconds(789),
        idem_key,
    )
    .await?;
    assert_eq!(replay_outcome, RecordOutcome::Replayed(created_tx));
    assert!(replay_events.is_empty());

    let conflict = record_expense_raw(
        &repos.transactions,
        &fam,
        acct.id(),
        groceries,
        Decimal::new(9999, 2),
        t0,
        idem_key,
    )
    .await
    .expect_err("modified payload with same idempotency_key must fail");
    assert_eq!(conflict, DomainError::IdempotencyConflict { idempotency_key: idem_key });
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn concurrent_identical_idempotency_key_resolves_to_one_created_and_one_replayed()
-> Result<()> {
    let (_container, repos) = start_repos().await?;
    let fam = seed_family(&repos.families, "Concurrent Idem Home").await?;
    let t0 = Utc::now().trunc_subsecs(6);
    let acct = register_account(&repos.accounts, &fam, "Checking", AccountKind::DebitCard, "USD", t0).await?;
    let groceries = CategoryId::from_uuid(SYSTEM_CATEGORIES[4].id);
    let idem_key = Uuid::new_v4();

    let (r1, r2) = tokio::join!(
        record_expense_raw(&repos.transactions, &fam, acct.id(), groceries, Decimal::new(1995, 2), t0, idem_key),
        record_expense_raw(&repos.transactions, &fam, acct.id(), groceries, Decimal::new(1995, 2), t0, idem_key),
    );
    assert_one_created_and_one_replayed(r1?, r2?)?;

    let conflict_key = Uuid::new_v4();
    let (c1, c2) = tokio::join!(
        record_expense_raw(&repos.transactions, &fam, acct.id(), groceries, Decimal::new(1000, 2), t0, conflict_key),
        record_expense_raw(&repos.transactions, &fam, acct.id(), groceries, Decimal::new(2000, 2), t0, conflict_key),
    );
    assert_one_created_and_one_conflict(c1, c2, conflict_key)
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn concurrent_opposite_direction_transfers_never_deadlock() -> Result<()> {
    let (_container, repos) = start_repos().await?;
    let fam = seed_family(&repos.families, "Lock Order Home").await?;
    let t0 = Utc::now().trunc_subsecs(6);
    let a = register_account(&repos.accounts, &fam, "Account A", AccountKind::BankAccount, "USD", t0).await?;
    let b = register_account(&repos.accounts, &fam, "Account B", AccountKind::BankAccount, "USD", t0).await?;

    let (ab, ba) = tokio::join!(
        record_transfer(&repos.transactions, &fam, a.id(), b.id(), None, Decimal::new(5000, 2), t0, Uuid::new_v4()),
        record_transfer(&repos.transactions, &fam, b.id(), a.id(), None, Decimal::new(7500, 2), t0, Uuid::new_v4()),
    );
    assert_eq!(ab?.source_account_id(), Some(a.id()));
    assert_eq!(ba?.source_account_id(), Some(b.id()));
    Ok(())
}

async fn assert_system_category_rejected(
    repo: &DsqlCategoryRepository,
    family_id: FamilyId,
    salary: &Category,
) -> Result<()> {
    let synthetic_sys = Category::reconstitute(CategoryParams {
        id: CategoryId::new_v4(),
        family_id: None,
        name: CategoryName::try_new("Fake System")?,
        kind: CategoryKind::Income,
        icon: None,
        color: None,
        deleted_at: None,
    });
    assert!(matches!(
        repo.insert_new(&synthetic_sys).await,
        Err(DomainError::CannotModifySystemCategory { .. })
    ));

    let rename_err = rename_custom_category(repo, family_id, salary.id(), "Hacked").await;
    assert_eq!(
        rename_err,
        Err(DomainError::CannotModifySystemCategory { category_id: salary.id() })
    );
    let delete_err = soft_delete_category(repo, family_id, salary.id(), Utc::now().trunc_subsecs(6)).await;
    assert_eq!(
        delete_err,
        Err(DomainError::CannotModifySystemCategory { category_id: salary.id() })
    );
    Ok(())
}

async fn assert_cross_tenant_category_isolation(
    repo: &DsqlCategoryRepository,
    other_family_id: FamilyId,
    category_id: CategoryId,
) -> Result<()> {
    assert!(repo.find_visible_by_id(other_family_id, category_id).await?.is_none());
    let list_b = repo.list_for_family(other_family_id, None, true).await?;
    assert!(list_b.iter().all(|c| c.id() != category_id));
    let err = rename_custom_category(repo, other_family_id, category_id, "Stolen").await;
    assert_eq!(err, Err(DomainError::CategoryNotFound { category_id }));
    Ok(())
}

async fn assert_custom_category_soft_delete(
    repo: &DsqlCategoryRepository,
    family_id: FamilyId,
    category_id: CategoryId,
) -> Result<()> {
    let deleted_at = Utc::now().trunc_subsecs(6);
    soft_delete_category(repo, family_id, category_id, deleted_at).await?;

    let active_only = repo.list_for_family(family_id, None, false).await?;
    assert!(active_only.iter().all(|c| c.id() != category_id));
    let with_deleted = repo.list_for_family(family_id, None, true).await?;
    assert!(with_deleted.iter().any(|c| c.id() == category_id && c.is_deleted()));

    let err = rename_custom_category(repo, family_id, category_id, "After Delete").await;
    assert_eq!(err, Err(DomainError::CategoryDeleted { category_id }));
    Ok(())
}

async fn start_repos() -> Result<(ContainerAsync<Postgres>, LedgerRepos)> {
    let (container, pool) = start_migrated_postgres().await?;
    seed_system_categories(&pool).await?;
    let repos = LedgerRepos {
        families: DsqlFamilyRepository::new(pool.clone()),
        accounts: DsqlPaymentAccountRepository::new(pool.clone()),
        categories: DsqlCategoryRepository::new(pool.clone()),
        transactions: DsqlTransactionRepository::new(pool.clone()),
        account_access: DsqlAccountAccessReader::new(pool),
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
    let (family, _) = Family::create_at(
        FamilyName::try_new(name)?,
        CurrencyCode::try_new("USD")?,
        UserId::new_v4(),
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
    now: DateTime<Utc>,
) -> Result<PaymentAccount> {
    let code = CurrencyCode::try_new(currency)?;
    let (account, _) = PaymentAccount::register_at(
        RegisterAccountParams {
            family_id: fam.family_id,
            caller_member_id: fam.owner_member_id,
            caller_role: Role::Owner,
            caller_permissions: vec![],
            owner_member_id: fam.owner_member_id,
            name: AccountName::try_new(name)?,
            kind,
            currency: code.clone(),
            opening_balance: SignedMoney::zero(code),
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

async fn soft_delete_account(
    repo: &DsqlPaymentAccountRepository,
    fam: &FamilyFixture,
    account_id: AccountId,
    now: DateTime<Utc>,
) -> Result<()> {
    let owner = fam.owner_member_id;
    repo.update(fam.family_id, account_id, move |acct| {
        let events = acct.soft_delete_at(owner, Role::Owner, &[], now)?;
        Ok(((), events))
    })
    .await?;
    Ok(())
}

fn build_custom_category(
    family_id: FamilyId,
    name: &str,
    kind: CategoryKind,
) -> Result<Category> {
    let cat = Category::create_custom(CreateCategoryParams {
        family_id,
        caller_role: Role::Owner,
        caller_permissions: vec![],
        name: CategoryName::try_new(name)?,
        kind,
        icon: Some(CategoryIcon::try_new("coffee")?),
        color: Some(HexColor::try_new("#123456")?),
    })?;
    Ok(cat)
}

async fn rename_custom_category(
    repo: &DsqlCategoryRepository,
    family_id: FamilyId,
    category_id: CategoryId,
    new_name: &str,
) -> Result<(), DomainError> {
    let params = UpdateCategoryParams {
        caller_role: Role::Owner,
        caller_permissions: vec![],
        name: CategoryName::try_new(new_name)?,
        icon: Some(CategoryIcon::try_new("cup-soda")?),
        color: Some(HexColor::try_new("#654321")?),
    };
    repo.update(family_id, category_id, move |cat| {
        let events = cat.update(params.clone())?;
        Ok(((), events))
    })
    .await
    .map(|_| ())
}

async fn soft_delete_category(
    repo: &DsqlCategoryRepository,
    family_id: FamilyId,
    category_id: CategoryId,
    now: DateTime<Utc>,
) -> Result<(), DomainError> {
    repo.update(family_id, category_id, move |cat| {
        let events = cat.soft_delete_at(Role::Owner, &[], now)?;
        Ok(((), events))
    })
    .await
    .map(|_| ())
}

async fn record_income(
    repo: &DsqlTransactionRepository,
    fam: &FamilyFixture,
    dest_id: AccountId,
    cat_id: CategoryId,
    amount_val: Decimal,
    now: DateTime<Utc>,
    idempotency_key: Uuid,
) -> Result<Transaction> {
    let amount = PositiveMoney::new(amount_val, CurrencyCode::try_new("USD")?)?;
    let expected = TransactionIdempotencyPayload {
        kind: domain::value_objects::TransactionKind::Income,
        amount: amount.clone(),
        destination_amount: None,
        source_account_id: None,
        destination_account_id: Some(dest_id),
        category_id: Some(cat_id),
        tags: vec![],
        description: Some(TransactionDescription::try_new("Monthly payroll")?),
        occurred_at: now,
    };
    let desc = expected.description.clone();
    let owner = fam.owner_member_id;
    let family_id = fam.family_id;
    let (outcome, events) = repo
        .record(family_id, idempotency_key, &expected, None, Some(dest_id), Some(cat_id), move |ctx| {
            let dest = ctx.destination_account.as_ref().ok_or(DomainError::AccountNotFound { account_id: dest_id })?;
            Transaction::record_income_at(
                RecordIncomeParams {
                    family_id,
                    caller_member_id: owner,
                    caller_role: Role::Owner,
                    caller_permissions: &[],
                    destination_account: dest,
                    category: ctx.category.as_ref(),
                    amount: amount.clone(),
                    tags: vec![],
                    description: desc.clone(),
                    occurred_at: now,
                    idempotency_key,
                },
                now,
            )
        })
        .await?;
    assert_eq!(events.len(), 1);
    match outcome {
        RecordOutcome::Created(tx) => Ok(tx),
        RecordOutcome::Replayed(_) => anyhow::bail!("expected Created outcome"),
    }
}

async fn record_expense(
    repo: &DsqlTransactionRepository,
    fam: &FamilyFixture,
    source_id: AccountId,
    cat_id: CategoryId,
    amount_val: Decimal,
    now: DateTime<Utc>,
    idempotency_key: Uuid,
) -> Result<Transaction> {
    let (outcome, events) =
        record_expense_raw(repo, fam, source_id, cat_id, amount_val, now, idempotency_key).await?;
    assert_eq!(events.len(), 1);
    match outcome {
        RecordOutcome::Created(tx) => Ok(tx),
        RecordOutcome::Replayed(_) => anyhow::bail!("expected Created outcome"),
    }
}

async fn record_expense_raw(
    repo: &DsqlTransactionRepository,
    fam: &FamilyFixture,
    source_id: AccountId,
    cat_id: CategoryId,
    amount_val: Decimal,
    now: DateTime<Utc>,
    idempotency_key: Uuid,
) -> Result<(RecordOutcome, Vec<domain::events::DomainEvent>), DomainError> {
    let amount = PositiveMoney::new(amount_val, CurrencyCode::try_new("USD")?)?;
    let tags = vec![Tag::try_new("groceries")?, Tag::try_new("weekly")?];
    let desc = Some(TransactionDescription::try_new("Trader Joes")?);
    let expected = TransactionIdempotencyPayload {
        kind: domain::value_objects::TransactionKind::Expense,
        amount: amount.clone(),
        destination_amount: None,
        source_account_id: Some(source_id),
        destination_account_id: None,
        category_id: Some(cat_id),
        tags: tags.clone(),
        description: desc.clone(),
        occurred_at: now,
    };
    let owner = fam.owner_member_id;
    let family_id = fam.family_id;
    let created_at = now.trunc_subsecs(6);
    repo.record(
        family_id,
        idempotency_key,
        &expected,
        Some(source_id),
        None,
        Some(cat_id),
        move |ctx| {
            let src = ctx.source_account.as_ref().ok_or(DomainError::AccountNotFound { account_id: source_id })?;
            Transaction::record_expense_at(
                RecordExpenseParams {
                    family_id,
                    caller_member_id: owner,
                    caller_role: Role::Owner,
                    caller_permissions: &[],
                    source_account: src,
                    category: ctx.category.as_ref(),
                    amount: amount.clone(),
                    tags: tags.clone(),
                    description: desc.clone(),
                    occurred_at: now,
                    idempotency_key,
                },
                created_at,
            )
        },
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn record_transfer(
    repo: &DsqlTransactionRepository,
    fam: &FamilyFixture,
    source_id: AccountId,
    dest_id: AccountId,
    cat_id: Option<CategoryId>,
    amount_val: Decimal,
    now: DateTime<Utc>,
    idempotency_key: Uuid,
) -> Result<Transaction> {
    let amount = PositiveMoney::new(amount_val, CurrencyCode::try_new("USD")?)?;
    let expected = TransactionIdempotencyPayload {
        kind: domain::value_objects::TransactionKind::Transfer,
        amount: amount.clone(),
        destination_amount: None,
        source_account_id: Some(source_id),
        destination_account_id: Some(dest_id),
        category_id: cat_id,
        tags: vec![],
        description: None,
        occurred_at: now,
    };
    let owner = fam.owner_member_id;
    let family_id = fam.family_id;
    let (outcome, events) = repo
        .record(family_id, idempotency_key, &expected, Some(source_id), Some(dest_id), cat_id, move |ctx| {
            let src = ctx.source_account.as_ref().ok_or(DomainError::AccountNotFound { account_id: source_id })?;
            let dst = ctx.destination_account.as_ref().ok_or(DomainError::AccountNotFound { account_id: dest_id })?;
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
                    destination_amount: None,
                    tags: vec![],
                    description: None,
                    occurred_at: now,
                    idempotency_key,
                },
                now,
            )
        })
        .await?;
    assert_eq!(events.len(), 1);
    match outcome {
        RecordOutcome::Created(tx) => Ok(tx),
        RecordOutcome::Replayed(_) => anyhow::bail!("expected Created outcome"),
    }
}

#[allow(clippy::too_many_arguments)]
async fn record_cash_withdrawal(
    repo: &DsqlTransactionRepository,
    fam: &FamilyFixture,
    source_id: AccountId,
    dest_id: AccountId,
    cat_id: Option<CategoryId>,
    amount_val: Decimal,
    now: DateTime<Utc>,
    idempotency_key: Uuid,
) -> Result<Transaction> {
    let amount = PositiveMoney::new(amount_val, CurrencyCode::try_new("USD")?)?;
    let expected = TransactionIdempotencyPayload {
        kind: domain::value_objects::TransactionKind::CashWithdrawal,
        amount: amount.clone(),
        destination_amount: None,
        source_account_id: Some(source_id),
        destination_account_id: Some(dest_id),
        category_id: cat_id,
        tags: vec![],
        description: Some(TransactionDescription::try_new("ATM cash")?),
        occurred_at: now,
    };
    let desc = expected.description.clone();
    let owner = fam.owner_member_id;
    let family_id = fam.family_id;
    let (outcome, events) = repo
        .record(family_id, idempotency_key, &expected, Some(source_id), Some(dest_id), cat_id, move |ctx| {
            let src = ctx.source_account.as_ref().ok_or(DomainError::AccountNotFound { account_id: source_id })?;
            let dst = ctx.destination_account.as_ref().ok_or(DomainError::AccountNotFound { account_id: dest_id })?;
            Transaction::record_cash_withdrawal_at(
                RecordCashWithdrawalParams {
                    family_id,
                    caller_member_id: owner,
                    caller_role: Role::Owner,
                    caller_permissions: &[],
                    source_account: src,
                    destination_account: dst,
                    category: ctx.category.as_ref(),
                    amount: amount.clone(),
                    destination_amount: None,
                    tags: vec![],
                    description: desc.clone(),
                    occurred_at: now,
                    idempotency_key,
                },
                now,
            )
        })
        .await?;
    assert_eq!(events.len(), 1);
    match outcome {
        RecordOutcome::Created(tx) => Ok(tx),
        RecordOutcome::Replayed(_) => anyhow::bail!("expected Created outcome"),
    }
}

fn assert_one_created_and_one_replayed(
    r1: (RecordOutcome, Vec<domain::events::DomainEvent>),
    r2: (RecordOutcome, Vec<domain::events::DomainEvent>),
) -> Result<()> {
    match (r1, r2) {
        ((RecordOutcome::Created(a), e1), (RecordOutcome::Replayed(b), e2))
        | ((RecordOutcome::Replayed(b), e2), (RecordOutcome::Created(a), e1)) => {
            assert_eq!(a, b);
            assert_eq!(e1.len(), 1);
            assert!(e2.is_empty());
            Ok(())
        }
        (a, b) => anyhow::bail!("expected 1 Created + 1 Replayed, got ({a:?}, {b:?})"),
    }
}

fn assert_one_created_and_one_conflict(
    r1: Result<(RecordOutcome, Vec<domain::events::DomainEvent>), DomainError>,
    r2: Result<(RecordOutcome, Vec<domain::events::DomainEvent>), DomainError>,
    expected_key: Uuid,
) -> Result<()> {
    match (r1, r2) {
        (Ok((RecordOutcome::Created(_), ev)), Err(DomainError::IdempotencyConflict { idempotency_key }))
        | (Err(DomainError::IdempotencyConflict { idempotency_key }), Ok((RecordOutcome::Created(_), ev)))
            if idempotency_key == expected_key =>
        {
            assert_eq!(ev.len(), 1);
            Ok(())
        }
        (a, b) => anyhow::bail!("expected 1 Created + 1 IdempotencyConflict, got ({a:?}, {b:?})"),
    }
}
