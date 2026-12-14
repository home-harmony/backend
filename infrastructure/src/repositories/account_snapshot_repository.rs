//! Aurora DSQL persistence adapter for watermarked [`AccountSnapshotRepository`] (ADR-0006).
//!
//! - The balance read loads the latest snapshot and its watermark movements in one
//!   `BEGIN READ ONLY` transaction (`R10`).
//! - `rebuild_forward` recomputes snapshots from the full ledger visible at
//!   `as_of = now - WATERMARK_LAG` and upserts them with `RETURNING` (`D4`, `D6`, `R6`).

use aurora_dsql_sqlx_connector::{OCCRetryConfig, retry_on_occ};
use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, types::Decimal};
use uuid::Uuid;

use domain::{
    accounts::{
        AccountBalanceSnapshot, AccountBalanceSnapshotParams, AccountSnapshotRepository,
        BalanceInputs, LedgerMovement, RebuildInputs, RebuildScope, StaleSnapshotAccount,
        WATERMARK_LAG,
    },
    errors::DomainError,
    shared_kernel::{
        AccountId, CurrencyCode, FamilyId, PositiveMoney, SignedMoney, SnapshotId, YearMonth,
    },
};

const MAX_LIST_FETCH_LIMIT: u32 = 51;

const MOVEMENTS_BASE_SQL: &str = "\
    SELECT occurred_at, created_at, deleted_at, source_account_id, destination_account_id, \
           amount_value, amount_currency, destination_amount_value, destination_amount_currency \
    FROM ledger_transactions \
    WHERE family_id = ";

const SNAPSHOT_SELECT_SQL: &str = "\
    SELECT id, account_id, family_id, year_month, closing_balance, currency, computed_at, as_of \
    FROM account_balance_snapshots \
    WHERE family_id = ";

const SELECT_LATEST_SNAPSHOT_SQL: &str = "\
    SELECT id, account_id, family_id, year_month, closing_balance, currency, computed_at, as_of \
    FROM account_balance_snapshots \
    WHERE family_id = $1 AND account_id = $2 \
    ORDER BY year_month DESC \
    LIMIT 1";

const SELECT_SNAPSHOT_MONTHS_SQL: &str = "\
    SELECT year_month FROM account_balance_snapshots \
    WHERE family_id = $1 AND account_id = $2 \
    ORDER BY year_month ASC";

const UPSERT_SNAPSHOT_SQL: &str = "\
    INSERT INTO account_balance_snapshots \
        (id, account_id, family_id, year_month, closing_balance, currency, computed_at, as_of) \
    VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
    ON CONFLICT (account_id, year_month) DO UPDATE \
    SET closing_balance = EXCLUDED.closing_balance, \
        currency = EXCLUDED.currency, \
        computed_at = EXCLUDED.computed_at, \
        as_of = EXCLUDED.as_of \
    WHERE account_balance_snapshots.family_id = EXCLUDED.family_id \
    RETURNING id, account_id, family_id, year_month, closing_balance, currency, computed_at, as_of";

const SELECT_LATEST_SNAPSHOTS_ALL_SQL: &str = "\
    SELECT s.id, s.account_id, s.family_id, s.year_month, s.closing_balance, s.currency, \
           s.computed_at, s.as_of \
    FROM account_balance_snapshots s \
    WHERE s.year_month = (SELECT MAX(s2.year_month) FROM account_balance_snapshots s2 \
                          WHERE s2.family_id = s.family_id AND s2.account_id = s.account_id)";

const SELECT_EARLIEST_UNABSORBED_SQL: &str = "\
    SELECT MIN(occurred_at) FROM ledger_transactions \
    WHERE family_id = $1 AND (source_account_id = $2 OR destination_account_id = $2) \
      AND occurred_at <= $3 AND (created_at > $4 OR deleted_at > $4)";

const SELECT_ACTIVE_ACCOUNT_KEYS_SQL: &str = "\
    SELECT a.family_id, a.id FROM payment_accounts a \
    JOIN family_families f ON f.id = a.family_id \
    WHERE a.deleted_at IS NULL AND f.deleted_at IS NULL \
    ORDER BY a.family_id, a.id";

/// Aurora DSQL implementation of [`AccountSnapshotRepository`].
#[derive(Debug, Clone)]
pub struct DsqlAccountSnapshotRepository {
    pool: PgPool,
    occ_config: OCCRetryConfig,
}

