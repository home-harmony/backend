//! Layer 2a database integration tests executing all embedded migrations against PostgreSQL 16.
//!
//! Run with Docker active:
//! `cargo test -p infrastructure -- --ignored`

use std::collections::BTreeSet;

use anyhow::Result;
use sqlx::{PgPool, postgres::PgPoolOptions};
use testcontainers_modules::{
    postgres::Postgres,
    testcontainers::{ContainerAsync, ImageExt, runners::AsyncRunner},
};
use uuid::Uuid;

use infrastructure::db::{
    migrations::run_postgres_migrations,
    seed::{
        SYSTEM_CATEGORIES, normalize_legacy_other_roles, seed_system_categories,
        validate_role_check_constraints,
    },
};

const EXPECTED_MIGRATION_COUNT: usize = 47;
const EXPECTED_SYSTEM_CATEGORY_COUNT: u64 = 16;

const EXPECTED_TABLES: [&str; 18] = [
    "family_families",
    "family_members",
    "family_invite_tokens",
    "payment_accounts",
    "account_balance_snapshots",
    "ledger_categories",
    "ledger_transactions",
    "debt_loan_kinds",
    "debt_loans",
    "debt_loan_payments",
    "debt_repayment_plans",
    "recurring_payments",
    "recurring_payment_records",
    "budget_monthly_budgets",
    "budget_envelopes",
    "planning_savings_goals",
    "goal_contributions",
    "exchange_rates",
];

const EXPECTED_INDEXES: [&str; 24] = [
    "idx_members_family",
    "idx_accounts_family",
    "idx_balance_snapshots_account",
    "idx_tx_family_time",
    "idx_tx_account_src",
    "idx_tx_account_dst",
    "idx_loan_kinds_family",
    "idx_loans_family",
    "idx_loan_payments",
    "idx_recurring_family",
    "idx_recurring_due",
    "idx_recurring_linked_loan",
    "idx_recurring_records",
    "idx_goals_family",
    "idx_goal_contributions",
    "idx_exchange_rates",
    "idx_members_user",
    "idx_invite_tokens_family",
    "idx_categories_family",
    "idx_tx_amendment_of",
    "idx_tx_account_src_created",
    "idx_tx_account_dst_created",
    "idx_tx_account_src_deleted",
    "idx_tx_account_dst_deleted",
];

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn postgres_applies_all_migrations_idempotently_and_enforces_constraints() -> Result<()> {
    let (_container, pool) = start_postgres().await?;

    assert_migration_runs_and_catalog(&pool).await?;
    assert_post_migration_seed_and_role_validation(&pool).await?;

    let (family_id, owner_member_id) = seed_family_with_owner(&pool).await?;
    assert_member_guest_accepted_and_other_rejected(&pool, family_id).await?;
    assert_invite_guest_accepted_and_other_rejected(&pool, family_id, owner_member_id).await?;
    assert_owner_invite_rejected(&pool, family_id, owner_member_id).await?;
    assert_orphan_member_rejected(&pool).await?;
    assert_cross_tenant_fk_rejected(&pool, family_id, owner_member_id).await?;
    assert_idempotency_key_scoped_per_family(&pool, family_id, owner_member_id).await?;
    Ok(())
}

async fn start_postgres() -> Result<(ContainerAsync<Postgres>, PgPool)> {
    let container = Postgres::default().with_tag("16-alpine").start().await?;
    let host = container.get_host().await?;
    let port = container.get_host_port_ipv4(5432).await?;
    let url = format!("postgres://postgres:postgres@{host}:{port}/postgres");
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await?;
    Ok((container, pool))
}

