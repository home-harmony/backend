//! Offline verification of Aurora DSQL migration invariants across `backend/migrations/`.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use infrastructure::db::migrations::{dsql_migrator, postgres_migrator, validate_dsql_invariants};

const EXPECTED_MIGRATION_COUNT: usize = 48;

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

const EXPECTED_INDEXES: [(usize, &str); 30] = [
    (18, "idx_members_family"),
    (19, "idx_accounts_family"),
    (20, "idx_balance_snapshots_account"),
    (21, "idx_tx_family_time"),
    (22, "idx_tx_account_src"),
    (23, "idx_tx_account_dst"),
    (24, "idx_loan_kinds_family"),
    (25, "idx_loans_family"),
    (26, "idx_loan_payments"),
    (27, "idx_recurring_family"),
    (28, "idx_recurring_due"),
    (29, "idx_recurring_linked_loan"),
    (30, "idx_recurring_records"),
    (31, "idx_goals_family"),
    (32, "idx_goal_contributions"),
    (33, "idx_exchange_rates"),
    (34, "idx_members_user"),
    (35, "idx_invite_tokens_family"),
    (36, "idx_categories_family"),
    (37, "idx_tx_amendment_of"),
    (38, "idx_tx_src_created"),
    (39, "idx_tx_dst_created"),
    (40, "idx_tx_src_deleted"),
    (41, "idx_tx_dst_deleted"),
    (42, "idx_loan_payments_pending_ledger"),
    (43, "idx_loan_payments_pending_reversal"),
    (44, "idx_loans_linked_account"),
    (45, "idx_repayment_plans_family"),
    (46, "idx_recurring_records_pending_ledger"),
    (47, "idx_goal_contributions_pending_ledger"),
];

const BANNED_SQL_TOKENS: [&str; 7] = [
    "SERIAL",
    "BIGSERIAL",
    "TRUNCATE",
    "CREATE TRIGGER",
    "INSERT INTO",
    "UPDATE ",
    "DELETE FROM",
];

#[test]
fn embedded_dsql_migrator_has_ordered_non_transactional_migrations() -> Result<()> {
    let migrator = dsql_migrator();
    assert!(!migrator.locking);
    validate_dsql_invariants(&migrator)?;

    let versions: Vec<i64> = migrator.iter().map(|m| m.version).collect();
    let mut expected: Vec<i64> = (20260616000001..=20260616000034).collect();
    expected.push(20261124000001);
    expected.push(20261124000002);
    expected.extend(20261127000006..=20261127000007);
    expected.extend(20261204000001..=20261204000004);
    expected.extend(20261209000001..=20261209000002);
    expected.extend(20261210000001..=20261210000002);
    expected.push(20261214000001);
    expected.push(20261215000001);
    assert_eq!(versions, expected);
    Ok(())
}

#[test]
fn disk_migration_files_enforce_single_ddl_and_dsql_constraints() -> Result<()> {
    let files = collect_migration_files()?;
    assert_eq!(files.len(), EXPECTED_MIGRATION_COUNT);

    for path in &files {
        assert_file_satisfies_dsql_rules(path)?;
    }
    Ok(())
}

