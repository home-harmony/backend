//! Layer 2a PostgreSQL 16 integration tests for [`DsqlCategoryRepository`],
//! [`DsqlTransactionRepository`], [`DsqlAccountAccessReader`], [`DsqlExchangeRateReader`],
//! and [`DsqlFamilyRepository`] currency lookup.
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
        AccountAccessReader, CategoryRepository, ExchangeRateReader, FamilyCurrencyReader,
        FamilyRepository, PaymentAccountRepository, RecordOutcome, TransactionListFilter,
        TransactionRepository,
    },
    value_objects::{
        AccountId, AccountKind, AccountName, CategoryIcon, CategoryId, CategoryKind, CategoryName,
        CurrencyCode, FamilyId, FamilyName, HexColor, InviteTtl, MemberDisplayName, MemberId,
        PositiveMoney, Role, SignedMoney, Tag, TransactionDescription, TransactionId,
        TransactionKind, UserId,
    },
};
use infrastructure::{
    db::{
        migrations::run_postgres_migrations,
        pagination::{Page, PageLimit},
        seed::{SYSTEM_CATEGORIES, seed_system_categories},
    },
    repositories::{
        DsqlAccountAccessReader, DsqlCategoryRepository, DsqlExchangeRateReader,
        DsqlFamilyRepository, DsqlPaymentAccountRepository, DsqlTransactionRepository,
    },
};

struct LedgerRepos {
    pool: PgPool,
    families: DsqlFamilyRepository,
    accounts: DsqlPaymentAccountRepository,
    categories: DsqlCategoryRepository,
    transactions: DsqlTransactionRepository,
    account_access: DsqlAccountAccessReader,
    exchange_rates: DsqlExchangeRateReader,
}

struct FamilyFixture {
    family_id: FamilyId,
    owner_member_id: MemberId,
}