/// Which ledger rows a movements query returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MovementFilter {
    /// Balance read without a snapshot: every active row.
    AllActive,
    /// Balance read with a snapshot: rows dated after `cutoff`, plus rows created or deleted
    /// after `as_of` (a superset of formula terms (a)/(b)/(c); the domain classifies them).
    AfterSnapshot {
        cutoff: DateTime<Utc>,
        as_of: DateTime<Utc>,
    },
    /// Rebuild: rows dated `<= through` and visible at `as_of`.
    VisibleAt {
        through: DateTime<Utc>,
        as_of: DateTime<Utc>,
    },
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
    computed_at: DateTime<Utc>,
    as_of: DateTime<Utc>,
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

impl AccountSnapshotRepository for DsqlAccountSnapshotRepository {
    async fn read_balance_inputs(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
    ) -> Result<BalanceInputs, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only balance tx", err))?;
        let inputs = fetch_balance_inputs(&mut tx, family_id, account_id)
            .await
            .map_err(|err| internal_err("Failed to read balance inputs", err))?;
        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit read-only balance tx", err))?;
        inputs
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

    async fn rebuild_forward<F>(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
        scope: RebuildScope,
        now: DateTime<Utc>,
        build: F,
    ) -> Result<Vec<AccountBalanceSnapshot>, DomainError>
    where
        F: Fn(&RebuildInputs) -> Result<Vec<AccountBalanceSnapshot>, DomainError> + Send + Sync,
    {
        let key = RebuildKey {
            family_id,
            account_id,
            scope,
            as_of: now - WATERMARK_LAG,
        };
        retry_on_occ(&self.occ_config, || {
            attempt_rebuild(&self.pool, key, &build)
        })
        .await
        .map_err(|err| internal_err("Failed to rebuild account balance snapshots", err))?
    }

    async fn find_stale_accounts(
        &self,
        _now: DateTime<Utc>,
    ) -> Result<Vec<StaleSnapshotAccount>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only sweep tx", err))?;
        let stale = fetch_stale_accounts(&mut tx)
            .await
            .map_err(|err| internal_err("Failed to scan for stale snapshots", err))?;
        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit read-only sweep tx", err))?;
        stale
    }

    async fn list_active_account_keys(&self) -> Result<Vec<(FamilyId, AccountId)>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only account keys tx", err))?;
        let rows: Vec<(Uuid, Uuid)> = sqlx::query_as(SELECT_ACTIVE_ACCOUNT_KEYS_SQL)
            .fetch_all(&mut *tx)
            .await
            .map_err(|err| internal_err("Failed to list active account keys", err))?;
        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit read-only account keys tx", err))?;
        Ok(rows
            .into_iter()
            .map(|(fid, aid)| {
                (
                    FamilyId::from_uuid_unchecked(fid),
                    AccountId::from_uuid_unchecked(aid),
                )
            })
            .collect())
    }
}

/// Inputs of one rebuild attempt, copied into every OCC retry.
#[derive(Debug, Clone, Copy)]
struct RebuildKey {
    family_id: FamilyId,
    account_id: AccountId,
    scope: RebuildScope,
    as_of: DateTime<Utc>,
}

/// Reads the watermark-formula inputs of one account inside the caller's transaction; shared
/// with the linked-card balance read of the debt repository (`LN-25`).
pub(super) async fn fetch_balance_inputs(
    conn: &mut PgConnection,
    family_id: FamilyId,
    account_id: AccountId,
) -> Result<Result<BalanceInputs, DomainError>, sqlx::Error> {
    let row = sqlx::query_as::<_, SnapshotRow>(SELECT_LATEST_SNAPSHOT_SQL)
        .bind(family_id.into_inner())
        .bind(account_id.into_inner())
        .fetch_optional(&mut *conn)
        .await?;
    let latest_snapshot = match row.map(reconstitute_snapshot).transpose() {
        Ok(snapshot) => snapshot,
        Err(err) => return Ok(Err(err)),
    };
    let filter = latest_snapshot
        .as_ref()
        .map_or(MovementFilter::AllActive, |s| {
            MovementFilter::AfterSnapshot {
                cutoff: s.year_month().end_of_month_utc(),
                as_of: s.as_of(),
            }
        });
    let rows = fetch_movement_rows(conn, family_id, account_id, filter).await?;
    Ok(collect_movements(rows).map(|movements| BalanceInputs {
        latest_snapshot,
        movements,
    }))
}

