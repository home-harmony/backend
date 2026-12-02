//! Aurora DSQL persistence adapters for [`AccountBalanceReader`],
//! [`AccountLedgerDeltaReader`], [`AccountSnapshotRepository`], and [`SnapshotMaintenanceReader`].

use std::collections::BTreeSet;

use aurora_dsql_sqlx_connector::{OCCRetryConfig, retry_on_occ};
use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, types::Decimal};
use uuid::Uuid;

use domain::{
    entities::{
        AccountBalanceSnapshot, AccountBalanceSnapshotParams, PaymentAccount, WATERMARK_LAG,
    },
    errors::DomainError,
    events::DomainEvent,
    ports::{
        AccountBalanceReader, AccountLedgerDeltaReader, AccountSnapshotRepository,
        ActiveAccountTarget, BalanceInputs, LedgerMovement, RebuildScope,
        SnapshotMaintenanceReader, StaleSnapshotAccount,
    },
    value_objects::{
        AccountId, CurrencyCode, FamilyId, PositiveMoney, SignedMoney, SnapshotId, YearMonth,
    },
};

use super::payment_account_repository::{PaymentAccountRow, reconstitute_account};

const MAX_LIST_FETCH_LIMIT: u32 = 51;

const MOVEMENTS_BASE_SQL: &str = "\
    SELECT occurred_at, created_at, deleted_at, source_account_id, destination_account_id, \
           amount_value, amount_currency, destination_amount_value, destination_amount_currency \
    FROM ledger_transactions \
    WHERE family_id = ";

const SELECT_VISIBLE_MOVEMENTS_SQL: &str = "\
    SELECT occurred_at, created_at, deleted_at, source_account_id, destination_account_id, \
           amount_value, amount_currency, destination_amount_value, destination_amount_currency \
    FROM ledger_transactions \
    WHERE family_id = $1 \
      AND (source_account_id = $2 OR destination_account_id = $2) \
      AND occurred_at <= $3 \
      AND created_at <= $4 \
      AND (deleted_at IS NULL OR deleted_at > $4) \
    ORDER BY occurred_at ASC, id ASC";

const SELECT_BALANCE_MOVEMENTS_SQL: &str = "\
    SELECT occurred_at, created_at, deleted_at, source_account_id, destination_account_id, \
           amount_value, amount_currency, destination_amount_value, destination_amount_currency \
    FROM ledger_transactions \
    WHERE family_id = $1 AND deleted_at IS NULL AND occurred_at > $3 \
      AND (source_account_id = $2 OR destination_account_id = $2) \
    UNION ALL \
    SELECT occurred_at, created_at, deleted_at, source_account_id, destination_account_id, \
           amount_value, amount_currency, destination_amount_value, destination_amount_currency \
    FROM ledger_transactions \
    WHERE family_id = $1 AND deleted_at IS NULL AND occurred_at <= $3 AND created_at > $4 \
      AND (source_account_id = $2 OR destination_account_id = $2) \
    UNION ALL \
    SELECT occurred_at, created_at, deleted_at, source_account_id, destination_account_id, \
           amount_value, amount_currency, destination_amount_value, destination_amount_currency \
    FROM ledger_transactions \
    WHERE family_id = $1 AND occurred_at <= $3 AND created_at <= $4 AND deleted_at > $4 \
      AND (source_account_id = $2 OR destination_account_id = $2) \
    ORDER BY occurred_at ASC";

const SELECT_LATEST_SNAPSHOT_SQL: &str = "\
    SELECT id, account_id, family_id, year_month, closing_balance, currency, as_of, computed_at \
    FROM account_balance_snapshots \
    WHERE family_id = $1 AND account_id = $2 \
    ORDER BY year_month DESC \
    LIMIT 1";

const SELECT_LATEST_BEFORE_SQL: &str = "\
    SELECT id, account_id, family_id, year_month, closing_balance, currency, as_of, computed_at \
    FROM account_balance_snapshots \
    WHERE family_id = $1 AND account_id = $2 AND year_month < $3 \
    ORDER BY year_month DESC \
    LIMIT 1";

const LIST_SNAPSHOTS_BASE_SQL: &str = "\
    SELECT id, account_id, family_id, year_month, closing_balance, currency, as_of, computed_at \
    FROM account_balance_snapshots \
    WHERE family_id = ";

const UPSERT_SNAPSHOT_SQL: &str = "\
    INSERT INTO account_balance_snapshots \
        (id, account_id, family_id, year_month, closing_balance, currency, as_of, computed_at) \
    VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
    ON CONFLICT (account_id, year_month) DO UPDATE \
    SET closing_balance = EXCLUDED.closing_balance, \
        currency = EXCLUDED.currency, \
        as_of = EXCLUDED.as_of, \
        computed_at = EXCLUDED.computed_at \
    WHERE account_balance_snapshots.family_id = EXCLUDED.family_id \
    RETURNING id, account_id, family_id, year_month, closing_balance, currency, as_of, computed_at";