#[test]
fn table_migrations_match_schema_catalog_and_invite_check() {
    let migrator = dsql_migrator();
    let migrations: Vec<_> = migrator.iter().collect();
    assert_eq!(migrations.len(), EXPECTED_MIGRATION_COUNT);

    for (idx, table) in EXPECTED_TABLES.iter().enumerate() {
        let sql = migrations[idx].sql.as_str();
        assert!(
            sql.contains(&format!("CREATE TABLE IF NOT EXISTS {table} ")),
            "migration {} missing expected table `{table}`",
            migrations[idx].version
        );
    }

    let members_sql = migrations[1].sql.as_str();
    assert!(
        members_sql.contains(
            "CONSTRAINT family_members_role_check CHECK (role IN ('owner','member','child','guest'))"
        ),
        "family_members must declare the guest-era role check inline"
    );

    let invite_sql = migrations[2].sql.as_str();
    assert!(
        invite_sql.contains(
            "CONSTRAINT family_invite_tokens_role_check CHECK (role IN ('member','child','guest'))"
        ),
        "family_invite_tokens must reject 'owner' invites"
    );
    assert!(
        invite_sql.contains("token_hash      CHAR(64)      NOT NULL UNIQUE"),
        "family_invite_tokens must store SHA-256 token_hash instead of raw token"
    );
    assert!(
        !invite_sql.contains("token           UUID"),
        "family_invite_tokens must not store raw UUID invite token"
    );

    for idx in [6usize, 9, 12, 16] {
        let sql = migrations[idx].sql.as_str();
        assert!(
            sql.contains("UNIQUE (family_id, idempotency_key)"),
            "migration {} must scope idempotency_key uniqueness to (family_id, idempotency_key)",
            migrations[idx].version
        );
        assert!(
            !sql.contains("idempotency_key             UUID          NOT NULL UNIQUE")
                && !sql.contains("idempotency_key       UUID          NOT NULL UNIQUE")
                && !sql.contains("idempotency_key         UUID          NOT NULL UNIQUE"),
            "migration {} must not declare globally unique idempotency_key",
            migrations[idx].version
        );
    }

    let envelope_sql = migrations[14].sql.as_str();
    assert!(
        envelope_sql
            .contains("family_id           UUID          NOT NULL REFERENCES family_families(id)"),
        "budget_envelopes must include family_id for tenant isolation"
    );
    assert!(
        envelope_sql.contains(
            "FOREIGN KEY (family_id, budget_id) REFERENCES budget_monthly_budgets(family_id, id)"
        ),
        "budget_envelopes must enforce same-tenant composite FK to budget_monthly_budgets"
    );

    let loan_payments_sql = migrations[9].sql.as_str();
    let loans_sql = migrations[8].sql.as_str();
    assert!(
        loans_sql.contains("CONSTRAINT debt_loans_same_currency"),
        "debt_loans must enforce same currency across principal, balance, and monthly_payment"
    );
    for col in [
        "source_account_id",
        "source_amount_value",
        "source_amount_currency",
        "destination_account_id",
        "recorded_by",
        "prev_next_payment_date",
        "reversed_at",
        "reversed_by",
        "reversal_transaction_id",
        "purpose                 VARCHAR(16)   NOT NULL CHECK (purpose IN ('installment','extra'))",
        "prev_payment_due_day    SMALLINT      NOT NULL CHECK (prev_payment_due_day BETWEEN 1 AND 31)",
        "ledger_attempts         SMALLINT      NOT NULL DEFAULT 0 CHECK (ledger_attempts >= 0)",
        "last_republished_at     TIMESTAMPTZ",
        "ledger_failed_at        TIMESTAMPTZ",
    ] {
        assert!(
            loan_payments_sql.contains(col),
            "debt_loan_payments must declare `{col}`"
        );
    }
    for fk in [
        "FOREIGN KEY (family_id, source_account_id) REFERENCES payment_accounts(family_id, id)",
        "FOREIGN KEY (family_id, recorded_by) REFERENCES family_members(family_id, id)",
        "FOREIGN KEY (family_id, reversed_by) REFERENCES family_members(family_id, id)",
        "FOREIGN KEY (family_id, reversal_transaction_id) REFERENCES ledger_transactions(family_id, id)",
    ] {
        assert!(
            loan_payments_sql.contains(fk),
            "debt_loan_payments missing expected composite FK: {fk}"
        );
    }
}