async fn attempt_rebuild<F>(
    pool: &PgPool,
    key: RebuildKey,
    build: &F,
) -> Result<Result<Vec<AccountBalanceSnapshot>, DomainError>, sqlx::Error>
where
    F: Fn(&RebuildInputs) -> Result<Vec<AccountBalanceSnapshot>, DomainError> + Send + Sync,
{
    let mut tx = pool.begin().await?;
    let months = fetch_snapshot_months(&mut tx, key.family_id, key.account_id).await?;
    let Some((from_month, through_month)) = target_range(key.scope, &months) else {
        tx.rollback().await?;
        return Ok(Ok(Vec::new()));
    };
    let filter = MovementFilter::VisibleAt {
        through: through_month.end_of_month_utc(),
        as_of: key.as_of,
    };
    let rows = fetch_movement_rows(&mut tx, key.family_id, key.account_id, filter).await?;
    let built = collect_movements(rows).and_then(|movements| {
        build(&RebuildInputs {
            from_month,
            through_month,
            movements,
            as_of: key.as_of,
        })
    });
    let snapshots = match built {
        Ok(snapshots) => snapshots,
        Err(err) => {
            tx.rollback().await?;
            return Ok(Err(err));
        }
    };
    persist_rebuilt(tx, &snapshots).await
}

async fn persist_rebuilt(
    mut tx: sqlx::Transaction<'_, Postgres>,
    snapshots: &[AccountBalanceSnapshot],
) -> Result<Result<Vec<AccountBalanceSnapshot>, DomainError>, sqlx::Error> {
    let mut persisted = Vec::with_capacity(snapshots.len());
    for snapshot in snapshots {
        let Some(row) = upsert_returning(&mut tx, snapshot).await? else {
            tx.rollback().await?;
            return Ok(Err(DomainError::Internal {
                message: "Snapshot upsert rejected by tenant conflict guard".to_owned(),
            }));
        };
        match reconstitute_snapshot(row) {
            Ok(saved) => persisted.push(saved),
            Err(err) => {
                tx.rollback().await?;
                return Ok(Err(err));
            }
        }
    }
    tx.commit().await?;
    Ok(Ok(persisted))
}

/// Picks `(from, through)` for `scope` from the account's existing snapshot months (`D6`).
fn target_range(scope: RebuildScope, existing: &[YearMonth]) -> Option<(YearMonth, YearMonth)> {
    let latest = existing.last().copied();
    match scope {
        RebuildScope::CloseMonth(month) => Some((month, latest.map_or(month, |l| l.max(month)))),
        RebuildScope::FromMonth(month) => {
            let earliest = existing.first().copied()?;
            let latest = latest?;
            let from = month.max(earliest);
            (from <= latest).then_some((from, latest))
        }
    }
}

async fn fetch_snapshot_months(
    conn: &mut PgConnection,
    family_id: FamilyId,
    account_id: AccountId,
) -> Result<Vec<YearMonth>, sqlx::Error> {
    let raw: Vec<(String,)> = sqlx::query_as(SELECT_SNAPSHOT_MONTHS_SQL)
        .bind(family_id.into_inner())
        .bind(account_id.into_inner())
        .fetch_all(conn)
        .await?;
    raw.into_iter()
        .map(|(ym,)| {
            YearMonth::try_new(ym.trim()).map_err(|err| sqlx::Error::Decode(Box::new(err)))
        })
        .collect()
}

async fn upsert_returning(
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
        .bind(snapshot.computed_at())
        .bind(snapshot.as_of())
        .fetch_optional(conn)
        .await
}

async fn fetch_stale_accounts(
    conn: &mut PgConnection,
) -> Result<Result<Vec<StaleSnapshotAccount>, DomainError>, sqlx::Error> {
    let latest_rows = sqlx::query_as::<_, SnapshotRow>(SELECT_LATEST_SNAPSHOTS_ALL_SQL)
        .fetch_all(&mut *conn)
        .await?;
    let mut stale = Vec::new();
    for row in latest_rows {
        let snapshot = match reconstitute_snapshot(row) {
            Ok(snapshot) => snapshot,
            Err(err) => return Ok(Err(err)),
        };
        if let Some(found) = find_unabsorbed(conn, &snapshot).await? {
            stale.push(found);
        }
    }
    Ok(Ok(stale))
}