const SELECT_ACCOUNT_FOR_REBUILD_SQL: &str = "\
    SELECT id, family_id, owner_member_id, name, kind, currency, opening_balance, \
           credit_limit, last_four, bank_name, color, included_in_budget, \
           created_at, deleted_at \
    FROM payment_accounts \
    WHERE family_id = $1 AND id = $2";

const SELECT_SNAPSHOT_MONTHS_SQL: &str = "\
    SELECT year_month FROM account_balance_snapshots \
    WHERE family_id = $1 AND account_id = $2 \
    ORDER BY year_month ASC";

const SELECT_LATEST_SNAPSHOT_PER_ACCOUNT_SQL: &str = "\
    SELECT s.family_id, s.account_id, s.year_month, s.as_of \
    FROM account_balance_snapshots s \
    JOIN family_families f ON f.id = s.family_id AND f.deleted_at IS NULL \
    JOIN payment_accounts a ON a.family_id = s.family_id AND a.id = s.account_id AND a.deleted_at IS NULL \
    WHERE NOT EXISTS ( \
        SELECT 1 FROM account_balance_snapshots s2 \
        WHERE s2.family_id = s.family_id \
          AND s2.account_id = s.account_id \
          AND s2.year_month > s.year_month \
    )";

const SELECT_MIN_STALE_OCCURRED_AT_SQL: &str = "\
    SELECT MIN(occurred_at) FROM ( \
        SELECT occurred_at FROM ledger_transactions \
        WHERE family_id = $1 AND deleted_at IS NULL AND occurred_at <= $3 AND created_at > $4 \
          AND (source_account_id = $2 OR destination_account_id = $2) \
        UNION ALL \
        SELECT occurred_at FROM ledger_transactions \
        WHERE family_id = $1 AND occurred_at <= $3 AND created_at <= $4 AND deleted_at > $4 \
          AND (source_account_id = $2 OR destination_account_id = $2) \
    ) stale";

const SELECT_ACTIVE_ACCOUNTS_FOR_CLOSE_SQL: &str = "\
    SELECT a.family_id, a.id AS account_id \
    FROM payment_accounts a \
    JOIN family_families f ON f.id = a.family_id \
    WHERE a.deleted_at IS NULL AND f.deleted_at IS NULL \
    ORDER BY a.family_id, a.id";

/// Aurora DSQL single-transaction implementation of [`AccountBalanceReader`] (`R10`).
#[derive(Debug, Clone)]
pub struct DsqlAccountBalanceReader {
    pool: PgPool,
}

/// Aurora DSQL read-only implementation of [`AccountLedgerDeltaReader`].
#[derive(Debug, Clone)]
pub struct DsqlAccountLedgerDeltaReader {
    pool: PgPool,
}

/// Aurora DSQL implementation of [`AccountSnapshotRepository`] and [`SnapshotMaintenanceReader`].
#[derive(Debug, Clone)]
pub struct DsqlAccountSnapshotRepository {
    pool: PgPool,
    occ_config: OCCRetryConfig,
}

#[derive(sqlx::FromRow)]
struct LedgerMovementRow {
    occurred_at: DateTime<Utc>,
    created_at: DateTime<Utc>,
    deleted_at: Option<DateTime<Utc>>,
    source_account_id: Option<Uuid>,
    destination_account_id: Option<Uuid>,
    amount_value: Decimal,
    amount_currency: String,
    destination_amount_value: Option<Decimal>,
    destination_amount_currency: Option<String>,
}

#[derive(sqlx::FromRow)]
struct SnapshotRow {
    id: Uuid,
    account_id: Uuid,
    family_id: Uuid,
    year_month: String,
    closing_balance: Decimal,
    currency: String,
    as_of: DateTime<Utc>,
    computed_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct LatestSnapshotMetaRow {
    family_id: Uuid,
    account_id: Uuid,
    year_month: String,
    as_of: DateTime<Utc>,
}

enum TxFailure {
    Db(sqlx::Error),
    Domain(DomainError),
}

impl DsqlAccountBalanceReader {
    /// Creates a single-transaction balance input reader backed by `pool`.
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

impl DsqlAccountLedgerDeltaReader {
    /// Creates a read-only ledger delta reader backed by `pool`.
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

impl DsqlAccountSnapshotRepository {
    /// Creates a repository using default Aurora DSQL OCC retry configuration.
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            occ_config: OCCRetryConfig::default(),
        }
    }