async fn assert_migration_runs_and_catalog(pool: &PgPool) -> Result<()> {
    let first_run = run_postgres_migrations(pool).await?;
    assert_eq!(first_run.total_migrations, EXPECTED_MIGRATION_COUNT);
    assert_eq!(first_run.applied_now, EXPECTED_MIGRATION_COUNT);
    assert_eq!(first_run.already_applied, 0);
    assert_eq!(first_run.active_async_jobs, 0);

    let second_run = run_postgres_migrations(pool).await?;
    assert_eq!(second_run.total_migrations, EXPECTED_MIGRATION_COUNT);
    assert_eq!(second_run.applied_now, 0);
    assert_eq!(second_run.already_applied, EXPECTED_MIGRATION_COUNT);

    let tables = fetch_tables(pool).await?;
    let expected_tables: BTreeSet<String> =
        EXPECTED_TABLES.into_iter().map(str::to_owned).collect();
    assert_eq!(tables, expected_tables);

    let indexes = fetch_indexes(pool).await?;
    let expected_indexes: BTreeSet<String> =
        EXPECTED_INDEXES.into_iter().map(str::to_owned).collect();
    assert_eq!(indexes, expected_indexes);

    assert_payment_accounts_opening_balance(pool).await?;
    assert_snapshots_as_of_column(pool).await
}

async fn fetch_tables(pool: &PgPool) -> Result<BTreeSet<String>> {
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT table_name::text FROM information_schema.tables \
         WHERE table_schema = 'public' AND table_name <> '_sqlx_migrations'",
    )
    .fetch_all(pool)
    .await?;
    Ok(names.into_iter().collect())
}

async fn fetch_indexes(pool: &PgPool) -> Result<BTreeSet<String>> {
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT indexname::text FROM pg_indexes \
         WHERE schemaname = 'public' AND indexname LIKE 'idx_%'",
    )
    .fetch_all(pool)
    .await?;
    Ok(names.into_iter().collect())
}

async fn assert_payment_accounts_opening_balance(pool: &PgPool) -> Result<()> {
    let row: Option<(String, String, i32, i32)> = sqlx::query_as(
        "SELECT data_type::text, is_nullable::text, \
                numeric_precision::int4, numeric_scale::int4 \
         FROM information_schema.columns \
         WHERE table_schema = 'public' \
           AND table_name = 'payment_accounts' \
           AND column_name = 'opening_balance'",
    )
    .fetch_optional(pool)
    .await?;
    assert_eq!(
        row,
        Some(("numeric".to_owned(), "NO".to_owned(), 19, 4)),
        "payment_accounts.opening_balance must exist as NUMERIC(19,4) NOT NULL"
    );
    Ok(())
}

async fn assert_snapshots_as_of_column(pool: &PgPool) -> Result<()> {
    let row: Option<(String, String)> = sqlx::query_as(
        "SELECT data_type::text, is_nullable::text \
         FROM information_schema.columns \
         WHERE table_schema = 'public' \
           AND table_name = 'account_balance_snapshots' \
           AND column_name = 'as_of'",
    )
    .fetch_optional(pool)
    .await?;
    assert_eq!(
        row,
        Some(("timestamp with time zone".to_owned(), "NO".to_owned())),
        "account_balance_snapshots.as_of must exist as TIMESTAMPTZ NOT NULL"
    );
    Ok(())
}

async fn assert_post_migration_seed_and_role_validation(pool: &PgPool) -> Result<()> {
    assert_eq!(count_unvalidated_role_constraints(pool).await?, 2);
    assert_eq!(normalize_legacy_other_roles(pool).await?, 0);

    validate_role_check_constraints(pool, false).await?;
    assert_eq!(count_unvalidated_role_constraints(pool).await?, 0);
    validate_role_check_constraints(pool, false).await?;
    assert_eq!(count_unvalidated_role_constraints(pool).await?, 0);

    assert_eq!(
        SYSTEM_CATEGORIES.len() as u64,
        EXPECTED_SYSTEM_CATEGORY_COUNT
    );
    assert_eq!(
        seed_system_categories(pool).await?,
        EXPECTED_SYSTEM_CATEGORY_COUNT
    );
    assert_eq!(seed_system_categories(pool).await?, 0);
    assert_eq!(
        count_seeded_system_categories(pool).await?,
        i64::try_from(EXPECTED_SYSTEM_CATEGORY_COUNT)?
    );
    Ok(())
}

