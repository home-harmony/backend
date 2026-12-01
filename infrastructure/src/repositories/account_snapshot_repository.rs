//! Aurora DSQL persistence adapters for [`AccountLedgerDeltaReader`] and
//! [`AccountSnapshotRepository`].

use aurora_dsql_sqlx_connector::{OCCRetryConfig, retry_on_occ};
use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool, Postgres, QueryBuilder, postgres::PgQueryResult, types::Decimal};
use uuid::Uuid;

use domain::{
    entities::{AccountBalanceSnapshot, AccountBalanceSnapshotParams},
    errors::DomainError,
    ports::{AccountLedgerDeltaReader, AccountSnapshotRepository, LedgerMovement},
    value_objects::{
        AccountId, CurrencyCode, FamilyId, PositiveMoney, SignedMoney, SnapshotId, YearMonth,
    },
};

const MAX_LIST_FETCH_LIMIT: u32 = 51;

const MOVEMENTS_BASE_SQL: &str = "\
    SELECT occurred_at, source_account_id, destination_account_id, amount_value, \
           amount_currency, destination_amount_value, destination_amount_currency \
    FROM ledger_transactions \
    WHERE family_id = ";

const SELECT_LATEST_SNAPSHOT_SQL: &str = "\
    SELECT id, account_id, family_id, year_month, closing_balance, currency, computed_at \
    FROM account_balance_snapshots \
    WHERE family_id = $1 AND account_id = $2 \
    ORDER BY year_month DESC \
    LIMIT 1";

const SELECT_LATEST_BEFORE_SQL: &str = "\
    SELECT id, account_id, family_id, year_month, closing_balance, currency, computed_at \
    FROM account_balance_snapshots \
    WHERE family_id = $1 AND account_id = $2 AND year_month < $3 \
    ORDER BY year_month DESC \
    LIMIT 1";

const LIST_SNAPSHOTS_BASE_SQL: &str = "\
    SELECT id, account_id, family_id, year_month, closing_balance, currency, computed_at \
    FROM account_balance_snapshots \
    WHERE family_id = ";

const UPSERT_SNAPSHOT_SQL: &str = "\
    INSERT INTO account_balance_snapshots \
        (id, account_id, family_id, year_month, closing_balance, currency, computed_at) \
    VALUES ($1, $2, $3, $4, $5, $6, $7) \
    ON CONFLICT (account_id, year_month) DO UPDATE \
    SET closing_balance = EXCLUDED.closing_balance, \
        currency = EXCLUDED.currency, \
        computed_at = EXCLUDED.computed_at \
    WHERE account_balance_snapshots.family_id = EXCLUDED.family_id";

/// Aurora DSQL read-only implementation of [`AccountLedgerDeltaReader`].
#[derive(Debug, Clone)]
pub struct DsqlAccountLedgerDeltaReader {
    pool: PgPool,
}

/// Aurora DSQL implementation of [`AccountSnapshotRepository`].
#[derive(Debug, Clone)]
pub struct DsqlAccountSnapshotRepository {
    pool: PgPool,
    occ_config: OCCRetryConfig,
}

#[derive(sqlx::FromRow)]
struct LedgerMovementRow {
    occurred_at: DateTime<Utc>,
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

    async fn upsert(&self, snapshot: &AccountBalanceSnapshot) -> Result<(), DomainError> {
        retry_on_occ(&self.occ_config, || attempt_upsert(&self.pool, snapshot))
            .await
            .map_err(|err| internal_err("Failed to upsert AccountBalanceSnapshot", err))?
    }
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
) -> Result<Result<(), DomainError>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let result = execute_upsert(&mut tx, snapshot).await?;
    if result.rows_affected() == 0 {
        tx.rollback().await?;
        return Ok(Err(DomainError::Internal {
            message: "Snapshot upsert rejected by tenant conflict guard".to_owned(),
        }));
    }
    tx.commit().await?;
    Ok(Ok(()))
}

async fn execute_upsert(
    conn: &mut PgConnection,
    snapshot: &AccountBalanceSnapshot,
) -> Result<PgQueryResult, sqlx::Error> {
    sqlx::query(UPSERT_SNAPSHOT_SQL)
        .bind(snapshot.id().into_inner())
        .bind(snapshot.account_id().into_inner())
        .bind(snapshot.family_id().into_inner())
        .bind(snapshot.year_month().as_str())
        .bind(snapshot.closing_balance().amount())
        .bind(snapshot.closing_balance().currency().as_str())
        .bind(snapshot.computed_at())
        .execute(conn)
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
            let code = CurrencyCode::try_new(raw_currency.trim())
                .map_err(|err| internal_err("Invalid persisted destination_amount_currency", err))?;
            let money = PositiveMoney::new(amount, code)
                .map_err(|err| internal_err("Invalid persisted destination_amount_value", err))?;
            Ok(Some(money))
        }
        (None, None) => Ok(None),
        _ => Err(DomainError::Internal {
            message: "Corrupt persisted destination_amount columns on ledger_transactions".to_owned(),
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
        LedgerMovementRow {
            occurred_at: Utc::now().trunc_subsecs(6),
            source_account_id: Some(Uuid::new_v4()),
            destination_account_id: Some(Uuid::new_v4()),
            amount_value: Decimal::new(380000, 2),
            amount_currency: "MDL  ".to_owned(),
            destination_amount_value: Some(Decimal::new(20000, 2)),
            destination_amount_currency: Some("EUR ".to_owned()),
        }
    }

    fn valid_snapshot_row() -> SnapshotRow {
        SnapshotRow {
            id: Uuid::now_v7(),
            account_id: Uuid::new_v4(),
            family_id: Uuid::new_v4(),
            year_month: "2026-10  ".to_owned(),
            closing_balance: Decimal::new(-45025, 2),
            currency: "USD  ".to_owned(),
            computed_at: Utc::now().trunc_subsecs(6),
        }
    }

    #[test]
    fn reconstitute_movement_trims_char3_currencies_and_rejects_corrupt_rows() {
        let row = valid_movement_row();
        let movement = reconstitute_movement(row).expect("valid movement row");
        assert_eq!(movement.amount.currency().as_str(), "MDL");
        assert_eq!(movement.amount.amount(), Decimal::new(380000, 2));
        assert_eq!(
            movement.destination_amount.as_ref().map(|m| m.currency().as_str()),
            Some("EUR")
        );
        assert_eq!(
            movement.destination_amount.as_ref().map(PositiveMoney::amount),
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
        let snap = reconstitute_snapshot(row).expect("valid snapshot row");

        assert_eq!(snap.id(), expected_id);
        assert_eq!(snap.id().as_uuid().get_version_num(), 7);
        assert_eq!(snap.year_month().as_str(), "2026-10");
        assert_eq!(snap.closing_balance().amount(), Decimal::new(-45025, 2));
        assert_eq!(snap.closing_balance().currency().as_str(), "USD");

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
        let with_cursor = build_list_snapshots_query(
            FamilyId::new_v4(),
            AccountId::new_v4(),
            Some(cursor),
            99,
        );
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