    /// Creates a repository with an explicit Aurora DSQL OCC retry configuration.
    #[must_use]
    pub fn with_occ_config(pool: PgPool, occ_config: OCCRetryConfig) -> Self {
        Self { pool, occ_config }
    }
}

impl From<sqlx::Error> for TxFailure {
    fn from(err: sqlx::Error) -> Self {
        Self::Db(err)
    }
}

impl From<DomainError> for TxFailure {
    fn from(err: DomainError) -> Self {
        Self::Domain(err)
    }
}

impl AccountBalanceReader for DsqlAccountBalanceReader {
    async fn read_balance_inputs(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
    ) -> Result<BalanceInputs, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only balance inputs tx", err))?;

        let snap_row = sqlx::query_as::<_, SnapshotRow>(SELECT_LATEST_SNAPSHOT_SQL)
            .bind(family_id.into_inner())
            .bind(account_id.into_inner())
            .fetch_optional(&mut *tx)
            .await
            .map_err(|err| internal_err("Failed to query latest snapshot for balance", err))?;
        let latest_snapshot = snap_row.map(reconstitute_snapshot).transpose()?;

        let movement_rows =
            fetch_balance_movement_rows(&mut tx, family_id, account_id, latest_snapshot.as_ref())
                .await
                .map_err(|err| internal_err("Failed to query movements for balance", err))?;

        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit read-only balance inputs tx", err))?;

        let movements = movement_rows
            .into_iter()
            .map(reconstitute_movement)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(BalanceInputs {
            latest_snapshot,
            movements,
        })
    }
}

impl AccountLedgerDeltaReader for DsqlAccountLedgerDeltaReader {
    async fn list_active_movements_after(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
        after_exclusive: Option<DateTime<Utc>>,
        through_inclusive: Option<DateTime<Utc>>,
    ) -> Result<Vec<LedgerMovement>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only ledger movements tx", err))?;

        let mut qb =
            build_movements_query(family_id, account_id, after_exclusive, through_inclusive);
        let rows = qb
            .build_query_as::<LedgerMovementRow>()
            .fetch_all(&mut *tx)
            .await
            .map_err(|err| internal_err("Failed to query ledger_transactions movements", err))?;

        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit read-only ledger movements tx", err))?;

        rows.into_iter().map(reconstitute_movement).collect()
    }

    async fn list_movements_visible_at(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
        through_inclusive: DateTime<Utc>,
        as_of: DateTime<Utc>,
    ) -> Result<Vec<LedgerMovement>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only visible movements tx", err))?;

        let rows =
            fetch_visible_movements(&mut tx, family_id, account_id, through_inclusive, as_of)
                .await
                .map_err(|err| internal_err("Failed to query visible ledger movements", err))?;

        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit read-only visible movements tx", err))?;

        rows.into_iter().map(reconstitute_movement).collect()
    }
}

impl AccountSnapshotRepository for DsqlAccountSnapshotRepository {
    async fn find_latest(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
    ) -> Result<Option<AccountBalanceSnapshot>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only latest snapshot tx", err))?;

        let row = sqlx::query_as::<_, SnapshotRow>(SELECT_LATEST_SNAPSHOT_SQL)
            .bind(family_id.into_inner())
            .bind(account_id.into_inner())
            .fetch_optional(&mut *tx)
            .await
            .map_err(|err| internal_err("Failed to query latest account balance snapshot", err))?;

        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit read-only latest snapshot tx", err))?;