async fn count_unvalidated_role_constraints(pool: &PgPool) -> Result<i64> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) \
         FROM pg_constraint c \
         JOIN pg_namespace n ON n.oid = c.connamespace \
         WHERE n.nspname = 'public' \
           AND c.conname::text IN ('family_members_role_check', 'family_invite_tokens_role_check') \
           AND c.convalidated = false",
    )
    .fetch_one(pool)
    .await?;
    Ok(count)
}

async fn count_seeded_system_categories(pool: &PgPool) -> Result<i64> {
    let count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM ledger_categories \
         WHERE family_id IS NULL AND deleted_at IS NULL",
    )
    .fetch_one(pool)
    .await?;
    Ok(count)
}

async fn seed_family_with_owner(pool: &PgPool) -> Result<(Uuid, Uuid)> {
    let family_id = Uuid::new_v4();
    let owner_member_id = Uuid::new_v4();

    sqlx::query("INSERT INTO family_families (id, name, home_currency) VALUES ($1, $2, $3)")
        .bind(family_id)
        .bind("Test Family")
        .bind("USD")
        .execute(pool)
        .await?;

    sqlx::query(
        "INSERT INTO family_members (id, family_id, user_id, display_name, role) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(owner_member_id)
    .bind(family_id)
    .bind(Uuid::new_v4())
    .bind("Alice")
    .bind("owner")
    .execute(pool)
    .await?;

    let default_perms: serde_json::Value =
        sqlx::query_scalar("SELECT permissions FROM family_members WHERE id = $1")
            .bind(owner_member_id)
            .fetch_one(pool)
            .await?;
    assert_eq!(default_perms, serde_json::json!([]));
    Ok((family_id, owner_member_id))
}

async fn assert_member_guest_accepted_and_other_rejected(
    pool: &PgPool,
    family_id: Uuid,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO family_members (id, family_id, user_id, display_name, role) \
         VALUES ($1, $2, $3, $4, 'guest')",
    )
    .bind(Uuid::new_v4())
    .bind(family_id)
    .bind(Uuid::new_v4())
    .bind("Guest Grandma")
    .execute(pool)
    .await?;

    let legacy_other = sqlx::query(
        "INSERT INTO family_members (id, family_id, user_id, display_name, role) \
         VALUES ($1, $2, $3, $4, 'other')",
    )
    .bind(Uuid::new_v4())
    .bind(family_id)
    .bind(Uuid::new_v4())
    .bind("Legacy Other")
    .execute(pool)
    .await;
    assert_check_violation(legacy_other, "family_members with role='other'");
    Ok(())
}

async fn assert_invite_guest_accepted_and_other_rejected(
    pool: &PgPool,
    family_id: Uuid,
    owner_member_id: Uuid,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO family_invite_tokens (id, token_hash, family_id, role, created_by, expires_at) \
         VALUES ($1, $2, $3, 'guest', $4, now() + interval '1 day')",
    )
    .bind(Uuid::new_v4())
    .bind("b".repeat(64))
    .bind(family_id)
    .bind(owner_member_id)
    .execute(pool)
    .await?;

    let legacy_other = sqlx::query(
        "INSERT INTO family_invite_tokens (id, token_hash, family_id, role, created_by, expires_at) \
         VALUES ($1, $2, $3, 'other', $4, now() + interval '1 day')",
    )
    .bind(Uuid::new_v4())
    .bind("c".repeat(64))
    .bind(family_id)
    .bind(owner_member_id)
    .execute(pool)
    .await;
    assert_check_violation(legacy_other, "family_invite_tokens with role='other'");
    Ok(())
}

fn assert_check_violation<T>(res: std::result::Result<T, sqlx::Error>, context: &str) {
    let Err(err) = res else {
        panic!("{context} must violate CHECK constraint");
    };
    let code = err
        .as_database_error()
        .and_then(|db_err| db_err.code())
        .map(|c| c.into_owned());
    assert_eq!(code.as_deref(), Some("23514"), "{context}: {err}");
}