struct MultiMemberFixture {
    family: FamilyFixture,
    member_id: MemberId,
    child_id: MemberId,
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

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn list_keyset_paginates_stably_across_identical_occurred_at_timestamps() -> Result<()> {
    let (_container, repos) = start_repos().await?;
    let fam = seed_family(&repos.families, "Keyset Home").await?;
    let t0 = Utc::now().trunc_subsecs(6);
    let acct = register_account(&repos.accounts, &fam, "Checking", AccountKind::DebitCard, "USD", t0).await?;
    let groceries = CategoryId::from_uuid(SYSTEM_CATEGORIES[4].id);

    let mut seeded = Vec::new();
    for offset_secs in [-3600_i64, 0, 0, 0, 0, 0, 3600] {
        let occurred = t0 + Duration::seconds(offset_secs);
        let tx = record_expense(&repos.transactions, &fam, acct.id(), groceries, Decimal::new(1500, 2), occurred, Uuid::new_v4()).await?;
        seeded.push(tx);
    }

    seeded.sort_by_key(|a| std::cmp::Reverse((a.occurred_at(), a.id().into_inner())));
    let expected_ids: Vec<TransactionId> = seeded.iter().map(Transaction::id).collect();
    let collected = collect_all_keyset_pages(&repos.transactions, fam.family_id, PageLimit::try_new(2)?).await?;

    assert_eq!(collected, expected_ids);
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn list_keyset_applies_filters_audit_toggle_and_tenant_isolation() -> Result<()> {
    let (_container, repos) = start_repos().await?;
    let fam = seed_family(&repos.families, "Filter Home").await?;
    let other_fam = seed_family(&repos.families, "Isolated Home").await?;
    let t0 = Utc::now().trunc_subsecs(6);

    let checking = register_account(&repos.accounts, &fam, "Checking", AccountKind::DebitCard, "USD", t0).await?;
    let savings = register_account(&repos.accounts, &fam, "Savings", AccountKind::BankAccount, "USD", t0).await?;
    let salary_id = CategoryId::from_uuid(SYSTEM_CATEGORIES[0].id);
    let groceries_id = CategoryId::from_uuid(SYSTEM_CATEGORIES[4].id);
    let utilities_id = CategoryId::from_uuid(SYSTEM_CATEGORIES[5].id);

    let inc = record_income(&repos.transactions, &fam, savings.id(), salary_id, Decimal::new(500000, 2), t0 - Duration::hours(2), Uuid::new_v4()).await?;
    let superseded = record_expense(&repos.transactions, &fam, checking.id(), groceries_id, Decimal::new(4000, 2), t0 - Duration::hours(1), Uuid::new_v4()).await?;
    let rev_id = insert_reversal_row(&repos.pool, &fam, &superseded, t0 - Duration::minutes(30)).await?;
    let active_exp = record_expense(&repos.transactions, &fam, checking.id(), utilities_id, Decimal::new(8500, 2), t0, Uuid::new_v4()).await?;
    let xfer = record_transfer(&repos.transactions, &fam, checking.id(), savings.id(), None, Decimal::new(20000, 2), t0 + Duration::hours(1), Uuid::new_v4()).await?;

    assert_list_filters(&repos.transactions, fam.family_id, other_fam.family_id, checking.id(), savings.id(), utilities_id, t0, &[xfer.id(), active_exp.id(), rev_id, superseded.id(), inc.id()]).await
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn list_keyset_member_scope_includes_own_records_and_inbound_allowance_transfers() -> Result<()> {
    let (_container, repos) = start_repos().await?;
    let group = seed_multi_member_family(&repos.families, "Scoped Home").await?;
    let t0 = Utc::now().trunc_subsecs(6);
    let groceries_id = CategoryId::from_uuid(SYSTEM_CATEGORIES[4].id);

    let owner_acct = register_account_for(&repos.accounts, &group.family, group.family.owner_member_id, "Owner Card", AccountKind::DebitCard, "USD", t0).await?;
    let member_acct = register_account_for(&repos.accounts, &group.family, group.member_id, "Member Card", AccountKind::DebitCard, "USD", t0).await?;
    let child_acct = register_account_for(&repos.accounts, &group.family, group.child_id, "Child Wallet", AccountKind::Cash, "USD", t0).await?;

    let child_exp = record_expense_as(&repos.transactions, group.family.family_id, group.child_id, Role::Child, child_acct.id(), groceries_id, Decimal::new(500, 2), t0, Uuid::new_v4()).await?;
    let allowance = record_transfer(&repos.transactions, &group.family, owner_acct.id(), child_acct.id(), None, Decimal::new(2000, 2), t0 + Duration::minutes(1), Uuid::new_v4()).await?;
    let owner_to_member = record_transfer(&repos.transactions, &group.family, owner_acct.id(), member_acct.id(), None, Decimal::new(15000, 2), t0 + Duration::minutes(2), Uuid::new_v4()).await?;
    let member_exp = record_expense_as(&repos.transactions, group.family.family_id, group.member_id, Role::Member, member_acct.id(), groceries_id, Decimal::new(3500, 2), t0 + Duration::minutes(3), Uuid::new_v4()).await?;

    let scoped = repos.transactions.list_keyset(group.family.family_id, &TransactionListFilter { fetch_limit: 20, scoped_to_member_id: Some(group.child_id), ..Default::default() }).await?;
    let scoped_ids: Vec<TransactionId> = scoped.iter().map(Transaction::id).collect();
    assert_eq!(scoped_ids, vec![allowance.id(), child_exp.id()]);

    let unscoped = repos.transactions.list_keyset(group.family.family_id, &TransactionListFilter { fetch_limit: 20, ..Default::default() }).await?;
    let unscoped_ids: Vec<TransactionId> = unscoped.iter().map(Transaction::id).collect();
    assert_eq!(unscoped_ids, vec![member_exp.id(), owner_to_member.id(), allowance.id(), child_exp.id()]);
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn exchange_rate_reader_and_family_currency_reader_return_latest_and_active_values()
-> Result<()> {
    let (_container, repos) = start_repos().await?;
    let fam = seed_family(&repos.families, "FX Currency Home").await?;
    let t0 = Utc::now().trunc_subsecs(6);

    insert_exchange_rate(&repos.pool, "MDL", "EUR", Decimal::new(1910, 2), t0 - Duration::days(1)).await?;
    insert_exchange_rate(&repos.pool, "MDL", "EUR", Decimal::new(1920, 2), t0).await?;

    let mdl = CurrencyCode::try_new("MDL")?;
    let eur = CurrencyCode::try_new("EUR")?;
    let gbp = CurrencyCode::try_new("GBP")?;
    assert_eq!(repos.exchange_rates.find_latest_rate(&mdl, &eur).await?, Some(Decimal::new(1920, 2)));
    assert_eq!(repos.exchange_rates.find_latest_rate(&gbp, &eur).await?, None);

    assert_eq!(repos.families.find_home_currency(fam.family_id).await?, Some(CurrencyCode::try_new("USD")?));
    assert_eq!(repos.families.find_home_currency(FamilyId::new_v4()).await?, None);

    sqlx::query("UPDATE family_families SET deleted_at = $1 WHERE id = $2")
        .bind(t0 + Duration::seconds(10))
        .bind(fam.family_id.into_inner())
        .execute(&repos.pool)
        .await?;
    assert_eq!(repos.families.find_home_currency(fam.family_id).await?, None);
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
        account_access: DsqlAccountAccessReader::new(pool.clone()),
        exchange_rates: DsqlExchangeRateReader::new(pool.clone()),
        pool,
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

async fn seed_multi_member_family(
    repo: &DsqlFamilyRepository,
    name: &str,
) -> Result<MultiMemberFixture> {
    let now = Utc::now().trunc_subsecs(6);
    let owner_user_id = UserId::new_v4();
    let (mut family, _) = Family::create_at(
        FamilyName::try_new(name)?,
        CurrencyCode::try_new("USD")?,
        owner_user_id,
        MemberDisplayName::try_new("Owner")?,
        now,
    )?;
    let owner_member_id = family.members()[0].id();
    let (mem_inv, _) = family.create_invite_at(owner_user_id, Role::Member, vec![], None, InviteTtl::from_hours(24)?, now)?;
    let (member, _) = family.accept_invite_at(mem_inv.token(), UserId::new_v4(), MemberDisplayName::try_new("Spouse")?, now)?;
    let (child_inv, _) = family.create_invite_at(owner_user_id, Role::Child, vec![], None, InviteTtl::from_hours(24)?, now)?;
    let (child, _) = family.accept_invite_at(child_inv.token(), UserId::new_v4(), MemberDisplayName::try_new("Kid")?, now)?;
    repo.insert_new(&family).await?;
    Ok(MultiMemberFixture {
        family: FamilyFixture {
            family_id: family.id(),
            owner_member_id,
        },
        member_id: member.id(),
        child_id: child.id(),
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
    register_account_for(repo, fam, fam.owner_member_id, name, kind, currency, now).await
}

async fn register_account_for(
    repo: &DsqlPaymentAccountRepository,
    fam: &FamilyFixture,
    owner_member_id: MemberId,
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
            owner_member_id,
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

async fn collect_all_keyset_pages(
    repo: &DsqlTransactionRepository,
    family_id: FamilyId,
    limit: PageLimit,
) -> Result<Vec<TransactionId>> {
    let mut cursor = None;
    let mut collected = Vec::new();
    let fetch_limit = u32::try_from(limit.query_limit_plus_one())?;

    loop {
        let rows = repo
            .list_keyset(
                family_id,
                &TransactionListFilter {
                    cursor,
                    fetch_limit,
                    ..Default::default()
                },
            )
            .await?;
        let page = Page::from_limited_query_result(rows, limit, |tx| {
            (tx.occurred_at(), tx.id().into_inner())
        });
        collected.extend(page.items.iter().map(Transaction::id));
        let Some(next) = page.next_cursor else {
            assert!(!page.has_more);
            break;
        };
        assert!(page.has_more);
        cursor = Some((next.timestamp, TransactionId::from_uuid(next.id)));
    }
    Ok(collected)
}

#[allow(clippy::too_many_arguments)]
async fn assert_list_filters(
    repo: &DsqlTransactionRepository,
    family_id: FamilyId,
    other_family_id: FamilyId,
    checking_id: AccountId,
    savings_id: AccountId,
    utilities_id: CategoryId,
    t0: DateTime<Utc>,
    all_desc: &[TransactionId],
) -> Result<()> {
    let default_rows = repo.list_keyset(family_id, &TransactionListFilter { fetch_limit: 20, ..Default::default() }).await?;
    assert_eq!(ids(&default_rows), vec![all_desc[0], all_desc[1], all_desc[4]]);

    let audit_rows = repo.list_keyset(family_id, &TransactionListFilter { fetch_limit: 20, include_audit: true, ..Default::default() }).await?;
    assert_eq!(ids(&audit_rows), all_desc);

    let by_cat = repo.list_keyset(family_id, &TransactionListFilter { fetch_limit: 20, category_id: Some(utilities_id), ..Default::default() }).await?;
    assert_eq!(ids(&by_cat), vec![all_desc[1]]);

    let by_savings = repo.list_keyset(family_id, &TransactionListFilter { fetch_limit: 20, account_id: Some(savings_id), ..Default::default() }).await?;
    assert_eq!(ids(&by_savings), vec![all_desc[0], all_desc[4]]);

    let by_checking = repo.list_keyset(family_id, &TransactionListFilter { fetch_limit: 20, account_id: Some(checking_id), ..Default::default() }).await?;
    assert_eq!(ids(&by_checking), vec![all_desc[0], all_desc[1]]);

    let by_kind = repo.list_keyset(family_id, &TransactionListFilter { fetch_limit: 20, kind: Some(TransactionKind::Transfer), ..Default::default() }).await?;
    assert_eq!(ids(&by_kind), vec![all_desc[0]]);

    let by_range = repo.list_keyset(family_id, &TransactionListFilter { fetch_limit: 20, from: Some(t0 - Duration::hours(1)), to: Some(t0), include_audit: true, ..Default::default() }).await?;
    assert_eq!(ids(&by_range), vec![all_desc[1], all_desc[2], all_desc[3]]);

    let other_rows = repo.list_keyset(other_family_id, &TransactionListFilter { fetch_limit: 20, include_audit: true, ..Default::default() }).await?;
    assert!(other_rows.is_empty());
    Ok(())
}

fn ids(rows: &[Transaction]) -> Vec<TransactionId> {
    rows.iter().map(Transaction::id).collect()
}

async fn insert_reversal_row(
    pool: &PgPool,
    fam: &FamilyFixture,
    original: &Transaction,
    occurred_at: DateTime<Utc>,
) -> Result<TransactionId> {
    let rev_id = TransactionId::now_v7();
    sqlx::query(
        "INSERT INTO ledger_transactions \
             (id, family_id, recorded_by, kind, amount_value, amount_currency, \
              source_account_id, category_id, amendment_of_id, tags, \
              occurred_at, created_at, idempotency_key) \
         VALUES ($1, $2, $3, 'reversal', $4, $5, $6, $7, $8, '[]'::jsonb, $9, $9, $10)",
    )
    .bind(rev_id.into_inner())
    .bind(fam.family_id.into_inner())
    .bind(fam.owner_member_id.into_inner())
    .bind(original.amount().amount())
    .bind(original.amount().currency().as_str())
    .bind(original.source_account_id().map(AccountId::into_inner))
    .bind(original.category_id().map(CategoryId::into_inner))
    .bind(original.id().into_inner())
    .bind(occurred_at)
    .bind(Uuid::new_v4())
    .execute(pool)
    .await?;
    Ok(rev_id)
}

async fn insert_exchange_rate(
    pool: &PgPool,
    base: &str,
    quote: &str,
    rate: Decimal,
    fetched_at: DateTime<Utc>,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO exchange_rates (id, base_currency, quote_currency, rate, fetched_at) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(Uuid::new_v4())
    .bind(base)
    .bind(quote)
    .bind(rate)
    .bind(fetched_at)
    .execute(pool)
    .await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn record_expense_as(
    repo: &DsqlTransactionRepository,
    family_id: FamilyId,
    caller_member_id: MemberId,
    caller_role: Role,
    source_id: AccountId,
    cat_id: CategoryId,
    amount_val: Decimal,
    now: DateTime<Utc>,
    idempotency_key: Uuid,
) -> Result<Transaction> {
    let amount = PositiveMoney::new(amount_val, CurrencyCode::try_new("USD")?)?;
    let expected = TransactionIdempotencyPayload {
        kind: TransactionKind::Expense,
        amount: amount.clone(),
        destination_amount: None,
        source_account_id: Some(source_id),
        destination_account_id: None,
        category_id: Some(cat_id),
        tags: vec![],
        description: None,
        occurred_at: now,
    };
    let (outcome, _) = repo
        .record(family_id, idempotency_key, &expected, Some(source_id), None, Some(cat_id), move |ctx| {
            let src = ctx.source_account.as_ref().ok_or(DomainError::AccountNotFound { account_id: source_id })?;
            Transaction::record_expense_at(
                RecordExpenseParams {
                    family_id,
                    caller_member_id,
                    caller_role,
                    caller_permissions: &[],
                    source_account: src,
                    category: ctx.category.as_ref(),
                    amount: amount.clone(),
                    tags: vec![],
                    description: None,
                    occurred_at: now,
                    idempotency_key,
                },
                now,
            )
        })
        .await?;
    match outcome {
        RecordOutcome::Created(tx) => Ok(tx),
        RecordOutcome::Replayed(_) => anyhow::bail!("expected Created outcome"),
    }
}