        row.map(reconstitute_snapshot).transpose()
    }

    async fn find_latest_before(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
        before_month: YearMonth,
    ) -> Result<Option<AccountBalanceSnapshot>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only prior snapshot tx", err))?;

        let row = sqlx::query_as::<_, SnapshotRow>(SELECT_LATEST_BEFORE_SQL)
            .bind(family_id.into_inner())
            .bind(account_id.into_inner())
            .bind(before_month.as_str())
            .fetch_optional(&mut *tx)
            .await
            .map_err(|err| internal_err("Failed to query prior account balance snapshot", err))?;

        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit read-only prior snapshot tx", err))?;

        row.map(reconstitute_snapshot).transpose()
    }

    async fn list_for_account(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
        before_month: Option<YearMonth>,
        fetch_limit: u32,
    ) -> Result<Vec<AccountBalanceSnapshot>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only snapshots list tx", err))?;

        let mut qb = build_list_snapshots_query(family_id, account_id, before_month, fetch_limit);
        let rows = qb
            .build_query_as::<SnapshotRow>()
            .fetch_all(&mut *tx)
            .await
            .map_err(|err| internal_err("Failed to list account_balance_snapshots rows", err))?;

        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit read-only snapshots list tx", err))?;

        rows.into_iter().map(reconstitute_snapshot).collect()
    }

    async fn upsert(
        &self,
        snapshot: &AccountBalanceSnapshot,
    ) -> Result<AccountBalanceSnapshot, DomainError> {
        retry_on_occ(&self.occ_config, || attempt_upsert(&self.pool, snapshot))
            .await
            .map_err(|err| internal_err("Failed to upsert AccountBalanceSnapshot", err))?
    }

    async fn rebuild_forward<F>(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
        from_month: YearMonth,
        scope: RebuildScope,
        now: DateTime<Utc>,
        build: F,
    ) -> Result<Vec<AccountBalanceSnapshot>, DomainError>
    where
        F: Fn(
                &PaymentAccount,
                YearMonth,
                YearMonth,
                &[LedgerMovement],
                DateTime<Utc>,
                DateTime<Utc>,
            ) -> Result<(Vec<AccountBalanceSnapshot>, Vec<DomainEvent>), DomainError>
            + Send
            + Sync,
    {
        retry_on_occ(&self.occ_config, || {
            attempt_rebuild_forward(
                &self.pool, family_id, account_id, from_month, scope, now, &build,
            )
        })
        .await
        .map_err(|err| internal_err("Failed to rebuild AccountBalanceSnapshots forward", err))?
    }
}

impl SnapshotMaintenanceReader for DsqlAccountSnapshotRepository {
    async fn find_stale_snapshot_accounts(&self) -> Result<Vec<StaleSnapshotAccount>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only stale snapshot scan tx", err))?;

        let latest_rows =
            sqlx::query_as::<_, LatestSnapshotMetaRow>(SELECT_LATEST_SNAPSHOT_PER_ACCOUNT_SQL)
                .fetch_all(&mut *tx)
                .await
                .map_err(|err| internal_err("Failed to list latest snapshots per account", err))?;

        let mut stale = Vec::new();
        for row in latest_rows {
            if let Some(item) = find_stale_for_latest_row(&mut tx, row).await? {
                stale.push(item);
            }
        }

        tx.commit().await.map_err(|err| {
            internal_err("Failed to commit read-only stale snapshot scan tx", err)
        })?;
        Ok(stale)
    }

    async fn list_active_accounts_for_close(
        &self,
    ) -> Result<Vec<ActiveAccountTarget>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| {
                internal_err("Failed to begin read-only active accounts close tx", err)
            })?;

        let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(SELECT_ACTIVE_ACCOUNTS_FOR_CLOSE_SQL)
            .fetch_all(&mut *tx)
            .await
            .map_err(|err| internal_err("Failed to list active accounts for close", err))?;

        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit active accounts close tx", err))?;

        Ok(rows
            .into_iter()
            .map(|(family_id, account_id)| ActiveAccountTarget {
                family_id: FamilyId::from_uuid(family_id),
                account_id: AccountId::from_uuid(account_id),
            })
            .collect())
    }
}

async fn fetch_balance_movement_rows(
    conn: &mut PgConnection,
    family_id: FamilyId,
    account_id: AccountId,
    latest_snapshot: Option<&AccountBalanceSnapshot>,
) -> Result<Vec<LedgerMovementRow>, sqlx::Error> {
    let Some(snap) = latest_snapshot else {
        return build_movements_query(family_id, account_id, None, None)
            .build_query_as::<LedgerMovementRow>()
            .fetch_all(conn)
            .await;
    };
    let cutoff = snap.year_month().end_of_month_utc();
    let as_of = snap.as_of();
    sqlx::query_as::<_, LedgerMovementRow>(SELECT_BALANCE_MOVEMENTS_SQL)
        .bind(family_id.into_inner())
        .bind(account_id.into_inner())
        .bind(cutoff)
        .bind(as_of)
        .fetch_all(conn)
        .await
}

async fn fetch_visible_movements(
    conn: &mut PgConnection,
    family_id: FamilyId,
    account_id: AccountId,
    through_inclusive: DateTime<Utc>,
    as_of: DateTime<Utc>,
) -> Result<Vec<LedgerMovementRow>, sqlx::Error> {
    sqlx::query_as::<_, LedgerMovementRow>(SELECT_VISIBLE_MOVEMENTS_SQL)
        .bind(family_id.into_inner())
        .bind(account_id.into_inner())
        .bind(through_inclusive)
        .bind(as_of)
        .fetch_all(conn)
        .await
}