async fn assert_owner_invite_rejected(
    pool: &PgPool,
    family_id: Uuid,
    owner_member_id: Uuid,
) -> Result<()> {
    let res = sqlx::query(
        "INSERT INTO family_invite_tokens (id, token_hash, family_id, role, created_by, expires_at) \
         VALUES ($1, $2, $3, 'owner', $4, now() + interval '1 day')",
    )
    .bind(Uuid::new_v4())
    .bind("a".repeat(64))
    .bind(family_id)
    .bind(owner_member_id)
    .execute(pool)
    .await;
    assert_check_violation(res, "invite token with role='owner'");
    Ok(())
}

async fn assert_orphan_member_rejected(pool: &PgPool) -> Result<()> {
    let res = sqlx::query(
        "INSERT INTO family_members (id, family_id, user_id, display_name, role) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(Uuid::new_v4())
    .bind(Uuid::new_v4())
    .bind(Uuid::new_v4())
    .bind("Orphan")
    .bind("member")
    .execute(pool)
    .await;
    assert!(
        res.is_err(),
        "unknown family_id must violate FOREIGN KEY constraint"
    );
    Ok(())
}

async fn assert_cross_tenant_fk_rejected(
    pool: &PgPool,
    family_a_id: Uuid,
    owner_a_member_id: Uuid,
) -> Result<()> {
    let (family_b_id, _) = seed_family_with_owner(pool).await?;

    let cross_tenant =
        insert_cash_account(pool, Uuid::new_v4(), family_b_id, owner_a_member_id, "EUR").await;
    assert!(
        cross_tenant.is_err(),
        "cross-tenant owner_member_id reference must violate composite FOREIGN KEY"
    );

    let acct_a_id = Uuid::new_v4();
    insert_cash_account(pool, acct_a_id, family_a_id, owner_a_member_id, "USD").await?;

    let default_zero: bool =
        sqlx::query_scalar("SELECT opening_balance = 0 FROM payment_accounts WHERE id = $1")
            .bind(acct_a_id)
            .fetch_one(pool)
            .await?;
    assert!(default_zero, "opening_balance must default to 0");
    Ok(())
}

async fn insert_cash_account(
    pool: &PgPool,
    account_id: Uuid,
    family_id: Uuid,
    owner_member_id: Uuid,
    currency: &str,
) -> std::result::Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO payment_accounts (id, family_id, owner_member_id, name, kind, currency) \
         VALUES ($1, $2, $3, $4, 'cash', $5)",
    )
    .bind(account_id)
    .bind(family_id)
    .bind(owner_member_id)
    .bind("Test Cash Account")
    .bind(currency)
    .execute(pool)
    .await?;
    Ok(())
}

async fn assert_idempotency_key_scoped_per_family(
    pool: &PgPool,
    family_a_id: Uuid,
    owner_a_member_id: Uuid,
) -> Result<()> {
    let shared_key = Uuid::new_v4();
    let (family_c_id, member_c_id) = seed_family_with_owner(pool).await?;

    for (fam_id, rec_by) in [(family_a_id, owner_a_member_id), (family_c_id, member_c_id)] {
        sqlx::query(
            "INSERT INTO ledger_transactions \
             (id, family_id, recorded_by, kind, amount_value, amount_currency, occurred_at, idempotency_key) \
             VALUES ($1, $2, $3, 'expense', 10.00, 'USD', now(), $4)",
        )
        .bind(Uuid::now_v7())
        .bind(fam_id)
        .bind(rec_by)
        .bind(shared_key)
        .execute(pool)
        .await?;
    }

    let dup_same_family = sqlx::query(
        "INSERT INTO ledger_transactions \
         (id, family_id, recorded_by, kind, amount_value, amount_currency, occurred_at, idempotency_key) \
         VALUES ($1, $2, $3, 'expense', 10.00, 'USD', now(), $4)",
    )
    .bind(Uuid::now_v7())
    .bind(family_a_id)
    .bind(owner_a_member_id)
    .bind(shared_key)
    .execute(pool)
    .await;
    assert!(
        dup_same_family.is_err(),
        "duplicate idempotency_key within same family must be rejected"
    );
    Ok(())
}
