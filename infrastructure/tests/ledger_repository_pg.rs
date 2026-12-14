//! Layer 2a PostgreSQL 16 integration tests for [`DsqlCategoryRepository`],
//! [`DsqlTransactionRepository`], [`DsqlAccountAccessReader`], [`DsqlExchangeRateRepository`],
//! and [`DsqlFamilyRepository`] currency lookup.
//!
//! Run with Docker active:
//! `cargo test -p infrastructure -- --ignored`

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, NaiveDate, SubsecRound, Utc};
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
    errors::DomainError,
    events::DomainEvent,
    family::{Family, FamilyName, FamilyRepository, InviteTtl, MemberDisplayName},
    ledger::{
        AccountAccessReader, AmendOutcome, AmendTransactionParams, AmendedPair, Category,
        CategoryIcon, CategoryKind, CategoryName, CategoryParams, CategoryRepository,
        CreateCategoryParams, DatedRate, ExchangeRateReader, FamilyCurrencyReader, LedgerError,
        LedgerEvent, ListedTransaction, RecordCashWithdrawalParams, RecordExpenseParams,
        RecordIncomeParams, RecordOutcome, RecordRecurringExpenseTxParams, RecordTransferParams,
        Tag, Transaction, TransactionDescription, TransactionIdempotencyPayload, TransactionKind,
        TransactionListFilter, TransactionRepository, TransactionSource, UpdateCategoryParams,
        derive_recurring_record_idempotency_key, loan_payment_occurred_at,
    },
    shared_kernel::{
        AccountId, CategoryId, CurrencyCode, ExchangeRateId, FamilyActor, FamilyId, HexColor,
        MemberId, PositiveMoney, RecurringPaymentId, RecurringPaymentRecordId, Role, SignedMoney,
        TransactionId, UserId,
    },
};
use infrastructure::{
    db::{
        migrations::run_postgres_migrations,
        pagination::{Page, PageLimit},
        seed::{SYSTEM_CATEGORIES, seed_system_categories},
    },
    repositories::{
        DsqlAccountAccessReader, DsqlCategoryRepository, DsqlExchangeRateRepository,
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
    exchange_rates: DsqlExchangeRateRepository,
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

    let salary_id = CategoryId::from_uuid_unchecked(SYSTEM_CATEGORIES[0].id);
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

    rename_custom_category(
        &repos.categories,
        fam_a.family_id,
        custom.id(),
        "Specialty Coffee",
    )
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
    let debit = register_account(
        &repos.accounts,
        &fam_a,
        "Main Checking",
        AccountKind::DebitCard,
        "USD",
        t0,
    )
    .await?;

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

    soft_delete_account(
        &repos.accounts,
        &fam_a,
        debit.id(),
        t0 + Duration::seconds(5),
    )
    .await?;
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

    let checking = register_account(
        &repos.accounts,
        &fam,
        "Checking",
        AccountKind::DebitCard,
        "USD",
        t0,
    )
    .await?;
    let savings = register_account(
        &repos.accounts,
        &fam,
        "Savings",
        AccountKind::BankAccount,
        "USD",
        t0,
    )
    .await?;
    let cash = register_account(
        &repos.accounts,
        &fam,
        "Wallet",
        AccountKind::Cash,
        "USD",
        t0,
    )
    .await?;
    let salary_id = CategoryId::from_uuid_unchecked(SYSTEM_CATEGORIES[0].id);
    let groceries_id = CategoryId::from_uuid_unchecked(SYSTEM_CATEGORIES[4].id);
    let atm_id = CategoryId::from_uuid_unchecked(SYSTEM_CATEGORIES[15].id);

    let inc = record_income(
        &repos.transactions,
        &fam,
        checking.id(),
        salary_id,
        Decimal::new(500000, 2),
        t0,
        Uuid::new_v4(),
    )
    .await?;
    let exp = record_expense(
        &repos.transactions,
        &fam,
        checking.id(),
        groceries_id,
        Decimal::new(4250, 2),
        t0,
        Uuid::new_v4(),
    )
    .await?;
    let xfer = record_transfer(
        &repos.transactions,
        &fam,
        checking.id(),
        savings.id(),
        None,
        Decimal::new(30000, 2),
        t0,
        Uuid::new_v4(),
    )
    .await?;
    let wd = record_cash_withdrawal(
        &repos.transactions,
        &fam,
        checking.id(),
        cash.id(),
        Some(atm_id),
        Decimal::new(10000, 2),
        t0,
        Uuid::new_v4(),
    )
    .await?;

    for tx in [&inc, &exp, &xfer, &wd] {
        assert_eq!(tx.id().as_uuid().get_version_num(), 7);
        let loaded = repos
            .transactions
            .find_by_id(fam.family_id, tx.id())
            .await?
            .context("recorded transaction must round-trip via find_by_id")?;
        assert_eq!(&loaded, tx);
        assert!(
            repos
                .transactions
                .find_by_id(other_fam.family_id, tx.id())
                .await?
                .is_none()
        );
    }
    let exp_tags: Vec<&str> = exp.tags().iter().map(Tag::as_str).collect();
    assert_eq!(exp_tags, vec!["groceries", "weekly"]);
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn record_round_trips_transaction_source_and_api_rows_have_none() -> Result<()> {
    let (_container, repos) = start_repos().await?;
    let fam = seed_family(&repos.families, "Sourced Rows").await?;
    let now = Utc::now().trunc_subsecs(6);
    let account = register_account(
        &repos.accounts,
        &fam,
        "Bills",
        AccountKind::BankAccount,
        "USD",
        now,
    )
    .await?;
    let groceries = CategoryId::from_uuid_unchecked(SYSTEM_CATEGORIES[4].id);

    let record_id = RecurringPaymentRecordId::now_v7();
    let sourced = record_recurring_expense(
        &repos.transactions,
        &fam,
        account.id(),
        groceries,
        record_id,
        now,
    )
    .await?;
    assert_eq!(
        sourced.source(),
        Some(TransactionSource::RecurringRecord(record_id))
    );
    let loaded = repos
        .transactions
        .find_by_id(fam.family_id, sourced.id())
        .await?
        .context("sourced row should load")?;
    assert_eq!(
        loaded.source(),
        Some(TransactionSource::RecurringRecord(record_id))
    );
    assert_eq!(loaded, sourced);

    let (stored_type, stored_id): (Option<String>, Option<Uuid>) = sqlx::query_as(
        "SELECT source_type, source_id FROM ledger_transactions WHERE family_id = $1 AND id = $2",
    )
    .bind(fam.family_id.into_inner())
    .bind(sourced.id().into_inner())
    .fetch_one(&repos.pool)
    .await?;
    assert_eq!(stored_type.as_deref(), Some("recurring_record"));
    assert_eq!(stored_id, Some(record_id.into_inner()));

    let api_row = record_expense(
        &repos.transactions,
        &fam,
        account.id(),
        groceries,
        Decimal::new(1_500, 2),
        now,
        Uuid::now_v7(),
    )
    .await?;
    let api_loaded = repos
        .transactions
        .find_by_id(fam.family_id, api_row.id())
        .await?
        .context("API row should load")?;
    assert_eq!(api_loaded.source(), None);

    let listed = repos
        .transactions
        .list_keyset(
            fam.family_id,
            &TransactionListFilter {
                fetch_limit: 10,
                ..TransactionListFilter::default()
            },
        )
        .await?;
    let listed_source = |id: TransactionId| {
        listed
            .iter()
            .find(|row| row.transaction.id() == id)
            .map(|row| row.transaction.source())
    };
    assert_eq!(
        listed_source(sourced.id()),
        Some(Some(TransactionSource::RecurringRecord(record_id)))
    );
    assert_eq!(listed_source(api_row.id()), Some(None));
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn record_rejects_missing_and_soft_deleted_accounts_and_categories() -> Result<()> {
    let (_container, repos) = start_repos().await?;
    let fam = seed_family(&repos.families, "Guard Checks").await?;
    let t0 = Utc::now().trunc_subsecs(6);
    let acct = register_account(
        &repos.accounts,
        &fam,
        "Checking",
        AccountKind::DebitCard,
        "USD",
        t0,
    )
    .await?;
    let custom_cat = build_custom_category(fam.family_id, "Snacks", CategoryKind::Expense)?;
    repos.categories.insert_new(&custom_cat).await?;

    let missing_acct = AccountId::new_v4();
    let err = record_expense_raw(
        &repos.transactions,
        &fam,
        missing_acct,
        custom_cat.id(),
        Decimal::new(1000, 2),
        t0,
        Uuid::new_v4(),
    )
    .await
    .expect_err("unknown account must fail");
    assert_eq!(
        err,
        DomainError::AccountNotFound {
            account_id: missing_acct
        }
    );

    let missing_cat = CategoryId::new_v4();
    let err = record_expense_raw(
        &repos.transactions,
        &fam,
        acct.id(),
        missing_cat,
        Decimal::new(1000, 2),
        t0,
        Uuid::new_v4(),
    )
    .await
    .expect_err("unknown category must fail");
    assert_eq!(
        err,
        DomainError::CategoryNotFound {
            category_id: missing_cat
        }
    );

    soft_delete_category(&repos.categories, fam.family_id, custom_cat.id(), t0).await?;
    let err = record_expense_raw(
        &repos.transactions,
        &fam,
        acct.id(),
        custom_cat.id(),
        Decimal::new(1000, 2),
        t0,
        Uuid::new_v4(),
    )
    .await
    .expect_err("soft-deleted category must fail");
    assert_eq!(
        err,
        DomainError::CategoryDeleted {
            category_id: custom_cat.id()
        }
    );

    let active_cat = CategoryId::from_uuid_unchecked(SYSTEM_CATEGORIES[4].id);
    soft_delete_account(&repos.accounts, &fam, acct.id(), t0).await?;
    let err = record_expense_raw(
        &repos.transactions,
        &fam,
        acct.id(),
        active_cat,
        Decimal::new(1000, 2),
        t0,
        Uuid::new_v4(),
    )
    .await
    .expect_err("soft-deleted account must fail");
    assert_eq!(
        err,
        DomainError::AccountDeleted {
            account_id: acct.id()
        }
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn idempotency_replays_exact_payload_with_zero_events_and_rejects_modified_payload()
-> Result<()> {
    let (_container, repos) = start_repos().await?;
    let fam = seed_family(&repos.families, "Idempotency Home").await?;
    let t0 = Utc::now().trunc_subsecs(6);
    let acct = register_account(
        &repos.accounts,
        &fam,
        "Checking",
        AccountKind::DebitCard,
        "USD",
        t0,
    )
    .await?;
    let groceries = CategoryId::from_uuid_unchecked(SYSTEM_CATEGORIES[4].id);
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
    assert_eq!(
        conflict,
        DomainError::IdempotencyConflict {
            idempotency_key: idem_key
        }
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn concurrent_identical_idempotency_key_resolves_to_one_created_and_one_replayed()
-> Result<()> {
    let (_container, repos) = start_repos().await?;
    let fam = seed_family(&repos.families, "Concurrent Idem Home").await?;
    let t0 = Utc::now().trunc_subsecs(6);
    let acct = register_account(
        &repos.accounts,
        &fam,
        "Checking",
        AccountKind::DebitCard,
        "USD",
        t0,
    )
    .await?;
    let groceries = CategoryId::from_uuid_unchecked(SYSTEM_CATEGORIES[4].id);
    let idem_key = Uuid::new_v4();

    let (r1, r2) = tokio::join!(
        record_expense_raw(
            &repos.transactions,
            &fam,
            acct.id(),
            groceries,
            Decimal::new(1995, 2),
            t0,
            idem_key
        ),
        record_expense_raw(
            &repos.transactions,
            &fam,
            acct.id(),
            groceries,
            Decimal::new(1995, 2),
            t0,
            idem_key
        ),
    );
    assert_one_created_and_one_replayed(r1?, r2?)?;

    let conflict_key = Uuid::new_v4();
    let (c1, c2) = tokio::join!(
        record_expense_raw(
            &repos.transactions,
            &fam,
            acct.id(),
            groceries,
            Decimal::new(1000, 2),
            t0,
            conflict_key
        ),
        record_expense_raw(
            &repos.transactions,
            &fam,
            acct.id(),
            groceries,
            Decimal::new(2000, 2),
            t0,
            conflict_key
        ),
    );
    assert_one_created_and_one_conflict(c1, c2, conflict_key)
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn concurrent_opposite_direction_transfers_never_deadlock() -> Result<()> {
    let (_container, repos) = start_repos().await?;
    let fam = seed_family(&repos.families, "Lock Order Home").await?;
    let t0 = Utc::now().trunc_subsecs(6);
    let a = register_account(
        &repos.accounts,
        &fam,
        "Account A",
        AccountKind::BankAccount,
        "USD",
        t0,
    )
    .await?;
    let b = register_account(
        &repos.accounts,
        &fam,
        "Account B",
        AccountKind::BankAccount,
        "USD",
        t0,
    )
    .await?;

    let (ab, ba) = tokio::join!(
        record_transfer(
            &repos.transactions,
            &fam,
            a.id(),
            b.id(),
            None,
            Decimal::new(5000, 2),
            t0,
            Uuid::new_v4()
        ),
        record_transfer(
            &repos.transactions,
            &fam,
            b.id(),
            a.id(),
            None,
            Decimal::new(7500, 2),
            t0,
            Uuid::new_v4()
        ),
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
    let acct = register_account(
        &repos.accounts,
        &fam,
        "Checking",
        AccountKind::DebitCard,
        "USD",
        t0,
    )
    .await?;
    let groceries = CategoryId::from_uuid_unchecked(SYSTEM_CATEGORIES[4].id);

    let mut seeded = Vec::new();
    for offset_secs in [-3600_i64, 0, 0, 0, 0, 0, 3600] {
        let occurred = t0 + Duration::seconds(offset_secs);
        let tx = record_expense(
            &repos.transactions,
            &fam,
            acct.id(),
            groceries,
            Decimal::new(1500, 2),
            occurred,
            Uuid::new_v4(),
        )
        .await?;
        seeded.push(tx);
    }

    seeded.sort_by_key(|a| std::cmp::Reverse((a.occurred_at(), a.id().into_inner())));
    let expected_ids: Vec<TransactionId> = seeded.iter().map(Transaction::id).collect();
    let collected =
        collect_all_keyset_pages(&repos.transactions, fam.family_id, PageLimit::try_new(2)?)
            .await?;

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

    let checking = register_account(
        &repos.accounts,
        &fam,
        "Checking",
        AccountKind::DebitCard,
        "USD",
        t0,
    )
    .await?;
    let savings = register_account(
        &repos.accounts,
        &fam,
        "Savings",
        AccountKind::BankAccount,
        "USD",
        t0,
    )
    .await?;
    let salary_id = CategoryId::from_uuid_unchecked(SYSTEM_CATEGORIES[0].id);
    let groceries_id = CategoryId::from_uuid_unchecked(SYSTEM_CATEGORIES[4].id);
    let utilities_id = CategoryId::from_uuid_unchecked(SYSTEM_CATEGORIES[5].id);

    let inc = record_income(
        &repos.transactions,
        &fam,
        savings.id(),
        salary_id,
        Decimal::new(500000, 2),
        t0 - Duration::hours(2),
        Uuid::new_v4(),
    )
    .await?;
    let superseded = record_expense(
        &repos.transactions,
        &fam,
        checking.id(),
        groceries_id,
        Decimal::new(4000, 2),
        t0 - Duration::hours(1),
        Uuid::new_v4(),
    )
    .await?;
    let rev_id =
        insert_reversal_row(&repos.pool, &fam, &superseded, t0 - Duration::minutes(30)).await?;
    let active_exp = record_expense(
        &repos.transactions,
        &fam,
        checking.id(),
        utilities_id,
        Decimal::new(8500, 2),
        t0,
        Uuid::new_v4(),
    )
    .await?;
    let xfer = record_transfer(
        &repos.transactions,
        &fam,
        checking.id(),
        savings.id(),
        None,
        Decimal::new(20000, 2),
        t0 + Duration::hours(1),
        Uuid::new_v4(),
    )
    .await?;

    assert_list_filters(
        &repos.transactions,
        fam.family_id,
        other_fam.family_id,
        checking.id(),
        savings.id(),
        utilities_id,
        t0,
        &[
            xfer.id(),
            active_exp.id(),
            rev_id,
            superseded.id(),
            inc.id(),
        ],
    )
    .await
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn list_keyset_member_scope_includes_own_records_and_inbound_allowance_transfers()
-> Result<()> {
    let (_container, repos) = start_repos().await?;
    let group = seed_multi_member_family(&repos.families, "Scoped Home").await?;
    let t0 = Utc::now().trunc_subsecs(6);
    let groceries_id = CategoryId::from_uuid_unchecked(SYSTEM_CATEGORIES[4].id);

    let owner_acct = register_account_for(
        &repos.accounts,
        &group.family,
        group.family.owner_member_id,
        "Owner Card",
        AccountKind::DebitCard,
        "USD",
        t0,
    )
    .await?;
    let member_acct = register_account_for(
        &repos.accounts,
        &group.family,
        group.member_id,
        "Member Card",
        AccountKind::DebitCard,
        "USD",
        t0,
    )
    .await?;
    let child_acct = register_account_for(
        &repos.accounts,
        &group.family,
        group.child_id,
        "Child Wallet",
        AccountKind::Cash,
        "USD",
        t0,
    )
    .await?;

    let child_exp = record_expense_as(
        &repos.transactions,
        group.family.family_id,
        group.child_id,
        Role::Child,
        child_acct.id(),
        groceries_id,
        Decimal::new(500, 2),
        t0,
        Uuid::new_v4(),
    )
    .await?;
    let allowance = record_transfer(
        &repos.transactions,
        &group.family,
        owner_acct.id(),
        child_acct.id(),
        None,
        Decimal::new(2000, 2),
        t0 + Duration::minutes(1),
        Uuid::new_v4(),
    )
    .await?;
    let owner_to_member = record_transfer(
        &repos.transactions,
        &group.family,
        owner_acct.id(),
        member_acct.id(),
        None,
        Decimal::new(15000, 2),
        t0 + Duration::minutes(2),
        Uuid::new_v4(),
    )
    .await?;
    let member_exp = record_expense_as(
        &repos.transactions,
        group.family.family_id,
        group.member_id,
        Role::Member,
        member_acct.id(),
        groceries_id,
        Decimal::new(3500, 2),
        t0 + Duration::minutes(3),
        Uuid::new_v4(),
    )
    .await?;

    let scoped = repos
        .transactions
        .list_keyset(
            group.family.family_id,
            &TransactionListFilter {
                fetch_limit: 20,
                scoped_to_member_id: Some(group.child_id),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(ids(&scoped), vec![allowance.id(), child_exp.id()]);

    let unscoped = repos
        .transactions
        .list_keyset(
            group.family.family_id,
            &TransactionListFilter {
                fetch_limit: 20,
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(
        ids(&unscoped),
        vec![
            member_exp.id(),
            owner_to_member.id(),
            allowance.id(),
            child_exp.id()
        ]
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn list_keyset_projects_is_amended_and_touched_accounts_including_deleted_and_both_legs()
-> Result<()> {
    let (_container, repos) = start_repos().await?;
    let group = seed_multi_member_family(&repos.families, "Capability Home").await?;
    let fam = &group.family;
    let t0 = Utc::now().trunc_subsecs(6);
    let t1 = t0 + Duration::minutes(5);
    let groceries_id = CategoryId::from_uuid_unchecked(SYSTEM_CATEGORIES[4].id);

    let owner_acct = register_account_for(
        &repos.accounts,
        fam,
        fam.owner_member_id,
        "Owner Card",
        AccountKind::DebitCard,
        "USD",
        t0,
    )
    .await?;
    let child_acct = register_account_for(
        &repos.accounts,
        fam,
        group.child_id,
        "Child Wallet",
        AccountKind::Cash,
        "USD",
        t0,
    )
    .await?;

    let plain = record_expense(
        &repos.transactions,
        fam,
        owner_acct.id(),
        groceries_id,
        Decimal::new(1000, 2),
        t0,
        Uuid::new_v4(),
    )
    .await?;
    let amended = record_expense(
        &repos.transactions,
        fam,
        owner_acct.id(),
        groceries_id,
        Decimal::new(2000, 2),
        t0,
        Uuid::new_v4(),
    )
    .await?;
    let pair = amend_expense(
        &repos.transactions,
        fam,
        amended.id(),
        owner_acct.id(),
        groceries_id,
        Decimal::new(2100, 2),
        t1,
        Uuid::new_v4(),
    )
    .await?;
    let allowance = record_transfer(
        &repos.transactions,
        fam,
        owner_acct.id(),
        child_acct.id(),
        None,
        Decimal::new(500, 2),
        t0,
        Uuid::new_v4(),
    )
    .await?;
    soft_delete_account(&repos.accounts, fam, child_acct.id(), t1).await?;

    let rows = repos
        .transactions
        .list_keyset(
            fam.family_id,
            &TransactionListFilter {
                fetch_limit: 20,
                include_audit: true,
                ..Default::default()
            },
        )
        .await?;
    let row = |id: TransactionId| {
        rows.iter()
            .find(|r| r.transaction.id() == id)
            .context("row missing from listing")
    };

    // is_amended uses the EXISTS_ACTIVE_AMENDMENT_SQL predicate.
    assert!(row(amended.id())?.state.is_already_amended);
    for id in [
        plain.id(),
        pair.reversal.id(),
        pair.corrected.id(),
        allowance.id(),
    ] {
        assert!(
            !row(id)?.state.is_already_amended,
            "{id} must not be amended"
        );
    }

    // Both legs are projected, the soft-deleted child account included, with their real owners.
    let legs: Vec<(AccountId, MemberId, bool)> = row(allowance.id())?
        .state
        .touched_accounts
        .iter()
        .map(|a| (a.account_id, a.owner_member_id, a.is_deleted))
        .collect();
    assert_eq!(
        legs,
        vec![
            (owner_acct.id(), fam.owner_member_id, false),
            (child_acct.id(), group.child_id, true)
        ]
    );
    let single: Vec<AccountId> = row(plain.id())?
        .state
        .touched_accounts
        .iter()
        .map(|a| a.account_id)
        .collect();
    assert_eq!(single, vec![owner_acct.id()]);
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn soft_delete_loads_original_accounts_for_ld21_including_deleted_own_account() -> Result<()>
{
    let (_container, repos) = start_repos().await?;
    let group = seed_multi_member_family(&repos.families, "LD-21 Home").await?;
    let fam = &group.family;
    let t0 = Utc::now().trunc_subsecs(6);
    let groceries_id = CategoryId::from_uuid_unchecked(SYSTEM_CATEGORIES[4].id);

    let owner_acct = register_account_for(
        &repos.accounts,
        fam,
        fam.owner_member_id,
        "Owner Card",
        AccountKind::DebitCard,
        "USD",
        t0,
    )
    .await?;
    let child_acct = register_account_for(
        &repos.accounts,
        fam,
        group.child_id,
        "Child Wallet",
        AccountKind::Cash,
        "USD",
        t0,
    )
    .await?;
    let child_exp = record_expense_as(
        &repos.transactions,
        fam.family_id,
        group.child_id,
        Role::Child,
        child_acct.id(),
        groceries_id,
        Decimal::new(300, 2),
        t0,
        Uuid::new_v4(),
    )
    .await?;
    let allowance = record_transfer(
        &repos.transactions,
        fam,
        owner_acct.id(),
        child_acct.id(),
        None,
        Decimal::new(500, 2),
        t0,
        Uuid::new_v4(),
    )
    .await?;
    soft_delete_account(
        &repos.accounts,
        fam,
        child_acct.id(),
        t0 + Duration::minutes(1),
    )
    .await?;

    let child_delete = |id| {
        soft_delete_as(
            &repos.transactions,
            fam.family_id,
            group.child_id,
            Role::Child,
            id,
            t0 + Duration::minutes(2),
        )
    };
    assert_eq!(
        child_delete(allowance.id()).await,
        Err(DomainError::InsufficientRole { role: Role::Child })
    );
    assert_eq!(
        child_delete(child_exp.id())
            .await
            .map(|events| events.len()),
        Ok(1)
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn exchange_rate_reader_and_family_currency_reader_return_latest_and_active_values()
-> Result<()> {
    let (_container, repos) = start_repos().await?;
    let fam = seed_family(&repos.families, "FX Currency Home").await?;
    let t0 = Utc::now().trunc_subsecs(6);

    insert_exchange_rate(
        &repos.pool,
        "MDL",
        "EUR",
        Decimal::new(1910, 2),
        t0 - Duration::days(1),
    )
    .await?;
    insert_exchange_rate(&repos.pool, "MDL", "EUR", Decimal::new(1920, 2), t0).await?;

    let mdl = CurrencyCode::try_new("MDL")?;
    let eur = CurrencyCode::try_new("EUR")?;
    let gbp = CurrencyCode::try_new("GBP")?;
    let today = t0.date_naive();
    let yesterday = today - Duration::days(1);
    assert_eq!(
        repos.exchange_rates.find_rate(&mdl, &eur, today).await?,
        Some(DatedRate {
            rate: Decimal::new(1920, 2),
            rate_date: today
        })
    );
    assert_eq!(
        repos
            .exchange_rates
            .find_rate(&mdl, &eur, yesterday)
            .await?,
        Some(DatedRate {
            rate: Decimal::new(1910, 2),
            rate_date: yesterday
        })
    );
    assert_eq!(
        repos
            .exchange_rates
            .find_rate(&mdl, &eur, yesterday - Duration::days(1))
            .await?,
        None
    );
    assert_eq!(
        repos.exchange_rates.find_rate(&gbp, &eur, today).await?,
        None
    );

    assert_eq!(
        repos.families.find_home_currency(fam.family_id).await?,
        Some(CurrencyCode::try_new("USD")?)
    );
    assert_eq!(
        repos
            .families
            .find_home_currency(FamilyId::new_v4())
            .await?,
        None
    );

    sqlx::query("UPDATE family_families SET deleted_at = $1 WHERE id = $2")
        .bind(t0 + Duration::seconds(10))
        .bind(fam.family_id.into_inner())
        .execute(&repos.pool)
        .await?;
    assert_eq!(
        repos.families.find_home_currency(fam.family_id).await?,
        None
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn amend_single_and_cross_currency_preserves_original_and_orders_audit_trail() -> Result<()> {
    let (_container, repos) = start_repos().await?;
    let fam = seed_family(&repos.families, "Amend Home").await?;
    let t0 = Utc::now().trunc_subsecs(6);
    let t1 = t0 + Duration::minutes(5);
    let usd_acct = register_account(
        &repos.accounts,
        &fam,
        "USD Checking",
        AccountKind::DebitCard,
        "USD",
        t0,
    )
    .await?;
    let eur_acct = register_account(
        &repos.accounts,
        &fam,
        "EUR Savings",
        AccountKind::BankAccount,
        "EUR",
        t0,
    )
    .await?;
    let groceries = CategoryId::from_uuid_unchecked(SYSTEM_CATEGORIES[4].id);

    let orig_exp = record_expense(
        &repos.transactions,
        &fam,
        usd_acct.id(),
        groceries,
        Decimal::new(4000, 2),
        t0,
        Uuid::new_v4(),
    )
    .await?;
    let exp_pair = amend_expense(
        &repos.transactions,
        &fam,
        orig_exp.id(),
        usd_acct.id(),
        groceries,
        Decimal::new(5500, 2),
        t1,
        Uuid::new_v4(),
    )
    .await?;
    assert_single_currency_amendment(&repos.transactions, fam.family_id, &orig_exp, &exp_pair, t1)
        .await?;

    let t2 = t1 + Duration::minutes(5);
    let t3 = t2 + Duration::minutes(5);
    let orig_fx = record_fx_transfer(
        &repos.transactions,
        &fam,
        usd_acct.id(),
        eur_acct.id(),
        Decimal::new(10000, 2),
        Decimal::new(9200, 2),
        t2,
        Uuid::new_v4(),
    )
    .await?;
    let fx_pair = amend_fx_transfer(
        &repos.transactions,
        &fam,
        orig_fx.id(),
        usd_acct.id(),
        eur_acct.id(),
        Decimal::new(12000, 2),
        Decimal::new(11040, 2),
        t3,
        Uuid::new_v4(),
    )
    .await?;
    assert_cross_currency_amendment(
        &repos.transactions,
        fam.family_id,
        usd_acct.id(),
        eur_acct.id(),
        &orig_fx,
        &fx_pair,
    )
    .await
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn amend_idempotency_replays_with_zero_events_and_rejects_mismatch() -> Result<()> {
    let (_container, repos) = start_repos().await?;
    let fam = seed_family(&repos.families, "Amend Idem Home").await?;
    let t0 = Utc::now().trunc_subsecs(6);
    let t1 = t0 + Duration::minutes(1);
    let acct = register_account(
        &repos.accounts,
        &fam,
        "Checking",
        AccountKind::DebitCard,
        "USD",
        t0,
    )
    .await?;
    let groceries = CategoryId::from_uuid_unchecked(SYSTEM_CATEGORIES[4].id);

    let orig_a = record_expense(
        &repos.transactions,
        &fam,
        acct.id(),
        groceries,
        Decimal::new(2500, 2),
        t0,
        Uuid::new_v4(),
    )
    .await?;
    let orig_b = record_expense(
        &repos.transactions,
        &fam,
        acct.id(),
        groceries,
        Decimal::new(3000, 2),
        t0,
        Uuid::new_v4(),
    )
    .await?;
    let key_a = Uuid::new_v4();

    let (first_outcome, first_events) = amend_expense_raw(
        &repos.transactions,
        &fam,
        orig_a.id(),
        acct.id(),
        groceries,
        Decimal::new(2800, 2),
        t1,
        key_a,
    )
    .await?;
    let AmendOutcome::Created(created_pair) = first_outcome else {
        anyhow::bail!("first amend must return Created");
    };
    assert_eq!(first_events.len(), 2);

    let (replay_outcome, replay_events) = amend_expense_raw(
        &repos.transactions,
        &fam,
        orig_a.id(),
        acct.id(),
        groceries,
        Decimal::new(2800, 2),
        t1 + Duration::nanoseconds(456),
        key_a,
    )
    .await?;
    assert_eq!(replay_outcome, AmendOutcome::Replayed(created_pair));
    assert!(replay_events.is_empty());

    let modified_err = amend_expense_raw(
        &repos.transactions,
        &fam,
        orig_a.id(),
        acct.id(),
        groceries,
        Decimal::new(9999, 2),
        t1,
        key_a,
    )
    .await
    .expect_err("modified amend payload must fail with IdempotencyConflict");
    assert_eq!(
        modified_err,
        DomainError::IdempotencyConflict {
            idempotency_key: key_a
        }
    );

    let other_target_err = amend_expense_raw(
        &repos.transactions,
        &fam,
        orig_b.id(),
        acct.id(),
        groceries,
        Decimal::new(2800, 2),
        t1,
        key_a,
    )
    .await
    .expect_err("reusing amend key on a different transaction must fail");
    assert_eq!(
        other_target_err,
        DomainError::IdempotencyConflict {
            idempotency_key: key_a
        }
    );

    let race_key = Uuid::new_v4();
    let (r1, r2) = tokio::join!(
        amend_expense_raw(
            &repos.transactions,
            &fam,
            orig_b.id(),
            acct.id(),
            groceries,
            Decimal::new(3500, 2),
            t1,
            race_key
        ),
        amend_expense_raw(
            &repos.transactions,
            &fam,
            orig_b.id(),
            acct.id(),
            groceries,
            Decimal::new(3500, 2),
            t1,
            race_key
        ),
    );
    assert_one_amend_created_and_one_replayed(r1?, r2?)
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn concurrent_double_amendment_with_distinct_keys_allows_exactly_one() -> Result<()> {
    let (_container, repos) = start_repos().await?;
    let fam = seed_family(&repos.families, "Double Amend Race").await?;
    let t0 = Utc::now().trunc_subsecs(6);
    let t1 = t0 + Duration::minutes(1);
    let acct = register_account(
        &repos.accounts,
        &fam,
        "Checking",
        AccountKind::DebitCard,
        "USD",
        t0,
    )
    .await?;
    let groceries = CategoryId::from_uuid_unchecked(SYSTEM_CATEGORIES[4].id);

    let orig = record_expense(
        &repos.transactions,
        &fam,
        acct.id(),
        groceries,
        Decimal::new(5000, 2),
        t0,
        Uuid::new_v4(),
    )
    .await?;
    let (r1, r2) = tokio::join!(
        amend_expense_raw(
            &repos.transactions,
            &fam,
            orig.id(),
            acct.id(),
            groceries,
            Decimal::new(6000, 2),
            t1,
            Uuid::new_v4()
        ),
        amend_expense_raw(
            &repos.transactions,
            &fam,
            orig.id(),
            acct.id(),
            groceries,
            Decimal::new(7000, 2),
            t1,
            Uuid::new_v4()
        ),
    );
    let winner = assert_one_amend_created_and_one_already_amended(r1, r2, orig.id())?;

    let audit_rows = repos
        .transactions
        .list_keyset(
            fam.family_id,
            &TransactionListFilter {
                fetch_limit: 20,
                include_audit: true,
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(
        ids(&audit_rows),
        vec![winner.corrected.id(), winner.reversal.id(), orig.id()]
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn soft_delete_hides_transaction_and_rejects_double_delete_amended_and_reversal() -> Result<()>
{
    let (_container, repos) = start_repos().await?;
    let fam = seed_family(&repos.families, "Soft Delete Home").await?;
    let other_fam = seed_family(&repos.families, "Other Delete Tenant").await?;
    let t0 = Utc::now().trunc_subsecs(6);
    let t1 = t0 + Duration::minutes(2);
    let acct = register_account(
        &repos.accounts,
        &fam,
        "Checking",
        AccountKind::DebitCard,
        "USD",
        t0,
    )
    .await?;
    let groceries = CategoryId::from_uuid_unchecked(SYSTEM_CATEGORIES[4].id);

    let tx_del = record_expense(
        &repos.transactions,
        &fam,
        acct.id(),
        groceries,
        Decimal::new(1500, 2),
        t0,
        Uuid::new_v4(),
    )
    .await?;
    let tx_amended = record_expense(
        &repos.transactions,
        &fam,
        acct.id(),
        groceries,
        Decimal::new(2000, 2),
        t0,
        Uuid::new_v4(),
    )
    .await?;
    let pair = amend_expense(
        &repos.transactions,
        &fam,
        tx_amended.id(),
        acct.id(),
        groceries,
        Decimal::new(2200, 2),
        t1,
        Uuid::new_v4(),
    )
    .await?;

    let events = soft_delete_tx(&repos.transactions, &fam, tx_del.id(), t1).await?;
    assert_eq!(events.len(), 1);
    assert!(
        matches!(events[0], DomainEvent::Ledger(LedgerEvent::TransactionDeleted { transaction_id, .. }) if transaction_id == tx_del.id())
    );

    let reloaded = repos
        .transactions
        .find_by_id(fam.family_id, tx_del.id())
        .await?
        .context("soft-deleted row should still load by id")?;
    assert!(reloaded.is_deleted());
    let visible = repos
        .transactions
        .list_keyset(
            fam.family_id,
            &TransactionListFilter {
                fetch_limit: 20,
                include_audit: true,
                ..Default::default()
            },
        )
        .await?;
    assert!(
        visible
            .iter()
            .all(|row| row.transaction.id() != tx_del.id())
    );

    assert_eq!(
        soft_delete_tx(&repos.transactions, &fam, tx_del.id(), t1).await,
        Err(DomainError::Ledger(LedgerError::TransactionDeleted {
            transaction_id: tx_del.id()
        }))
    );
    assert_eq!(
        amend_expense_raw(
            &repos.transactions,
            &fam,
            tx_del.id(),
            acct.id(),
            groceries,
            Decimal::new(1800, 2),
            t1,
            Uuid::new_v4()
        )
        .await,
        Err(DomainError::Ledger(LedgerError::TransactionDeleted {
            transaction_id: tx_del.id()
        }))
    );
    assert_eq!(
        soft_delete_tx(&repos.transactions, &fam, tx_amended.id(), t1).await,
        Err(DomainError::Ledger(
            LedgerError::TransactionAlreadyAmended {
                transaction_id: tx_amended.id()
            }
        ))
    );
    assert_eq!(
        soft_delete_tx(&repos.transactions, &fam, pair.reversal.id(), t1).await,
        Err(DomainError::Ledger(LedgerError::CannotAmendReversal))
    );
    assert_eq!(
        soft_delete_tx(&repos.transactions, &other_fam, tx_del.id(), t1).await,
        Err(DomainError::Ledger(LedgerError::TransactionNotFound {
            transaction_id: tx_del.id()
        }))
    );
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
        Err(DomainError::Ledger(
            LedgerError::CannotModifySystemCategory { .. }
        ))
    ));

    let rename_err = rename_custom_category(repo, family_id, salary.id(), "Hacked").await;
    assert_eq!(
        rename_err,
        Err(DomainError::Ledger(
            LedgerError::CannotModifySystemCategory {
                category_id: salary.id()
            }
        ))
    );
    let delete_err =
        soft_delete_category(repo, family_id, salary.id(), Utc::now().trunc_subsecs(6)).await;
    assert_eq!(
        delete_err,
        Err(DomainError::Ledger(
            LedgerError::CannotModifySystemCategory {
                category_id: salary.id()
            }
        ))
    );
    Ok(())
}

async fn assert_cross_tenant_category_isolation(
    repo: &DsqlCategoryRepository,
    other_family_id: FamilyId,
    category_id: CategoryId,
) -> Result<()> {
    assert!(
        repo.find_visible_by_id(other_family_id, category_id)
            .await?
            .is_none()
    );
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
    assert!(
        with_deleted
            .iter()
            .any(|c| c.id() == category_id && c.is_deleted())
    );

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
        exchange_rates: DsqlExchangeRateRepository::new(pool.clone()),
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
    let (mem_inv, _) = family.create_invite_at(
        owner_user_id,
        Role::Member,
        vec![],
        None,
        InviteTtl::from_hours(24)?,
        now,
    )?;
    let (member, _) = family.accept_invite_at(
        mem_inv.token().context("raw invite token")?,
        UserId::new_v4(),
        MemberDisplayName::try_new("Spouse")?,
        now,
    )?;
    let (child_inv, _) = family.create_invite_at(
        owner_user_id,
        Role::Child,
        vec![],
        None,
        InviteTtl::from_hours(24)?,
        now,
    )?;
    let (child, _) = family.accept_invite_at(
        child_inv.token().context("raw invite token")?,
        UserId::new_v4(),
        MemberDisplayName::try_new("Kid")?,
        now,
    )?;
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
            actor: FamilyActor::new(fam.owner_member_id, Role::Owner, &[]),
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
        let events = acct.soft_delete_at(FamilyActor::new(owner, Role::Owner, &[]), now)?;
        Ok(((), events))
    })
    .await?;
    Ok(())
}

fn build_custom_category(family_id: FamilyId, name: &str, kind: CategoryKind) -> Result<Category> {
    let cat = Category::create_custom(CreateCategoryParams {
        family_id,
        actor: FamilyActor::new(MemberId::new_v4(), Role::Owner, &[]),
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
        actor: FamilyActor::new(MemberId::new_v4(), Role::Owner, &[]),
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
        let events =
            cat.soft_delete_at(FamilyActor::new(MemberId::new_v4(), Role::Owner, &[]), now)?;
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
        recorded_by: fam.owner_member_id,
        kind: domain::ledger::TransactionKind::Income,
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
        .record(
            family_id,
            idempotency_key,
            &expected,
            None,
            Some(dest_id),
            Some(cat_id),
            move |ctx| {
                let dest =
                    ctx.destination_account
                        .as_ref()
                        .ok_or(DomainError::AccountNotFound {
                            account_id: dest_id,
                        })?;
                Transaction::record_income_at(
                    RecordIncomeParams {
                        family_id,
                        actor: FamilyActor::new(owner, Role::Owner, &[]),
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
            },
        )
        .await?;
    assert_eq!(events.len(), 1);
    match outcome {
        RecordOutcome::Created(tx) => Ok(tx),
        RecordOutcome::Replayed(_) => anyhow::bail!("expected Created outcome"),
    }
}

async fn record_recurring_expense(
    repo: &DsqlTransactionRepository,
    fam: &FamilyFixture,
    source_id: AccountId,
    cat_id: CategoryId,
    record_id: RecurringPaymentRecordId,
    now: DateTime<Utc>,
) -> Result<Transaction> {
    let amount = PositiveMoney::new(Decimal::new(125_000, 2), CurrencyCode::try_new("USD")?)?;
    let paid_date = NaiveDate::from_ymd_opt(2026, 12, 5).context("valid date")?;
    let description = Some(TransactionDescription::try_new("Rent")?);
    let expected = TransactionIdempotencyPayload {
        recorded_by: fam.owner_member_id,
        kind: TransactionKind::Expense,
        amount: amount.clone(),
        destination_amount: None,
        source_account_id: Some(source_id),
        destination_account_id: None,
        category_id: Some(cat_id),
        tags: vec![],
        description: description.clone(),
        occurred_at: loan_payment_occurred_at(paid_date),
    };
    let family_id = fam.family_id;
    let recorded_by = fam.owner_member_id;
    let (outcome, _) = repo
        .record(
            family_id,
            derive_recurring_record_idempotency_key(family_id, record_id),
            &expected,
            Some(source_id),
            None,
            Some(cat_id),
            |ctx| {
                Transaction::record_recurring_expense_at(
                    RecordRecurringExpenseTxParams {
                        family_id,
                        recurring_payment_id: RecurringPaymentId::new_v4(),
                        record_id,
                        recorded_by,
                        source_account: ctx.source_account.as_ref().ok_or(
                            DomainError::AccountNotFound {
                                account_id: source_id,
                            },
                        )?,
                        category: ctx.category.as_ref().ok_or(DomainError::CategoryNotFound {
                            category_id: cat_id,
                        })?,
                        paid_date,
                        amount: amount.clone(),
                        description: description.clone(),
                    },
                    now,
                )
            },
        )
        .await?;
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
    let (outcome, events) = record_expense_raw(
        repo,
        fam,
        source_id,
        cat_id,
        amount_val,
        now,
        idempotency_key,
    )
    .await?;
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
        recorded_by: fam.owner_member_id,
        kind: domain::ledger::TransactionKind::Expense,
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
            let src = ctx
                .source_account
                .as_ref()
                .ok_or(DomainError::AccountNotFound {
                    account_id: source_id,
                })?;
            Transaction::record_expense_at(
                RecordExpenseParams {
                    family_id,
                    actor: FamilyActor::new(owner, Role::Owner, &[]),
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
        recorded_by: fam.owner_member_id,
        kind: domain::ledger::TransactionKind::Transfer,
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
        .record(
            family_id,
            idempotency_key,
            &expected,
            Some(source_id),
            Some(dest_id),
            cat_id,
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
                        actor: FamilyActor::new(owner, Role::Owner, &[]),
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
            },
        )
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
        recorded_by: fam.owner_member_id,
        kind: domain::ledger::TransactionKind::CashWithdrawal,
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
        .record(
            family_id,
            idempotency_key,
            &expected,
            Some(source_id),
            Some(dest_id),
            cat_id,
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
                Transaction::record_cash_withdrawal_at(
                    RecordCashWithdrawalParams {
                        family_id,
                        actor: FamilyActor::new(owner, Role::Owner, &[]),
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
            },
        )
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
        (
            Ok((RecordOutcome::Created(_), ev)),
            Err(DomainError::IdempotencyConflict { idempotency_key }),
        )
        | (
            Err(DomainError::IdempotencyConflict { idempotency_key }),
            Ok((RecordOutcome::Created(_), ev)),
        ) if idempotency_key == expected_key => {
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
        let rows: Vec<Transaction> = rows.into_iter().map(|row| row.transaction).collect();
        let page = Page::from_limited_query_result(rows, limit, |tx| {
            (tx.occurred_at(), tx.id().into_inner())
        });
        collected.extend(page.items.iter().map(Transaction::id));
        let Some(next) = page.next_cursor else {
            assert!(!page.has_more);
            break;
        };
        assert!(page.has_more);
        cursor = Some((next.timestamp, TransactionId::from_uuid_unchecked(next.id)));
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
    let default_rows = repo
        .list_keyset(
            family_id,
            &TransactionListFilter {
                fetch_limit: 20,
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(
        ids(&default_rows),
        vec![all_desc[0], all_desc[1], all_desc[4]]
    );

    let audit_rows = repo
        .list_keyset(
            family_id,
            &TransactionListFilter {
                fetch_limit: 20,
                include_audit: true,
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(ids(&audit_rows), all_desc);

    let by_cat = repo
        .list_keyset(
            family_id,
            &TransactionListFilter {
                fetch_limit: 20,
                category_id: Some(utilities_id),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(ids(&by_cat), vec![all_desc[1]]);

    let by_savings = repo
        .list_keyset(
            family_id,
            &TransactionListFilter {
                fetch_limit: 20,
                account_id: Some(savings_id),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(ids(&by_savings), vec![all_desc[0], all_desc[4]]);

    let by_checking = repo
        .list_keyset(
            family_id,
            &TransactionListFilter {
                fetch_limit: 20,
                account_id: Some(checking_id),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(ids(&by_checking), vec![all_desc[0], all_desc[1]]);

    let by_kind = repo
        .list_keyset(
            family_id,
            &TransactionListFilter {
                fetch_limit: 20,
                kind: Some(TransactionKind::Transfer),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(ids(&by_kind), vec![all_desc[0]]);

    let by_range = repo
        .list_keyset(
            family_id,
            &TransactionListFilter {
                fetch_limit: 20,
                from: Some(t0 - Duration::hours(1)),
                to: Some(t0),
                include_audit: true,
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(ids(&by_range), vec![all_desc[1], all_desc[2], all_desc[3]]);

    let other_rows = repo
        .list_keyset(
            other_family_id,
            &TransactionListFilter {
                fetch_limit: 20,
                include_audit: true,
                ..Default::default()
            },
        )
        .await?;
    assert!(other_rows.is_empty());
    Ok(())
}

fn ids(rows: &[ListedTransaction]) -> Vec<TransactionId> {
    rows.iter().map(|row| row.transaction.id()).collect()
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
        "INSERT INTO exchange_rates \
         (id, provider, base_currency, quote_currency, rate, rate_date, fetched_at) \
         VALUES ($1, 'bnm', $2, $3, $4, $5, $6)",
    )
    .bind(ExchangeRateId::now_v7().into_inner())
    .bind(base)
    .bind(quote)
    .bind(rate)
    .bind(fetched_at.date_naive())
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
        recorded_by: caller_member_id,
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
        .record(
            family_id,
            idempotency_key,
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
                        actor: FamilyActor::new(caller_member_id, caller_role, &[]),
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
            },
        )
        .await?;
    match outcome {
        RecordOutcome::Created(tx) => Ok(tx),
        RecordOutcome::Replayed(_) => anyhow::bail!("expected Created outcome"),
    }
}

#[allow(clippy::too_many_arguments)]
async fn record_fx_transfer(
    repo: &DsqlTransactionRepository,
    fam: &FamilyFixture,
    source_id: AccountId,
    dest_id: AccountId,
    usd_val: Decimal,
    eur_val: Decimal,
    now: DateTime<Utc>,
    idempotency_key: Uuid,
) -> Result<Transaction> {
    let amount = PositiveMoney::new(usd_val, CurrencyCode::try_new("USD")?)?;
    let dest_amount = PositiveMoney::new(eur_val, CurrencyCode::try_new("EUR")?)?;
    let expected = TransactionIdempotencyPayload {
        recorded_by: fam.owner_member_id,
        kind: TransactionKind::Transfer,
        amount: amount.clone(),
        destination_amount: Some(dest_amount.clone()),
        source_account_id: Some(source_id),
        destination_account_id: Some(dest_id),
        category_id: None,
        tags: vec![],
        description: Some(TransactionDescription::try_new("USD to EUR wire")?),
        occurred_at: now,
    };
    let desc = expected.description.clone();
    let (owner, family_id) = (fam.owner_member_id, fam.family_id);
    let (outcome, events) = repo
        .record(
            family_id,
            idempotency_key,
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
                        actor: FamilyActor::new(owner, Role::Owner, &[]),
                        source_account: src,
                        destination_account: dst,
                        category: ctx.category.as_ref(),
                        amount: amount.clone(),
                        destination_amount: Some(dest_amount.clone()),
                        tags: vec![],
                        description: desc.clone(),
                        occurred_at: now,
                        idempotency_key,
                    },
                    now,
                )
            },
        )
        .await?;
    assert_eq!(events.len(), 1);
    match outcome {
        RecordOutcome::Created(tx) => Ok(tx),
        RecordOutcome::Replayed(_) => anyhow::bail!("expected Created outcome"),
    }
}

#[allow(clippy::too_many_arguments)]
async fn amend_expense(
    repo: &DsqlTransactionRepository,
    fam: &FamilyFixture,
    target_id: TransactionId,
    source_id: AccountId,
    cat_id: CategoryId,
    amount_val: Decimal,
    now: DateTime<Utc>,
    idempotency_key: Uuid,
) -> Result<AmendedPair> {
    let (outcome, events) = amend_expense_raw(
        repo,
        fam,
        target_id,
        source_id,
        cat_id,
        amount_val,
        now,
        idempotency_key,
    )
    .await?;
    assert_eq!(events.len(), 2);
    match outcome {
        AmendOutcome::Created(pair) => Ok(pair),
        AmendOutcome::Replayed(_) => anyhow::bail!("expected Created amend outcome"),
    }
}

#[allow(clippy::too_many_arguments)]
async fn amend_expense_raw(
    repo: &DsqlTransactionRepository,
    fam: &FamilyFixture,
    target_id: TransactionId,
    source_id: AccountId,
    cat_id: CategoryId,
    amount_val: Decimal,
    now: DateTime<Utc>,
    idempotency_key: Uuid,
) -> Result<(AmendOutcome, Vec<DomainEvent>), DomainError> {
    let amount = PositiveMoney::new(amount_val, CurrencyCode::try_new("USD")?)?;
    let tags = vec![Tag::try_new("amended")?];
    let desc = Some(TransactionDescription::try_new("Corrected groceries")?);
    let expected = TransactionIdempotencyPayload {
        recorded_by: fam.owner_member_id,
        kind: TransactionKind::Expense,
        amount: amount.clone(),
        destination_amount: None,
        source_account_id: Some(source_id),
        destination_account_id: None,
        category_id: Some(cat_id),
        tags: tags.clone(),
        description: desc.clone(),
        occurred_at: now,
    };
    let (owner, family_id) = (fam.owner_member_id, fam.family_id);
    let created_at = now.trunc_subsecs(6);
    repo.amend(
        family_id,
        target_id,
        idempotency_key,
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
                    actor: FamilyActor::new(owner, Role::Owner, &[]),
                    corrected_kind: TransactionKind::Expense,
                    source_account: ctx.source_account.as_ref(),
                    destination_account: ctx.destination_account.as_ref(),
                    category: ctx.category.as_ref(),
                    amount: amount.clone(),
                    destination_amount: None,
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
async fn amend_fx_transfer(
    repo: &DsqlTransactionRepository,
    fam: &FamilyFixture,
    target_id: TransactionId,
    source_id: AccountId,
    dest_id: AccountId,
    usd_val: Decimal,
    eur_val: Decimal,
    now: DateTime<Utc>,
    idempotency_key: Uuid,
) -> Result<AmendedPair> {
    let amount = PositiveMoney::new(usd_val, CurrencyCode::try_new("USD")?)?;
    let dest_amount = PositiveMoney::new(eur_val, CurrencyCode::try_new("EUR")?)?;
    let expected = TransactionIdempotencyPayload {
        recorded_by: fam.owner_member_id,
        kind: TransactionKind::Transfer,
        amount: amount.clone(),
        destination_amount: Some(dest_amount.clone()),
        source_account_id: Some(source_id),
        destination_account_id: Some(dest_id),
        category_id: None,
        tags: vec![],
        description: Some(TransactionDescription::try_new("Corrected wire")?),
        occurred_at: now,
    };
    let desc = expected.description.clone();
    let (owner, family_id) = (fam.owner_member_id, fam.family_id);
    let (outcome, events) = repo
        .amend(
            family_id,
            target_id,
            idempotency_key,
            &expected,
            Some(source_id),
            Some(dest_id),
            None,
            move |original, state, ctx| {
                Transaction::amend_at(
                    AmendTransactionParams {
                        original,
                        is_already_amended: state.is_already_amended,
                        original_accounts: &state.touched_accounts,
                        actor: FamilyActor::new(owner, Role::Owner, &[]),
                        corrected_kind: TransactionKind::Transfer,
                        source_account: ctx.source_account.as_ref(),
                        destination_account: ctx.destination_account.as_ref(),
                        category: ctx.category.as_ref(),
                        amount: amount.clone(),
                        destination_amount: Some(dest_amount.clone()),
                        tags: vec![],
                        description: desc.clone(),
                        occurred_at: now,
                        idempotency_key,
                    },
                    now,
                )
            },
        )
        .await?;
    assert_eq!(events.len(), 2);
    match outcome {
        AmendOutcome::Created(pair) => Ok(pair),
        AmendOutcome::Replayed(_) => anyhow::bail!("expected Created amend outcome"),
    }
}

async fn soft_delete_tx(
    repo: &DsqlTransactionRepository,
    fam: &FamilyFixture,
    target_id: TransactionId,
    now: DateTime<Utc>,
) -> Result<Vec<DomainEvent>, DomainError> {
    let owner = fam.owner_member_id;
    repo.soft_delete(fam.family_id, target_id, move |tx, state| {
        tx.soft_delete_at(
            FamilyActor::new(owner, Role::Owner, &[]),
            state.is_already_amended,
            &state.touched_accounts,
            now,
        )
    })
    .await
}

async fn soft_delete_as(
    repo: &DsqlTransactionRepository,
    family_id: FamilyId,
    caller_member_id: MemberId,
    caller_role: Role,
    target_id: TransactionId,
    now: DateTime<Utc>,
) -> Result<Vec<DomainEvent>, DomainError> {
    repo.soft_delete(family_id, target_id, move |tx, state| {
        tx.soft_delete_at(
            FamilyActor::new(caller_member_id, caller_role, &[]),
            state.is_already_amended,
            &state.touched_accounts,
            now,
        )
    })
    .await
}

async fn assert_single_currency_amendment(
    repo: &DsqlTransactionRepository,
    family_id: FamilyId,
    original: &Transaction,
    pair: &AmendedPair,
    corrected_occurred_at: DateTime<Utc>,
) -> Result<()> {
    assert!(pair.reversal.id() < pair.corrected.id());
    assert_eq!(pair.reversal.amendment_of_id(), Some(original.id()));
    assert_eq!(pair.corrected.amendment_of_id(), Some(original.id()));
    assert_eq!(pair.reversal.kind(), TransactionKind::Reversal);
    // LD-19: Reversal keeps the original's business date; Corrected takes the payload's.
    assert_eq!(pair.reversal.occurred_at(), original.occurred_at());
    assert_eq!(pair.corrected.occurred_at(), corrected_occurred_at);
    assert_ne!(pair.reversal.occurred_at(), pair.corrected.occurred_at());

    let reloaded_orig = repo
        .find_by_id(family_id, original.id())
        .await?
        .context("original row must remain")?;
    assert_eq!(reloaded_orig.deleted_at(), None);
    assert_eq!(
        repo.find_by_id(family_id, pair.reversal.id())
            .await?
            .as_ref(),
        Some(&pair.reversal)
    );
    assert_eq!(
        repo.find_by_id(family_id, pair.corrected.id())
            .await?
            .as_ref(),
        Some(&pair.corrected)
    );

    let default_rows = repo
        .list_keyset(
            family_id,
            &TransactionListFilter {
                fetch_limit: 20,
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(ids(&default_rows), vec![pair.corrected.id()]);

    let audit_rows = repo
        .list_keyset(
            family_id,
            &TransactionListFilter {
                fetch_limit: 20,
                include_audit: true,
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(
        ids(&audit_rows),
        vec![pair.corrected.id(), pair.reversal.id(), original.id()]
    );
    Ok(())
}

async fn assert_cross_currency_amendment(
    repo: &DsqlTransactionRepository,
    family_id: FamilyId,
    usd_acct_id: AccountId,
    eur_acct_id: AccountId,
    original: &Transaction,
    pair: &AmendedPair,
) -> Result<()> {
    assert!(pair.reversal.id() < pair.corrected.id());
    assert_eq!(pair.reversal.source_account_id(), Some(eur_acct_id));
    assert_eq!(pair.reversal.destination_account_id(), Some(usd_acct_id));
    assert_eq!(pair.reversal.amount().amount(), Decimal::new(9200, 2));
    assert_eq!(pair.reversal.amount().currency().as_str(), "EUR");
    assert_eq!(
        pair.reversal
            .destination_amount()
            .map(PositiveMoney::amount),
        Some(Decimal::new(10000, 2))
    );
    assert_eq!(
        pair.reversal
            .destination_amount()
            .map(|m| m.currency().as_str()),
        Some("USD")
    );

    let reloaded_orig = repo
        .find_by_id(family_id, original.id())
        .await?
        .context("original FX row must remain")?;
    assert_eq!(reloaded_orig.deleted_at(), None);
    assert_eq!(
        repo.find_by_id(family_id, pair.reversal.id())
            .await?
            .as_ref(),
        Some(&pair.reversal)
    );
    assert_eq!(
        repo.find_by_id(family_id, pair.corrected.id())
            .await?
            .as_ref(),
        Some(&pair.corrected)
    );

    let audit_rows = repo
        .list_keyset(
            family_id,
            &TransactionListFilter {
                fetch_limit: 20,
                include_audit: true,
                ..Default::default()
            },
        )
        .await?;
    let fx_slice = &ids(&audit_rows)[..3];
    assert_eq!(
        fx_slice,
        &[pair.corrected.id(), pair.reversal.id(), original.id()]
    );
    Ok(())
}

fn assert_one_amend_created_and_one_replayed(
    r1: (AmendOutcome, Vec<DomainEvent>),
    r2: (AmendOutcome, Vec<DomainEvent>),
) -> Result<()> {
    match (r1, r2) {
        ((AmendOutcome::Created(a), e1), (AmendOutcome::Replayed(b), e2))
        | ((AmendOutcome::Replayed(b), e2), (AmendOutcome::Created(a), e1)) => {
            assert_eq!(a, b);
            assert_eq!(e1.len(), 2);
            assert!(e2.is_empty());
            Ok(())
        }
        (a, b) => anyhow::bail!("expected 1 Created + 1 Replayed amend, got ({a:?}, {b:?})"),
    }
}

fn assert_one_amend_created_and_one_already_amended(
    r1: Result<(AmendOutcome, Vec<DomainEvent>), DomainError>,
    r2: Result<(AmendOutcome, Vec<DomainEvent>), DomainError>,
    target_id: TransactionId,
) -> Result<AmendedPair> {
    match (r1, r2) {
        (
            Ok((AmendOutcome::Created(pair), ev)),
            Err(DomainError::Ledger(LedgerError::TransactionAlreadyAmended { transaction_id })),
        )
        | (
            Err(DomainError::Ledger(LedgerError::TransactionAlreadyAmended { transaction_id })),
            Ok((AmendOutcome::Created(pair), ev)),
        ) if transaction_id == target_id => {
            assert_eq!(ev.len(), 2);
            Ok(pair)
        }
        (a, b) => {
            anyhow::bail!("expected 1 Created + 1 TransactionAlreadyAmended, got ({a:?}, {b:?})")
        }
    }
}