async fn find_stale_for_latest_row(
    conn: &mut PgConnection,
    row: LatestSnapshotMetaRow,
) -> Result<Option<StaleSnapshotAccount>, DomainError> {
    let ym = YearMonth::try_new(row.year_month.trim())
        .map_err(|err| internal_err("Invalid persisted snapshot year_month", err))?;
    let earliest: Option<DateTime<Utc>> = sqlx::query_scalar(SELECT_MIN_STALE_OCCURRED_AT_SQL)
        .bind(row.family_id)
        .bind(row.account_id)
        .bind(ym.end_of_month_utc())
        .bind(row.as_of)
        .fetch_one(conn)
        .await
        .map_err(|err| internal_err("Failed to query stale snapshot movements", err))?;

    Ok(earliest.map(|occurred_at| StaleSnapshotAccount {
        family_id: FamilyId::from_uuid(row.family_id),
        account_id: AccountId::from_uuid(row.account_id),
        earliest_affected_occurred_at: occurred_at,
    }))
}

fn build_movements_query(
    family_id: FamilyId,
    account_id: AccountId,
    after_exclusive: Option<DateTime<Utc>>,
    through_inclusive: Option<DateTime<Utc>>,
) -> QueryBuilder<Postgres> {
    let mut qb = QueryBuilder::<Postgres>::new(MOVEMENTS_BASE_SQL);
    let raw_account = account_id.into_inner();
    qb.push_bind(family_id.into_inner())
        .push(" AND deleted_at IS NULL AND (source_account_id = ")
        .push_bind(raw_account)
        .push(" OR destination_account_id = ")
        .push_bind(raw_account)
        .push(")");

    if let Some(after) = after_exclusive {
        qb.push(" AND occurred_at > ").push_bind(after);
    }
    if let Some(through) = through_inclusive {
        qb.push(" AND occurred_at <= ").push_bind(through);
    }

    qb.push(" ORDER BY occurred_at ASC, id ASC");
    qb
}

fn build_list_snapshots_query(
    family_id: FamilyId,
    account_id: AccountId,
    before_month: Option<YearMonth>,
    fetch_limit: u32,
) -> QueryBuilder<Postgres> {
    let mut qb = QueryBuilder::<Postgres>::new(LIST_SNAPSHOTS_BASE_SQL);
    qb.push_bind(family_id.into_inner())
        .push(" AND account_id = ")
        .push_bind(account_id.into_inner());

    if let Some(cursor_month) = before_month {
        qb.push(" AND year_month < ")
            .push_bind(cursor_month.as_str());
    }

    let limit = i64::from(fetch_limit.clamp(1, MAX_LIST_FETCH_LIMIT));
    qb.push(" ORDER BY year_month DESC LIMIT ").push_bind(limit);
    qb
}

async fn attempt_upsert(
    pool: &PgPool,
    snapshot: &AccountBalanceSnapshot,
) -> Result<Result<AccountBalanceSnapshot, DomainError>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let Some(row) = execute_upsert(&mut tx, snapshot).await? else {
        tx.rollback().await?;
        return Ok(Err(DomainError::Internal {
            message: "Snapshot upsert rejected by tenant conflict guard".to_owned(),
        }));
    };
    tx.commit().await?;
    Ok(reconstitute_snapshot(row))
}

async fn attempt_rebuild_forward<F>(
    pool: &PgPool,
    family_id: FamilyId,
    account_id: AccountId,
    from_month: YearMonth,
    scope: RebuildScope,
    now: DateTime<Utc>,
    build: &F,
) -> Result<Result<Vec<AccountBalanceSnapshot>, DomainError>, sqlx::Error>
where
    F: Fn(
        &PaymentAccount,
        YearMonth,
        YearMonth,
        &[LedgerMovement],
        DateTime<Utc>,
        DateTime<Utc>,
    ) -> Result<(Vec<AccountBalanceSnapshot>, Vec<DomainEvent>), DomainError>,
{
    let mut tx = pool.begin().await?;
    let result = run_rebuild_forward(
        &mut tx, family_id, account_id, from_month, scope, now, build,
    )
    .await;
    match result {
        Ok(snaps) => {
            tx.commit().await?;
            Ok(Ok(snaps))
        }
        Err(TxFailure::Domain(err)) => {
            tx.rollback().await?;
            Ok(Err(err))
        }
        Err(TxFailure::Db(err)) => Err(err),
    }
}