#[test]
fn index_migrations_use_async_and_rewrite_cleanly_for_postgres() {
    let migrator = dsql_migrator();
    let migrations: Vec<_> = migrator.iter().collect();
    assert_eq!(migrations.len(), EXPECTED_MIGRATION_COUNT);

    for (idx, index_name) in EXPECTED_INDEXES {
        let sql = migrations[idx].sql.as_str();
        let upper = sql.to_ascii_uppercase();
        assert!(
            sql.contains(&format!("CREATE INDEX ASYNC IF NOT EXISTS {index_name} ")),
            "migration {} missing expected async index `{index_name}`",
            migrations[idx].version
        );
        assert!(
            !contains_token(&upper, "DESC") && !contains_token(&upper, "ASC"),
            "Aurora DSQL does not support ASC/DESC in index definitions ({index_name})"
        );
    }

    assert!(
        migrations[26]
            .sql
            .as_str()
            .contains("ON debt_loan_payments (family_id, loan_id, paid_date, id)"),
        "idx_loan_payments must keyset-index (family_id, loan_id, paid_date, id)"
    );
    for (idx, columns) in [
        (
            42,
            "(linked_transaction_id, ledger_failed_at, last_republished_at, created_at, id)",
        ),
        (
            43,
            "(reversal_transaction_id, ledger_failed_at, last_republished_at, created_at, id)",
        ),
    ] {
        assert!(
            migrations[idx]
                .sql
                .as_str()
                .contains(&format!("ON debt_loan_payments {columns}")),
            "LN-51 sweep index {idx} must cover {columns}"
        );
    }
    assert!(
        migrations[3]
            .sql
            .as_str()
            .contains("opening_balance     NUMERIC(19,4) NOT NULL DEFAULT 0"),
        "payment_accounts must declare opening_balance in CREATE TABLE"
    );
    assert!(
        migrations
            .iter()
            .all(|m| !m.sql.as_str().contains("ALTER TABLE")),
        "fresh baseline: schema changes belong in CREATE TABLE, not ALTER TABLE migrations"
    );

    let pg_migrator = postgres_migrator();
    assert_eq!(
        pg_migrator
            .iter()
            .map(|m| m.version)
            .collect::<BTreeSet<_>>()
            .len(),
        EXPECTED_MIGRATION_COUNT
    );
    for migration in pg_migrator.iter() {
        let sql = migration.sql.as_str();
        assert!(
            migration.no_tx
                && !sql.contains("CREATE INDEX ASYNC")
                && !sql.contains("ALTER TABLE ASYNC")
        );
    }
}

fn assert_file_satisfies_dsql_rules(path: &Path) -> Result<()> {
    let content =
        fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let first_line = content.lines().next().unwrap_or("");
    if first_line.trim() != "-- no-transaction" {
        bail!(
            "missing `-- no-transaction` on line 1 of {}",
            path.display()
        );
    }

    let statements = split_ddl_statements(&content);
    if statements.len() != 1 {
        bail!("expected exactly 1 DDL statement in {}", path.display());
    }

    let upper = statements[0].to_ascii_uppercase();
    for banned in BANNED_SQL_TOKENS {
        if contains_token(&upper, banned) {
            bail!("banned token `{banned}` found in {}", path.display());
        }
    }
    Ok(())
}

fn collect_migration_files() -> Result<Vec<PathBuf>> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .context("infrastructure crate must have backend parent directory")?
        .join("migrations");

    let mut files = Vec::new();
    for entry in fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) == Some("sql") {
            files.push(path);
        }
    }
    files.sort();
    if files.is_empty() {
        bail!("no .sql files found in {}", dir.display());
    }
    Ok(files)
}

fn split_ddl_statements(sql: &str) -> Vec<String> {
    let stripped: String = sql
        .lines()
        .map(strip_line_comment)
        .collect::<Vec<_>>()
        .join("\n");

    stripped
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

fn strip_line_comment(line: &str) -> &str {
    match line.split_once("--") {
        Some((before, _)) => before,
        None => line,
    }
}

fn contains_token(haystack_upper: &str, token: &str) -> bool {
    if token.contains(' ') || token.ends_with(' ') {
        return haystack_upper.contains(token);
    }
    haystack_upper
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|word| word == token)
}