async fn find_unabsorbed(
    conn: &mut PgConnection,
    snapshot: &AccountBalanceSnapshot,
) -> Result<Option<StaleSnapshotAccount>, sqlx::Error> {
    let earliest: Option<DateTime<Utc>> = sqlx::query_scalar(SELECT_EARLIEST_UNABSORBED_SQL)
        .bind(snapshot.family_id().into_inner())
        .bind(snapshot.account_id().into_inner())
        .bind(snapshot.year_month().end_of_month_utc())
        .bind(snapshot.as_of())
        .fetch_one(conn)
        .await?;
    let Some(occurred_at) = earliest else {
        return Ok(None);
    };
    let from_month =
        YearMonth::from_utc(occurred_at).map_err(|err| sqlx::Error::Decode(Box::new(err)))?;
    Ok(Some(StaleSnapshotAccount {
        family_id: snapshot.family_id(),
        account_id: snapshot.account_id(),
        from_month,
    }))
}

async fn fetch_movement_rows(
    conn: &mut PgConnection,
    family_id: FamilyId,
    account_id: AccountId,
    filter: MovementFilter,
) -> Result<Vec<LedgerMovementRow>, sqlx::Error> {
    build_movements_query(family_id, account_id, filter)
        .build_query_as::<LedgerMovementRow>()
        .fetch_all(conn)
        .await
}

fn build_movements_query(
    family_id: FamilyId,
    account_id: AccountId,
    filter: MovementFilter,
) -> QueryBuilder<Postgres> {
    let mut qb = QueryBuilder::<Postgres>::new(MOVEMENTS_BASE_SQL);
    let raw_account = account_id.into_inner();
    qb.push_bind(family_id.into_inner())
        .push(" AND (source_account_id = ")
        .push_bind(raw_account)
        .push(" OR destination_account_id = ")
        .push_bind(raw_account)
        .push(")");
    push_movement_filter(&mut qb, filter);
    qb.push(" ORDER BY occurred_at ASC, id ASC");
    qb
}

fn push_movement_filter(qb: &mut QueryBuilder<Postgres>, filter: MovementFilter) {
    match filter {
        MovementFilter::AllActive => {
            qb.push(" AND deleted_at IS NULL");
        }
        MovementFilter::AfterSnapshot { cutoff, as_of } => {
            qb.push(" AND ((occurred_at > ")
                .push_bind(cutoff)
                .push(" AND deleted_at IS NULL) OR created_at > ")
                .push_bind(as_of)
                .push(" OR deleted_at > ")
                .push_bind(as_of)
                .push(")");
        }
        MovementFilter::VisibleAt { through, as_of } => {
            qb.push(" AND occurred_at <= ")
                .push_bind(through)
                .push(" AND created_at <= ")
                .push_bind(as_of)
                .push(" AND (deleted_at IS NULL OR deleted_at > ")
                .push_bind(as_of)
                .push(")");
        }
    }
}