async fn run_rebuild_forward<F>(
    conn: &mut PgConnection,
    family_id: FamilyId,
    account_id: AccountId,
    from_month: YearMonth,
    scope: RebuildScope,
    now: DateTime<Utc>,
    build: &F,
) -> Result<Vec<AccountBalanceSnapshot>, TxFailure>
where
    F: Fn(
        &PaymentAccount,
        YearMonth,
        YearMonth,
        &[LedgerMovement],
        DateTime<Utc>,
        DateTime<Utc>,
    ) -> Result<(Vec<AccountBalanceSnapshot>, Vec<DomainEvent>), DomainError>,
{
    let account = load_account_for_rebuild(conn, family_id, account_id).await?;
    let existing = load_existing_snapshot_months(conn, family_id, account_id).await?;
    let target_months = resolve_target_months(&existing, from_month, scope);
    let (Some(&first_month), Some(&last_month)) = (target_months.first(), target_months.last())
    else {
        return Ok(Vec::new());
    };
    let as_of = now - WATERMARK_LAG;
    let movement_rows = fetch_visible_movements(
        conn,
        family_id,
        account_id,
        last_month.end_of_month_utc(),
        as_of,
    )
    .await?;
    let movements: Vec<LedgerMovement> = movement_rows
        .into_iter()
        .map(reconstitute_movement)
        .collect::<Result<_, _>>()?;

    let (computed, _) = build(&account, first_month, last_month, &movements, as_of, now)?;
    persist_target_snapshots(conn, computed, &target_months).await
}

async fn load_account_for_rebuild(
    conn: &mut PgConnection,
    family_id: FamilyId,
    account_id: AccountId,
) -> Result<PaymentAccount, TxFailure> {
    let row = sqlx::query_as::<_, PaymentAccountRow>(SELECT_ACCOUNT_FOR_REBUILD_SQL)
        .bind(family_id.into_inner())
        .bind(account_id.into_inner())
        .fetch_optional(conn)
        .await?
        .ok_or(DomainError::AccountNotFound { account_id })?;
    Ok(reconstitute_account(row)?)
}

async fn load_existing_snapshot_months(
    conn: &mut PgConnection,
    family_id: FamilyId,
    account_id: AccountId,
) -> Result<BTreeSet<YearMonth>, TxFailure> {
    let raw_months: Vec<String> = sqlx::query_scalar(SELECT_SNAPSHOT_MONTHS_SQL)
        .bind(family_id.into_inner())
        .bind(account_id.into_inner())
        .fetch_all(conn)
        .await?;
    raw_months
        .into_iter()
        .map(|raw| {
            YearMonth::try_new(raw.trim()).map_err(|err| {
                TxFailure::Domain(internal_err("Invalid persisted snapshot year_month", err))
            })
        })
        .collect()
}

fn resolve_target_months(
    existing: &BTreeSet<YearMonth>,
    from_month: YearMonth,
    scope: RebuildScope,
) -> BTreeSet<YearMonth> {
    let mut targets: BTreeSet<YearMonth> = existing
        .iter()
        .copied()
        .filter(|&month| month >= from_month)
        .collect();
    if scope == RebuildScope::CloseMonth {
        targets.insert(from_month);
    }
    targets
}

async fn persist_target_snapshots(
    conn: &mut PgConnection,
    computed: Vec<AccountBalanceSnapshot>,
    target_months: &BTreeSet<YearMonth>,
) -> Result<Vec<AccountBalanceSnapshot>, TxFailure> {
    let mut persisted = Vec::new();
    for snapshot in computed {
        if !target_months.contains(&snapshot.year_month()) {
            continue;
        }
        let row = execute_upsert(conn, &snapshot).await?.ok_or_else(|| {
            TxFailure::Domain(DomainError::Internal {
                message: "Snapshot upsert rejected by tenant conflict guard".to_owned(),
            })
        })?;
        persisted.push(reconstitute_snapshot(row)?);
    }
    Ok(persisted)
}

async fn execute_upsert(
    conn: &mut PgConnection,
    snapshot: &AccountBalanceSnapshot,
) -> Result<Option<SnapshotRow>, sqlx::Error> {
    sqlx::query_as::<_, SnapshotRow>(UPSERT_SNAPSHOT_SQL)
        .bind(snapshot.id().into_inner())
        .bind(snapshot.account_id().into_inner())
        .bind(snapshot.family_id().into_inner())
        .bind(snapshot.year_month().as_str())
        .bind(snapshot.closing_balance().amount())
        .bind(snapshot.closing_balance().currency().as_str())
        .bind(snapshot.as_of())
        .bind(snapshot.computed_at())
        .fetch_optional(conn)
        .await
}