fn build_list_snapshots_query(
    family_id: FamilyId,
    account_id: AccountId,
    before_month: Option<YearMonth>,
    fetch_limit: u32,
) -> QueryBuilder<Postgres> {
    let mut qb = QueryBuilder::<Postgres>::new(SNAPSHOT_SELECT_SQL);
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

fn collect_movements(rows: Vec<LedgerMovementRow>) -> Result<Vec<LedgerMovement>, DomainError> {
    rows.into_iter().map(reconstitute_movement).collect()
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
        source_account_id: row.source_account_id.map(AccountId::from_uuid_unchecked),
        destination_account_id: row
            .destination_account_id
            .map(AccountId::from_uuid_unchecked),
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
    Ok(AccountBalanceSnapshot::reconstitute(
        AccountBalanceSnapshotParams {
            id: SnapshotId::from_uuid_unchecked(row.id),
            account_id: AccountId::from_uuid_unchecked(row.account_id),
            family_id: FamilyId::from_uuid_unchecked(row.family_id),
            year_month,
            closing_balance: SignedMoney::new(row.closing_balance, currency),
            computed_at: row.computed_at,
            as_of: row.as_of,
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
            computed_at: now,
            as_of: now - WATERMARK_LAG,
        }
    }

    fn sql_of(qb: &QueryBuilder<Postgres>) -> String {
        qb.sql().as_str().to_owned()
    }

    fn ym(raw: &str) -> YearMonth {
        YearMonth::try_new(raw).expect("valid year month")
    }

    #[test]
    fn reconstitute_movement_trims_char3_currencies_and_rejects_corrupt_rows() {
        let row = valid_movement_row();
        let created_at = row.created_at;
        let movement = reconstitute_movement(row).expect("valid movement row");
        assert_eq!(movement.amount.currency().as_str(), "MDL");
        assert_eq!(movement.created_at, created_at);
        assert_eq!(movement.deleted_at, None);
        assert_eq!(
            movement
                .destination_amount
                .as_ref()
                .map(|m| m.currency().as_str()),
            Some("EUR")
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
    fn reconstitute_snapshot_trims_and_keeps_as_of() {
        let row = valid_snapshot_row();
        let expected_id = SnapshotId::from_uuid_unchecked(row.id);
        let expected_as_of = row.as_of;
        let snap = reconstitute_snapshot(row).expect("valid snapshot row");
        assert_eq!(snap.id(), expected_id);
        assert_eq!(snap.as_of(), expected_as_of);
        assert_eq!(snap.year_month().as_str(), "2026-10");
        assert_eq!(snap.closing_balance().currency().as_str(), "USD");

        let mut bad_ym = valid_snapshot_row();
        bad_ym.year_month = "2026-13".to_owned();
        assert!(matches!(
            reconstitute_snapshot(bad_ym),
            Err(DomainError::Internal { .. })
        ));
    }

    #[test]
    fn movements_query_variants_are_parameterized_and_never_use_offset() {
        let now = Utc::now().trunc_subsecs(6);
        let (fid, aid) = (FamilyId::new_v4(), AccountId::new_v4());

        let all = sql_of(&build_movements_query(fid, aid, MovementFilter::AllActive));
        assert!(all.contains("(source_account_id = $2 OR destination_account_id = $3)"));
        assert!(all.contains("AND deleted_at IS NULL ORDER BY occurred_at ASC, id ASC"));

        let after = MovementFilter::AfterSnapshot {
            cutoff: now,
            as_of: now,
        };
        let after_sql = sql_of(&build_movements_query(fid, aid, after));
        assert!(after_sql.contains(
            "AND ((occurred_at > $4 AND deleted_at IS NULL) OR created_at > $5 OR deleted_at > $6)"
        ));

        let visible = MovementFilter::VisibleAt {
            through: now,
            as_of: now,
        };
        let visible_sql = sql_of(&build_movements_query(fid, aid, visible));
        assert!(visible_sql.contains(
            "AND occurred_at <= $4 AND created_at <= $5 AND (deleted_at IS NULL OR deleted_at > $6)"
        ));
        for sql in [all, after_sql, visible_sql] {
            assert!(!sql.contains("OFFSET"));
        }
    }

    #[test]
    fn build_list_snapshots_query_uses_keyset_pagination_and_never_offset() {
        let with_cursor = build_list_snapshots_query(
            FamilyId::new_v4(),
            AccountId::new_v4(),
            Some(ym("2026-10")),
            99,
        );
        let sql = sql_of(&with_cursor);
        assert!(!sql.contains("OFFSET"));
        assert!(sql.contains("as_of"));
        assert!(sql.contains("WHERE family_id = $1 AND account_id = $2"));
        assert!(sql.contains("AND year_month < $3"));
        assert!(sql.contains("ORDER BY year_month DESC LIMIT $4"));
    }

    #[test]
    fn target_range_close_month_extends_through_latest_existing_snapshot() {
        assert_eq!(
            target_range(RebuildScope::CloseMonth(ym("2026-11")), &[]),
            Some((ym("2026-11"), ym("2026-11")))
        );
        let existing = [ym("2026-09"), ym("2026-10"), ym("2026-12")];
        assert_eq!(
            target_range(RebuildScope::CloseMonth(ym("2026-11")), &existing),
            Some((ym("2026-11"), ym("2026-12")))
        );
    }

    #[test]
    fn target_range_from_month_clamps_to_existing_snapshots() {
        let existing = [ym("2026-09"), ym("2026-10")];
        assert_eq!(
            target_range(RebuildScope::FromMonth(ym("2026-03")), &[]),
            None
        );
        assert_eq!(
            target_range(RebuildScope::FromMonth(ym("2026-03")), &existing),
            Some((ym("2026-09"), ym("2026-10")))
        );
        assert_eq!(
            target_range(RebuildScope::FromMonth(ym("2026-10")), &existing),
            Some((ym("2026-10"), ym("2026-10")))
        );
        assert_eq!(
            target_range(RebuildScope::FromMonth(ym("2026-11")), &existing),
            None
        );
    }
}