fn reconstitute_movement(row: LedgerMovementRow) -> Result<LedgerMovement, DomainError> {
    let currency = CurrencyCode::try_new(row.amount_currency.trim())
        .map_err(|err| internal_err("Invalid persisted movement amount_currency", err))?;
    let amount = PositiveMoney::new(row.amount_value, currency)
        .map_err(|err| internal_err("Invalid persisted movement amount_value", err))?;
    let destination_amount = parse_optional_destination_amount(
        row.destination_amount_value,
        row.destination_amount_currency,
    )?;

    Ok(LedgerMovement {
        occurred_at: row.occurred_at,
        created_at: row.created_at,
        deleted_at: row.deleted_at,
        source_account_id: row.source_account_id.map(AccountId::from_uuid),
        destination_account_id: row.destination_account_id.map(AccountId::from_uuid),
        amount,
        destination_amount,
    })
}

fn parse_optional_destination_amount(
    value: Option<Decimal>,
    currency: Option<String>,
) -> Result<Option<PositiveMoney>, DomainError> {
    match (value, currency) {
        (Some(amount), Some(raw_currency)) => {
            let code = CurrencyCode::try_new(raw_currency.trim()).map_err(|err| {
                internal_err("Invalid persisted destination_amount_currency", err)
            })?;
            let money = PositiveMoney::new(amount, code)
                .map_err(|err| internal_err("Invalid persisted destination_amount_value", err))?;
            Ok(Some(money))
        }
        (None, None) => Ok(None),
        _ => Err(DomainError::Internal {
            message: "Corrupt persisted destination_amount columns on ledger_transactions"
                .to_owned(),
        }),
    }
}

fn reconstitute_snapshot(row: SnapshotRow) -> Result<AccountBalanceSnapshot, DomainError> {
    let year_month = YearMonth::try_new(row.year_month.trim())
        .map_err(|err| internal_err("Invalid persisted snapshot year_month", err))?;
    let currency = CurrencyCode::try_new(row.currency.trim())
        .map_err(|err| internal_err("Invalid persisted snapshot currency", err))?;
    let closing_balance = SignedMoney::new(row.closing_balance, currency);

    Ok(AccountBalanceSnapshot::reconstitute(
        AccountBalanceSnapshotParams {
            id: SnapshotId::from_uuid(row.id),
            account_id: AccountId::from_uuid(row.account_id),
            family_id: FamilyId::from_uuid(row.family_id),
            year_month,
            closing_balance,
            as_of: row.as_of,
            computed_at: row.computed_at,
        },
    ))
}

fn internal_err(context: &'static str, err: impl std::fmt::Display) -> DomainError {
    DomainError::Internal {
        message: format!("{context}: {err}"),
    }
}

#[cfg(test)]
mod tests {
    use chrono::SubsecRound;

    use super::*;

    fn valid_movement_row() -> LedgerMovementRow {
        let now = Utc::now().trunc_subsecs(6);
        LedgerMovementRow {
            occurred_at: now,
            created_at: now,
            deleted_at: None,
            source_account_id: Some(Uuid::new_v4()),
            destination_account_id: Some(Uuid::new_v4()),
            amount_value: Decimal::new(380000, 2),
            amount_currency: "MDL  ".to_owned(),
            destination_amount_value: Some(Decimal::new(20000, 2)),
            destination_amount_currency: Some("EUR ".to_owned()),
        }
    }

    fn valid_snapshot_row() -> SnapshotRow {
        let now = Utc::now().trunc_subsecs(6);
        SnapshotRow {
            id: Uuid::now_v7(),
            account_id: Uuid::new_v4(),
            family_id: Uuid::new_v4(),
            year_month: "2026-10  ".to_owned(),
            closing_balance: Decimal::new(-45025, 2),
            currency: "USD  ".to_owned(),
            as_of: now - WATERMARK_LAG,
            computed_at: now,
        }
    }

    #[test]
    fn reconstitute_movement_trims_char3_currencies_and_rejects_corrupt_rows() {
        let row = valid_movement_row();
        let movement = reconstitute_movement(row).expect("valid movement row");
        assert_eq!(movement.amount.currency().as_str(), "MDL");
        assert_eq!(movement.amount.amount(), Decimal::new(380000, 2));
        assert_eq!(
            movement
                .destination_amount
                .as_ref()
                .map(|m| m.currency().as_str()),
            Some("EUR")
        );
        assert_eq!(
            movement
                .destination_amount
                .as_ref()
                .map(PositiveMoney::amount),
            Some(Decimal::new(20000, 2))
        );

        let mut half_null = valid_movement_row();
        half_null.destination_amount_currency = None;
        assert!(matches!(
            reconstitute_movement(half_null),
            Err(DomainError::Internal { .. })
        ));

        let mut non_positive = valid_movement_row();
        non_positive.amount_value = Decimal::ZERO;
        assert!(matches!(
            reconstitute_movement(non_positive),
            Err(DomainError::Internal { .. })
        ));
    }

    #[test]
    fn reconstitute_snapshot_trims_char7_year_month_and_char3_currency() {
        let row = valid_snapshot_row();
        let expected_id = SnapshotId::from_uuid(row.id);
        let expected_as_of = row.as_of;
        let snap = reconstitute_snapshot(row).expect("valid snapshot row");

        assert_eq!(snap.id(), expected_id);
        assert_eq!(snap.id().as_uuid().get_version_num(), 7);
        assert_eq!(snap.year_month().as_str(), "2026-10");
        assert_eq!(snap.closing_balance().amount(), Decimal::new(-45025, 2));
        assert_eq!(snap.closing_balance().currency().as_str(), "USD");
        assert_eq!(snap.as_of(), expected_as_of);

        let mut bad_ym = valid_snapshot_row();
        bad_ym.year_month = "2026-13".to_owned();
        assert!(matches!(
            reconstitute_snapshot(bad_ym),
            Err(DomainError::Internal { .. })
        ));

        let mut bad_cur = valid_snapshot_row();
        bad_cur.currency = "US".to_owned();
        assert!(matches!(
            reconstitute_snapshot(bad_cur),
            Err(DomainError::Internal { .. })
        ));
    }

    #[test]
    fn resolve_target_months_clamps_existing_only_and_inserts_for_close_month() {
        let aug = YearMonth::from_ym(2026, 8).unwrap();
        let sep = YearMonth::from_ym(2026, 9).unwrap();
        let oct = YearMonth::from_ym(2026, 10).unwrap();
        let nov = YearMonth::from_ym(2026, 11).unwrap();
        let existing = BTreeSet::from([sep, oct]);

        assert_eq!(
            resolve_target_months(&existing, aug, RebuildScope::ExistingOnly),
            BTreeSet::from([sep, oct])
        );
        assert_eq!(
            resolve_target_months(&existing, nov, RebuildScope::ExistingOnly),
            BTreeSet::new()
        );
        assert_eq!(
            resolve_target_months(&existing, nov, RebuildScope::CloseMonth),
            BTreeSet::from([nov])
        );
        assert_eq!(
            resolve_target_months(&existing, sep, RebuildScope::CloseMonth),
            BTreeSet::from([sep, oct])
        );
    }

    #[test]
    fn build_movements_query_is_parameterized_bounded_and_never_uses_offset() {
        let now = Utc::now().trunc_subsecs(6);
        let bounded = build_movements_query(
            FamilyId::new_v4(),
            AccountId::new_v4(),
            Some(now),
            Some(now),
        );
        let sql_str = bounded.sql();
        let sql = sql_str.as_str();
        assert!(!sql.contains("OFFSET"));
        assert!(sql.contains("WHERE family_id = $1 AND deleted_at IS NULL"));
        assert!(sql.contains("(source_account_id = $2 OR destination_account_id = $3)"));
        assert!(sql.contains("AND occurred_at > $4"));
        assert!(sql.contains("AND occurred_at <= $5"));
        assert!(sql.contains("ORDER BY occurred_at ASC, id ASC"));

        let unbounded = build_movements_query(FamilyId::new_v4(), AccountId::new_v4(), None, None);
        let unbounded_sql_str = unbounded.sql();
        let unbounded_sql = unbounded_sql_str.as_str();
        assert!(!unbounded_sql.contains("OFFSET"));
        assert!(!unbounded_sql.contains("occurred_at >"));
        assert!(!unbounded_sql.contains("occurred_at <="));
        assert!(unbounded_sql.contains("ORDER BY occurred_at ASC, id ASC"));
    }

    #[test]
    fn build_list_snapshots_query_uses_keyset_pagination_and_never_offset() {
        let cursor = YearMonth::from_ym(2026, 10).expect("valid year month");
        let with_cursor =
            build_list_snapshots_query(FamilyId::new_v4(), AccountId::new_v4(), Some(cursor), 99);
        let sql_str = with_cursor.sql();
        let sql = sql_str.as_str();
        assert!(!sql.contains("OFFSET"));
        assert!(sql.contains("WHERE family_id = $1 AND account_id = $2"));
        assert!(sql.contains("AND year_month < $3"));
        assert!(sql.contains("ORDER BY year_month DESC LIMIT $4"));

        let first_page =
            build_list_snapshots_query(FamilyId::new_v4(), AccountId::new_v4(), None, 0);
        let first_sql_str = first_page.sql();
        let first_sql = first_sql_str.as_str();
        assert!(!first_sql.contains("OFFSET"));
        assert!(!first_sql.contains("year_month <"));
        assert!(first_sql.contains("ORDER BY year_month DESC LIMIT $3"));
    }
}
