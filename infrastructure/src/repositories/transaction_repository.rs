//! Aurora DSQL persistence adapters for [`AccountAccessReader`] and [`TransactionRepository`].

use aurora_dsql_sqlx_connector::{OCCRetryConfig, retry_on_occ};
use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{
    PgConnection, PgPool, Postgres, QueryBuilder, Transaction as SqlxTransaction, types::Decimal,
};
use uuid::Uuid;

use domain::{
    accounts::AccountKind,
    errors::DomainError,
    events::DomainEvent,
    ledger::{
        AccountAccess, AccountAccessReader, AmendOutcome, AmendedPair, Category, LedgerError,
        ListedTransaction, MutationTargetState, RecordOutcome, RecordTransactionContext,
        ReverseLoanPaymentOutcome, Tag, Transaction, TransactionDescription,
        TransactionIdempotencyPayload, TransactionKind, TransactionListFilter, TransactionParams,
        TransactionRepository, TransactionSource, derive_reversal_idempotency_key,
    },
    shared_kernel::{
        AccountId, CategoryId, CurrencyCode, FamilyId, MemberId, PositiveMoney, TransactionId,
    },
};

use super::category_repository::{CategoryRow, reconstitute_category};

const PG_UNIQUE_VIOLATION: &str = "23505";
const MAX_LIST_FETCH_LIMIT: u32 = 51;

/// Listing rows carry the facts `Transaction::capabilities_for` needs (`LD-25`): the same
/// active-amendment predicate as `EXISTS_ACTIVE_AMENDMENT_SQL` (served by `idx_tx_amendment_of`)
/// and both legs' accounts, soft-deleted ones included (no `deleted_at` filter, like `lock_account`).
const LIST_TX_BASE_SQL: &str = "\
    SELECT t.id, t.family_id, t.recorded_by, t.kind, t.amount_value, t.amount_currency, \
           t.source_account_id, t.destination_account_id, t.destination_amount_value, \
           t.destination_amount_currency, t.category_id, t.amendment_of_id, t.tags, \
           t.description, t.occurred_at, t.created_at, t.idempotency_key, t.deleted_at, \
           t.source_type, t.source_id, \
           EXISTS (\
               SELECT 1 FROM ledger_transactions am \
               WHERE am.family_id = t.family_id \
                 AND am.amendment_of_id = t.id \
                 AND am.deleted_at IS NULL\
           ) AS is_amended, \
           sa.id AS src_id, sa.owner_member_id AS src_owner_member_id, sa.kind AS src_kind, \
           sa.currency AS src_currency, sa.deleted_at AS src_deleted_at, \
           da.id AS dst_id, da.owner_member_id AS dst_owner_member_id, da.kind AS dst_kind, \
           da.currency AS dst_currency, da.deleted_at AS dst_deleted_at \
    FROM ledger_transactions t \
    LEFT JOIN payment_accounts sa \
           ON sa.family_id = t.family_id AND sa.id = t.source_account_id \
    LEFT JOIN payment_accounts da \
           ON da.family_id = t.family_id AND da.id = t.destination_account_id \
    WHERE t.family_id = ";

const SELECT_TX_BY_ID_SQL: &str = "\
    SELECT id, family_id, recorded_by, kind, amount_value, amount_currency, \
           source_account_id, destination_account_id, destination_amount_value, \
           destination_amount_currency, category_id, amendment_of_id, tags, \
           description, occurred_at, created_at, idempotency_key, deleted_at, \
           source_type, source_id \
    FROM ledger_transactions \
    WHERE family_id = $1 AND id = $2";

const SELECT_TX_BY_ID_FOR_UPDATE_SQL: &str = "\
    SELECT id, family_id, recorded_by, kind, amount_value, amount_currency, \
           source_account_id, destination_account_id, destination_amount_value, \
           destination_amount_currency, category_id, amendment_of_id, tags, \
           description, occurred_at, created_at, idempotency_key, deleted_at, \
           source_type, source_id \
    FROM ledger_transactions \
    WHERE family_id = $1 AND id = $2 \
    FOR UPDATE";

const SELECT_TX_BY_IDEMPOTENCY_SQL: &str = "\
    SELECT id, family_id, recorded_by, kind, amount_value, amount_currency, \
           source_account_id, destination_account_id, destination_amount_value, \
           destination_amount_currency, category_id, amendment_of_id, tags, \
           description, occurred_at, created_at, idempotency_key, deleted_at, \
           source_type, source_id \
    FROM ledger_transactions \
    WHERE family_id = $1 AND idempotency_key = $2";

const SELECT_TX_BY_IDEMPOTENCY_FOR_UPDATE_SQL: &str = "\
    SELECT id, family_id, recorded_by, kind, amount_value, amount_currency, \
           source_account_id, destination_account_id, destination_amount_value, \
           destination_amount_currency, category_id, amendment_of_id, tags, \
           description, occurred_at, created_at, idempotency_key, deleted_at, \
           source_type, source_id \
    FROM ledger_transactions \
    WHERE family_id = $1 AND idempotency_key = $2 \
    FOR UPDATE";

const EXISTS_ACTIVE_AMENDMENT_SQL: &str = "\
    SELECT EXISTS(\
        SELECT 1 FROM ledger_transactions \
        WHERE family_id = $1 AND amendment_of_id = $2 AND deleted_at IS NULL\
    )";

const INSERT_TX_SQL: &str = "\
    INSERT INTO ledger_transactions \
        (id, family_id, recorded_by, kind, amount_value, amount_currency, \
         source_account_id, destination_account_id, destination_amount_value, \
         destination_amount_currency, category_id, amendment_of_id, tags, \
         description, occurred_at, created_at, idempotency_key, deleted_at, \
         source_type, source_id) \
    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17, $18, \
            $19, $20)";

const SOFT_DELETE_TX_SQL: &str = "\
    UPDATE ledger_transactions \
    SET deleted_at = $3 \
    WHERE family_id = $1 AND id = $2 AND deleted_at IS NULL";

/// Aurora DSQL read-only implementation of [`AccountAccessReader`].
#[derive(Debug, Clone)]
pub struct DsqlAccountAccessReader {
    pool: PgPool,
}

/// Aurora DSQL implementation of [`TransactionRepository`].
#[derive(Debug, Clone)]
pub struct DsqlTransactionRepository {
    pool: PgPool,
    occ_config: OCCRetryConfig,
}

#[derive(sqlx::FromRow)]
struct AccountAccessRow {
    id: Uuid,
    owner_member_id: Uuid,
    kind: String,
    currency: String,
    deleted_at: Option<DateTime<Utc>>,
}

#[derive(sqlx::FromRow)]
struct TransactionRow {
    id: Uuid,
    family_id: Uuid,
    recorded_by: Uuid,
    kind: String,
    amount_value: Decimal,
    amount_currency: String,
    source_account_id: Option<Uuid>,
    destination_account_id: Option<Uuid>,
    destination_amount_value: Option<Decimal>,
    destination_amount_currency: Option<String>,
    category_id: Option<Uuid>,
    amendment_of_id: Option<Uuid>,
    tags: Value,
    description: Option<String>,
    occurred_at: DateTime<Utc>,
    created_at: DateTime<Utc>,
    idempotency_key: Uuid,
    deleted_at: Option<DateTime<Utc>>,
    source_type: Option<String>,
    source_id: Option<Uuid>,
}

/// One `LIST_TX_BASE_SQL` row: the transaction plus its amendment flag and joined leg accounts.
#[derive(sqlx::FromRow)]
struct ListedTransactionRow {
    #[sqlx(flatten)]
    tx: TransactionRow,
    is_amended: bool,
    src_id: Option<Uuid>,
    src_owner_member_id: Option<Uuid>,
    src_kind: Option<String>,
    src_currency: Option<String>,
    src_deleted_at: Option<DateTime<Utc>>,
    dst_id: Option<Uuid>,
    dst_owner_member_id: Option<Uuid>,
    dst_kind: Option<String>,
    dst_currency: Option<String>,
    dst_deleted_at: Option<DateTime<Utc>>,
}

struct ContextRefs {
    family_id: FamilyId,
    source_account_id: Option<AccountId>,
    destination_account_id: Option<AccountId>,
    category_id: Option<CategoryId>,
}

struct RecordAttemptParams<'a> {
    refs: ContextRefs,
    idempotency_key: Uuid,
    expected: &'a TransactionIdempotencyPayload,
}

struct AmendAttemptParams<'a> {
    refs: ContextRefs,
    target_id: TransactionId,
    idempotency_key: Uuid,
    expected: &'a TransactionIdempotencyPayload,
}

/// The original row and its standalone `Reversal` row of [`run_reverse_by_key`].
#[derive(Clone, Copy)]
struct ReverseKeys {
    family_id: FamilyId,
    original_key: Uuid,
    reversal_key: Uuid,
}

enum TxFailure {
    Db(sqlx::Error),
    Domain(DomainError),
    UniqueViolation(sqlx::Error),
}

impl DsqlAccountAccessReader {
    /// Creates a read-only account access reader backed by `pool`.
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

impl DsqlTransactionRepository {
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

impl AccountAccessReader for DsqlAccountAccessReader {
    async fn find_account_access(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
    ) -> Result<Option<AccountAccess>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only account access tx", err))?;

        let row = sqlx::query_as::<_, AccountAccessRow>(
            "SELECT id, owner_member_id, kind, currency, deleted_at \
             FROM payment_accounts \
             WHERE family_id = $1 AND id = $2",
        )
        .bind(family_id.into_inner())
        .bind(account_id.into_inner())
        .fetch_optional(&mut *tx)
        .await
        .map_err(|err| internal_err("Failed to query payment_accounts access row", err))?;

        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit read-only account access tx", err))?;

        row.map(reconstitute_account_access).transpose()
    }
}

impl TransactionRepository for DsqlTransactionRepository {
    async fn find_by_id(
        &self,
        family_id: FamilyId,
        transaction_id: TransactionId,
    ) -> Result<Option<Transaction>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only transaction lookup tx", err))?;

        let row = sqlx::query_as::<_, TransactionRow>(SELECT_TX_BY_ID_SQL)
            .bind(family_id.into_inner())
            .bind(transaction_id.into_inner())
            .fetch_optional(&mut *tx)
            .await
            .map_err(|err| internal_err("Failed to query ledger_transactions row", err))?;

        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit read-only transaction lookup tx", err))?;

        row.map(reconstitute_transaction).transpose()
    }

    async fn list_keyset(
        &self,
        family_id: FamilyId,
        filter: &TransactionListFilter,
    ) -> Result<Vec<ListedTransaction>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only transaction list tx", err))?;

        let mut qb = build_list_keyset_query(family_id, filter);
        let rows = qb
            .build_query_as::<ListedTransactionRow>()
            .fetch_all(&mut *tx)
            .await
            .map_err(|err| internal_err("Failed to query ledger_transactions keyset page", err))?;

        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit read-only transaction list tx", err))?;

        rows.into_iter()
            .map(reconstitute_listed_transaction)
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    async fn record<F>(
        &self,
        family_id: FamilyId,
        idempotency_key: Uuid,
        expected: &TransactionIdempotencyPayload,
        source_account_id: Option<AccountId>,
        destination_account_id: Option<AccountId>,
        category_id: Option<CategoryId>,
        build: F,
    ) -> Result<(RecordOutcome, Vec<DomainEvent>), DomainError>
    where
        F: Fn(&RecordTransactionContext) -> Result<(Transaction, Vec<DomainEvent>), DomainError>
            + Send
            + Sync,
    {
        let params = RecordAttemptParams {
            refs: ContextRefs {
                family_id,
                source_account_id,
                destination_account_id,
                category_id,
            },
            idempotency_key,
            expected,
        };
        retry_on_occ(&self.occ_config, || {
            attempt_record(&self.pool, &params, &build)
        })
        .await
        .map_err(|err| internal_err("Failed to record Transaction aggregate", err))?
    }

    #[allow(clippy::too_many_arguments)]
    async fn amend<F>(
        &self,
        family_id: FamilyId,
        target_id: TransactionId,
        idempotency_key: Uuid,
        expected: &TransactionIdempotencyPayload,
        source_account_id: Option<AccountId>,
        destination_account_id: Option<AccountId>,
        category_id: Option<CategoryId>,
        build: F,
    ) -> Result<(AmendOutcome, Vec<DomainEvent>), DomainError>
    where
        F: Fn(
                &Transaction,
                &MutationTargetState,
                &RecordTransactionContext,
            ) -> Result<(AmendedPair, Vec<DomainEvent>), DomainError>
            + Send
            + Sync,
    {
        let params = AmendAttemptParams {
            refs: ContextRefs {
                family_id,
                source_account_id,
                destination_account_id,
                category_id,
            },
            target_id,
            idempotency_key,
            expected,
        };
        retry_on_occ(&self.occ_config, || {
            attempt_amend(&self.pool, &params, &build)
        })
        .await
        .map_err(|err| internal_err("Failed to amend Transaction aggregate", err))?
    }

    async fn soft_delete<F>(
        &self,
        family_id: FamilyId,
        target_id: TransactionId,
        op: F,
    ) -> Result<Vec<DomainEvent>, DomainError>
    where
        F: Fn(&mut Transaction, &MutationTargetState) -> Result<Vec<DomainEvent>, DomainError>
            + Send
            + Sync,
    {
        retry_on_occ(&self.occ_config, || {
            attempt_soft_delete(&self.pool, family_id, target_id, &op)
        })
        .await
        .map_err(|err| internal_err("Failed to soft-delete Transaction aggregate", err))?
    }

    async fn reverse_by_idempotency_key<F>(
        &self,
        family_id: FamilyId,
        original_key: Uuid,
        reversal_key: Uuid,
        build: F,
    ) -> Result<(ReverseLoanPaymentOutcome, Vec<DomainEvent>), DomainError>
    where
        F: Fn(&Transaction, bool) -> Result<(Transaction, Vec<DomainEvent>), DomainError>
            + Send
            + Sync,
    {
        let keys = ReverseKeys {
            family_id,
            original_key,
            reversal_key,
        };
        retry_on_occ(&self.occ_config, || {
            attempt_reverse_by_key(&self.pool, keys, &build)
        })
        .await
        .map_err(|err| internal_err("Failed to reverse sourced Transaction", err))?
    }
}

fn build_list_keyset_query(
    family_id: FamilyId,
    filter: &TransactionListFilter,
) -> QueryBuilder<Postgres> {
    let mut qb = QueryBuilder::<Postgres>::new(LIST_TX_BASE_SQL);
    qb.push_bind(family_id.into_inner());
    qb.push(" AND t.deleted_at IS NULL");
    push_list_filters(&mut qb, filter);
    push_audit_and_member_scope(&mut qb, filter);

    let fetch_limit = i64::from(filter.fetch_limit.clamp(1, MAX_LIST_FETCH_LIMIT));
    qb.push(" ORDER BY t.occurred_at DESC, t.id DESC LIMIT ")
        .push_bind(fetch_limit);
    qb
}

fn push_list_filters(qb: &mut QueryBuilder<Postgres>, filter: &TransactionListFilter) {
    if let Some((ts, id)) = filter.cursor {
        qb.push(" AND (t.occurred_at, t.id) < (")
            .push_bind(ts)
            .push(", ")
            .push_bind(id.into_inner())
            .push(")");
    }
    if let Some(cid) = filter.category_id {
        qb.push(" AND t.category_id = ").push_bind(cid.into_inner());
    }
    if let Some(aid) = filter.account_id {
        let raw = aid.into_inner();
        qb.push(" AND (t.source_account_id = ")
            .push_bind(raw)
            .push(" OR t.destination_account_id = ")
            .push_bind(raw)
            .push(")");
    }
    if let Some(kind) = filter.kind {
        qb.push(" AND t.kind = ").push_bind(kind.as_str());
    }
    if let Some(from) = filter.from {
        qb.push(" AND t.occurred_at >= ").push_bind(from);
    }
    if let Some(to) = filter.to {
        qb.push(" AND t.occurred_at <= ").push_bind(to);
    }
}

fn push_audit_and_member_scope(qb: &mut QueryBuilder<Postgres>, filter: &TransactionListFilter) {
    if !filter.include_audit {
        qb.push(
            " AND t.kind <> 'reversal' \
              AND NOT EXISTS (\
                  SELECT 1 FROM ledger_transactions rev \
                  WHERE rev.family_id = t.family_id \
                    AND rev.amendment_of_id = t.id \
                    AND rev.deleted_at IS NULL\
              )",
        );
    }
    if let Some(mid) = filter.scoped_to_member_id {
        let raw = mid.into_inner();
        qb.push(" AND (t.recorded_by = ")
            .push_bind(raw)
            .push(
                " OR EXISTS (\
                    SELECT 1 FROM payment_accounts pa \
                    WHERE pa.family_id = t.family_id \
                      AND pa.owner_member_id = ",
            )
            .push_bind(raw)
            .push(" AND (pa.id = t.source_account_id OR pa.id = t.destination_account_id)))");
    }
}

async fn attempt_record<F>(
    pool: &PgPool,
    params: &RecordAttemptParams<'_>,
    build: &F,
) -> Result<Result<(RecordOutcome, Vec<DomainEvent>), DomainError>, sqlx::Error>
where
    F: Fn(&RecordTransactionContext) -> Result<(Transaction, Vec<DomainEvent>), DomainError>,
{
    let mut tx = pool.begin().await?;
    let result = run_record(&mut tx, params, build).await;
    finish_record_tx(pool, tx, params, result).await
}

async fn run_record<F>(
    conn: &mut PgConnection,
    params: &RecordAttemptParams<'_>,
    build: &F,
) -> Result<(RecordOutcome, Vec<DomainEvent>), TxFailure>
where
    F: Fn(&RecordTransactionContext) -> Result<(Transaction, Vec<DomainEvent>), DomainError>,
{
    if let Some(row) =
        fetch_tx_by_idempotency_key(conn, params.refs.family_id, params.idempotency_key).await?
    {
        let existing = reconstitute_transaction(row)?;
        existing.verify_idempotent_replay(params.expected)?;
        return Ok((RecordOutcome::Replayed(existing), Vec::new()));
    }

    let ctx = load_and_lock_context(conn, &params.refs).await?;
    let (transaction, events) = build(&ctx)?;
    insert_transaction_row(conn, &transaction).await?;
    Ok((RecordOutcome::Created(transaction), events))
}

async fn finish_record_tx(
    pool: &PgPool,
    tx: SqlxTransaction<'_, Postgres>,
    params: &RecordAttemptParams<'_>,
    result: Result<(RecordOutcome, Vec<DomainEvent>), TxFailure>,
) -> Result<Result<(RecordOutcome, Vec<DomainEvent>), DomainError>, sqlx::Error> {
    match result {
        Ok(value) => commit_record_tx(pool, tx, params, value).await,
        Err(TxFailure::Domain(err)) => {
            tx.rollback().await?;
            Ok(Err(err))
        }
        Err(TxFailure::UniqueViolation(orig_err)) => {
            let _ = tx.rollback().await;
            resolve_idempotent_race(pool, params, orig_err).await
        }
        Err(TxFailure::Db(err)) => Err(err),
    }
}

async fn commit_record_tx(
    pool: &PgPool,
    tx: SqlxTransaction<'_, Postgres>,
    params: &RecordAttemptParams<'_>,
    value: (RecordOutcome, Vec<DomainEvent>),
) -> Result<Result<(RecordOutcome, Vec<DomainEvent>), DomainError>, sqlx::Error> {
    match tx.commit().await {
        Ok(()) => Ok(Ok(value)),
        Err(err) if is_unique_violation(&err) => resolve_idempotent_race(pool, params, err).await,
        Err(err) => Err(err),
    }
}

async fn resolve_idempotent_race(
    pool: &PgPool,
    params: &RecordAttemptParams<'_>,
    original_err: sqlx::Error,
) -> Result<Result<(RecordOutcome, Vec<DomainEvent>), DomainError>, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN READ ONLY").await?;
    let row =
        fetch_tx_by_idempotency_key(&mut tx, params.refs.family_id, params.idempotency_key).await?;
    tx.commit().await?;

    let Some(row) = row else {
        return Err(original_err);
    };
    let existing = match reconstitute_transaction(row) {
        Ok(existing) => existing,
        Err(err) => return Ok(Err(err)),
    };
    match existing.verify_idempotent_replay(params.expected) {
        Ok(()) => Ok(Ok((RecordOutcome::Replayed(existing), Vec::new()))),
        Err(err) => Ok(Err(err)),
    }
}

async fn attempt_amend<F>(
    pool: &PgPool,
    params: &AmendAttemptParams<'_>,
    build: &F,
) -> Result<Result<(AmendOutcome, Vec<DomainEvent>), DomainError>, sqlx::Error>
where
    F: Fn(
        &Transaction,
        &MutationTargetState,
        &RecordTransactionContext,
    ) -> Result<(AmendedPair, Vec<DomainEvent>), DomainError>,
{
    let mut tx = pool.begin().await?;
    let result = run_amend(&mut tx, params, build).await;
    finish_amend_tx(pool, tx, params, result).await
}

async fn run_amend<F>(
    conn: &mut PgConnection,
    params: &AmendAttemptParams<'_>,
    build: &F,
) -> Result<(AmendOutcome, Vec<DomainEvent>), TxFailure>
where
    F: Fn(
        &Transaction,
        &MutationTargetState,
        &RecordTransactionContext,
    ) -> Result<(AmendedPair, Vec<DomainEvent>), DomainError>,
{
    if let Some(pair) = try_replay_amendment(conn, params).await? {
        return Ok((AmendOutcome::Replayed(pair), Vec::new()));
    }

    let original = lock_target_transaction(conn, params.refs.family_id, params.target_id).await?;
    let state = load_mutation_target_state(conn, &original).await?;
    let race_replay = if state.is_already_amended {
        try_replay_amendment(conn, params).await?
    } else {
        None
    };
    if let Some(pair) = race_replay {
        return Ok((AmendOutcome::Replayed(pair), Vec::new()));
    }

    let ctx = load_and_lock_context(conn, &params.refs).await?;
    let (pair, events) = build(&original, &state, &ctx)?;
    insert_transaction_row(conn, &pair.reversal).await?;
    insert_transaction_row(conn, &pair.corrected).await?;
    Ok((AmendOutcome::Created(pair), events))
}

async fn finish_amend_tx(
    pool: &PgPool,
    tx: SqlxTransaction<'_, Postgres>,
    params: &AmendAttemptParams<'_>,
    result: Result<(AmendOutcome, Vec<DomainEvent>), TxFailure>,
) -> Result<Result<(AmendOutcome, Vec<DomainEvent>), DomainError>, sqlx::Error> {
    match result {
        Ok(value) => commit_amend_tx(pool, tx, params, value).await,
        Err(TxFailure::Domain(err)) => {
            tx.rollback().await?;
            Ok(Err(err))
        }
        Err(TxFailure::UniqueViolation(orig_err)) => {
            let _ = tx.rollback().await;
            resolve_amend_idempotent_race(pool, params, orig_err).await
        }
        Err(TxFailure::Db(err)) => Err(err),
    }
}

async fn commit_amend_tx(
    pool: &PgPool,
    tx: SqlxTransaction<'_, Postgres>,
    params: &AmendAttemptParams<'_>,
    value: (AmendOutcome, Vec<DomainEvent>),
) -> Result<Result<(AmendOutcome, Vec<DomainEvent>), DomainError>, sqlx::Error> {
    match tx.commit().await {
        Ok(()) => Ok(Ok(value)),
        Err(err) if is_unique_violation(&err) => {
            resolve_amend_idempotent_race(pool, params, err).await
        }
        Err(err) => Err(err),
    }
}

async fn resolve_amend_idempotent_race(
    pool: &PgPool,
    params: &AmendAttemptParams<'_>,
    original_err: sqlx::Error,
) -> Result<Result<(AmendOutcome, Vec<DomainEvent>), DomainError>, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN READ ONLY").await?;
    let pair = match try_replay_amendment(&mut tx, params).await {
        Ok(pair) => pair,
        Err(TxFailure::Domain(err)) => {
            tx.commit().await?;
            return Ok(Err(err));
        }
        Err(TxFailure::Db(err) | TxFailure::UniqueViolation(err)) => return Err(err),
    };
    tx.commit().await?;

    match pair {
        Some(pair) => Ok(Ok((AmendOutcome::Replayed(pair), Vec::new()))),
        None => Err(original_err),
    }
}

async fn try_replay_amendment(
    conn: &mut PgConnection,
    params: &AmendAttemptParams<'_>,
) -> Result<Option<AmendedPair>, TxFailure> {
    let Some(corrected_row) =
        fetch_tx_by_idempotency_key(conn, params.refs.family_id, params.idempotency_key).await?
    else {
        return Ok(None);
    };
    let corrected = reconstitute_transaction(corrected_row)?;
    corrected.verify_amendment_replay(params.target_id, params.expected)?;

    let reversal_key =
        derive_reversal_idempotency_key(params.refs.family_id, params.idempotency_key);
    let reversal_row = fetch_tx_by_idempotency_key(conn, params.refs.family_id, reversal_key)
        .await?
        .ok_or_else(|| DomainError::Internal {
            message: format!(
                "Missing companion reversal row for amendment idempotency_key {}",
                params.idempotency_key
            ),
        })?;
    let reversal = reconstitute_transaction(reversal_row)?;
    Ok(Some(AmendedPair {
        reversal,
        corrected,
    }))
}

async fn attempt_reverse_by_key<F>(
    pool: &PgPool,
    keys: ReverseKeys,
    build: &F,
) -> Result<Result<(ReverseLoanPaymentOutcome, Vec<DomainEvent>), DomainError>, sqlx::Error>
where
    F: Fn(&Transaction, bool) -> Result<(Transaction, Vec<DomainEvent>), DomainError>,
{
    let mut tx = pool.begin().await?;
    let result = run_reverse_by_key(&mut tx, keys, build).await;
    finish_reverse_by_key_tx(pool, tx, keys, result).await
}

async fn run_reverse_by_key<F>(
    conn: &mut PgConnection,
    keys: ReverseKeys,
    build: &F,
) -> Result<(ReverseLoanPaymentOutcome, Vec<DomainEvent>), TxFailure>
where
    F: Fn(&Transaction, bool) -> Result<(Transaction, Vec<DomainEvent>), DomainError>,
{
    let ReverseKeys {
        family_id,
        original_key,
        reversal_key,
    } = keys;
    if let Some(row) = fetch_tx_by_idempotency_key(conn, family_id, reversal_key).await? {
        let existing = reconstitute_transaction(row)?;
        return Ok((ReverseLoanPaymentOutcome::Replayed(existing), Vec::new()));
    }
    let Some(orig_row) =
        fetch_tx_by_idempotency_key_for_update(conn, family_id, original_key).await?
    else {
        return Ok((ReverseLoanPaymentOutcome::OriginalNotLedgerized, Vec::new()));
    };
    let original = reconstitute_transaction(orig_row)?;
    let is_already_amended = has_active_amendment(conn, family_id, original.id()).await?;
    if is_already_amended
        && let Some(row) = fetch_tx_by_idempotency_key(conn, family_id, reversal_key).await?
    {
        let existing = reconstitute_transaction(row)?;
        return Ok((ReverseLoanPaymentOutcome::Replayed(existing), Vec::new()));
    }
    let (reversal, events) = build(&original, is_already_amended)?;
    insert_transaction_row(conn, &reversal).await?;
    Ok((ReverseLoanPaymentOutcome::Created(reversal), events))
}

async fn finish_reverse_by_key_tx(
    pool: &PgPool,
    tx: SqlxTransaction<'_, Postgres>,
    keys: ReverseKeys,
    result: Result<(ReverseLoanPaymentOutcome, Vec<DomainEvent>), TxFailure>,
) -> Result<Result<(ReverseLoanPaymentOutcome, Vec<DomainEvent>), DomainError>, sqlx::Error> {
    match result {
        Ok(value) => commit_reverse_by_key_tx(pool, tx, keys, value).await,
        Err(TxFailure::Domain(err)) => {
            tx.rollback().await?;
            Ok(Err(err))
        }
        Err(TxFailure::UniqueViolation(orig_err)) => {
            let _ = tx.rollback().await;
            resolve_reverse_by_key_race(pool, keys, orig_err).await
        }
        Err(TxFailure::Db(err)) => Err(err),
    }
}

async fn commit_reverse_by_key_tx(
    pool: &PgPool,
    tx: SqlxTransaction<'_, Postgres>,
    keys: ReverseKeys,
    value: (ReverseLoanPaymentOutcome, Vec<DomainEvent>),
) -> Result<Result<(ReverseLoanPaymentOutcome, Vec<DomainEvent>), DomainError>, sqlx::Error> {
    match tx.commit().await {
        Ok(()) => Ok(Ok(value)),
        Err(err) if is_unique_violation(&err) => resolve_reverse_by_key_race(pool, keys, err).await,
        Err(err) => Err(err),
    }
}

async fn resolve_reverse_by_key_race(
    pool: &PgPool,
    keys: ReverseKeys,
    original_err: sqlx::Error,
) -> Result<Result<(ReverseLoanPaymentOutcome, Vec<DomainEvent>), DomainError>, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN READ ONLY").await?;
    let row = fetch_tx_by_idempotency_key(&mut tx, keys.family_id, keys.reversal_key).await?;
    tx.commit().await?;

    let Some(row) = row else {
        return Err(original_err);
    };
    match reconstitute_transaction(row) {
        Ok(existing) => Ok(Ok((
            ReverseLoanPaymentOutcome::Replayed(existing),
            Vec::new(),
        ))),
        Err(err) => Ok(Err(err)),
    }
}

async fn attempt_soft_delete<F>(
    pool: &PgPool,
    family_id: FamilyId,
    target_id: TransactionId,
    op: &F,
) -> Result<Result<Vec<DomainEvent>, DomainError>, sqlx::Error>
where
    F: Fn(&mut Transaction, &MutationTargetState) -> Result<Vec<DomainEvent>, DomainError>,
{
    let mut tx = pool.begin().await?;
    let result = run_soft_delete(&mut tx, family_id, target_id, op).await;
    finish_soft_delete_tx(tx, result).await
}

async fn run_soft_delete<F>(
    conn: &mut PgConnection,
    family_id: FamilyId,
    target_id: TransactionId,
    op: &F,
) -> Result<Vec<DomainEvent>, TxFailure>
where
    F: Fn(&mut Transaction, &MutationTargetState) -> Result<Vec<DomainEvent>, DomainError>,
{
    let mut tx_entity = lock_target_transaction(conn, family_id, target_id).await?;
    let state = load_mutation_target_state(conn, &tx_entity).await?;
    let events = op(&mut tx_entity, &state)?;
    update_transaction_deleted_at(conn, family_id, target_id, tx_entity.deleted_at()).await?;
    Ok(events)
}

/// Locks the accounts the target touches (`FOR KEY SHARE`, same id ordering as
/// `load_and_lock_context`, soft-deleted included) and checks for an active amendment
/// (`LD-15`, `LD-16`, `LD-21`).
async fn load_mutation_target_state(
    conn: &mut PgConnection,
    target: &Transaction,
) -> Result<MutationTargetState, TxFailure> {
    let (source, destination) = lock_accounts_in_order(
        conn,
        target.family_id(),
        target.source_account_id(),
        target.destination_account_id(),
    )
    .await?;
    let is_already_amended = has_active_amendment(conn, target.family_id(), target.id()).await?;
    Ok(MutationTargetState {
        is_already_amended,
        touched_accounts: source.into_iter().chain(destination).collect(),
    })
}

async fn finish_soft_delete_tx(
    tx: SqlxTransaction<'_, Postgres>,
    result: Result<Vec<DomainEvent>, TxFailure>,
) -> Result<Result<Vec<DomainEvent>, DomainError>, sqlx::Error> {
    match result {
        Ok(events) => {
            tx.commit().await?;
            Ok(Ok(events))
        }
        Err(TxFailure::Domain(err)) => {
            tx.rollback().await?;
            Ok(Err(err))
        }
        Err(TxFailure::Db(err) | TxFailure::UniqueViolation(err)) => Err(err),
    }
}

async fn load_and_lock_context(
    conn: &mut PgConnection,
    refs: &ContextRefs,
) -> Result<RecordTransactionContext, TxFailure> {
    let (source_account, destination_account) = lock_accounts_in_order(
        conn,
        refs.family_id,
        refs.source_account_id,
        refs.destination_account_id,
    )
    .await?;
    let category = lock_optional_category(conn, refs.family_id, refs.category_id).await?;
    Ok(RecordTransactionContext {
        source_account,
        destination_account,
        category,
    })
}

async fn lock_target_transaction(
    conn: &mut PgConnection,
    family_id: FamilyId,
    target_id: TransactionId,
) -> Result<Transaction, TxFailure> {
    let row = sqlx::query_as::<_, TransactionRow>(SELECT_TX_BY_ID_FOR_UPDATE_SQL)
        .bind(family_id.into_inner())
        .bind(target_id.into_inner())
        .fetch_optional(conn)
        .await?
        .ok_or(DomainError::Ledger(LedgerError::TransactionNotFound {
            transaction_id: target_id,
        }))?;
    Ok(reconstitute_transaction(row)?)
}

async fn has_active_amendment(
    conn: &mut PgConnection,
    family_id: FamilyId,
    target_id: TransactionId,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar::<_, bool>(EXISTS_ACTIVE_AMENDMENT_SQL)
        .bind(family_id.into_inner())
        .bind(target_id.into_inner())
        .fetch_one(conn)
        .await
}

/// Single-shot soft delete (`A4`, W2): only an active row is updated, so a racing second
/// delete can never overwrite `deleted_at`.
async fn update_transaction_deleted_at(
    conn: &mut PgConnection,
    family_id: FamilyId,
    target_id: TransactionId,
    deleted_at: Option<DateTime<Utc>>,
) -> Result<(), TxFailure> {
    let result = sqlx::query(SOFT_DELETE_TX_SQL)
        .bind(family_id.into_inner())
        .bind(target_id.into_inner())
        .bind(deleted_at)
        .execute(conn)
        .await?;
    if result.rows_affected() != 1 {
        return Err(TxFailure::Domain(DomainError::Ledger(
            LedgerError::TransactionDeleted {
                transaction_id: target_id,
            },
        )));
    }
    Ok(())
}

async fn lock_accounts_in_order(
    conn: &mut PgConnection,
    family_id: FamilyId,
    source_id: Option<AccountId>,
    dest_id: Option<AccountId>,
) -> Result<(Option<AccountAccess>, Option<AccountAccess>), TxFailure> {
    match (source_id, dest_id) {
        (None, None) => Ok((None, None)),
        (Some(src_id), None) => Ok((Some(lock_account(conn, family_id, src_id).await?), None)),
        (None, Some(dst_id)) => Ok((None, Some(lock_account(conn, family_id, dst_id).await?))),
        (Some(src_id), Some(dst_id)) if src_id == dst_id => {
            let account = lock_account(conn, family_id, src_id).await?;
            Ok((Some(account.clone()), Some(account)))
        }
        (Some(src_id), Some(dst_id)) => {
            lock_distinct_accounts(conn, family_id, src_id, dst_id).await
        }
    }
}

async fn lock_distinct_accounts(
    conn: &mut PgConnection,
    family_id: FamilyId,
    source_id: AccountId,
    dest_id: AccountId,
) -> Result<(Option<AccountAccess>, Option<AccountAccess>), TxFailure> {
    if source_id.into_inner() < dest_id.into_inner() {
        let src = lock_account(conn, family_id, source_id).await?;
        let dst = lock_account(conn, family_id, dest_id).await?;
        return Ok((Some(src), Some(dst)));
    }
    let dst = lock_account(conn, family_id, dest_id).await?;
    let src = lock_account(conn, family_id, source_id).await?;
    Ok((Some(src), Some(dst)))
}

async fn lock_account(
    conn: &mut PgConnection,
    family_id: FamilyId,
    account_id: AccountId,
) -> Result<AccountAccess, TxFailure> {
    let row = sqlx::query_as::<_, AccountAccessRow>(
        "SELECT id, owner_member_id, kind, currency, deleted_at \
         FROM payment_accounts \
         WHERE family_id = $1 AND id = $2 \
         FOR KEY SHARE",
    )
    .bind(family_id.into_inner())
    .bind(account_id.into_inner())
    .fetch_optional(conn)
    .await?
    .ok_or(DomainError::AccountNotFound { account_id })?;

    Ok(reconstitute_account_access(row)?)
}

async fn lock_optional_category(
    conn: &mut PgConnection,
    family_id: FamilyId,
    category_id: Option<CategoryId>,
) -> Result<Option<Category>, TxFailure> {
    let Some(category_id) = category_id else {
        return Ok(None);
    };

    let row = sqlx::query_as::<_, CategoryRow>(
        "SELECT id, family_id, name, kind, icon, color, deleted_at \
         FROM ledger_categories \
         WHERE id = $1 AND (family_id = $2 OR family_id IS NULL) \
         FOR KEY SHARE",
    )
    .bind(category_id.into_inner())
    .bind(family_id.into_inner())
    .fetch_optional(conn)
    .await?
    .ok_or(DomainError::CategoryNotFound { category_id })?;

    Ok(Some(reconstitute_category(row)?))
}

async fn fetch_tx_by_idempotency_key(
    conn: &mut PgConnection,
    family_id: FamilyId,
    idempotency_key: Uuid,
) -> Result<Option<TransactionRow>, sqlx::Error> {
    sqlx::query_as::<_, TransactionRow>(SELECT_TX_BY_IDEMPOTENCY_SQL)
        .bind(family_id.into_inner())
        .bind(idempotency_key)
        .fetch_optional(conn)
        .await
}

async fn fetch_tx_by_idempotency_key_for_update(
    conn: &mut PgConnection,
    family_id: FamilyId,
    idempotency_key: Uuid,
) -> Result<Option<TransactionRow>, sqlx::Error> {
    sqlx::query_as::<_, TransactionRow>(SELECT_TX_BY_IDEMPOTENCY_FOR_UPDATE_SQL)
        .bind(family_id.into_inner())
        .bind(idempotency_key)
        .fetch_optional(conn)
        .await
}

async fn insert_transaction_row(
    conn: &mut PgConnection,
    tx: &Transaction,
) -> Result<(), TxFailure> {
    let tags_json = serialize_tags(tx.tags())?;
    let result = sqlx::query(INSERT_TX_SQL)
        .bind(tx.id().into_inner())
        .bind(tx.family_id().into_inner())
        .bind(tx.recorded_by().into_inner())
        .bind(tx.kind().as_str())
        .bind(tx.amount().amount())
        .bind(tx.amount().currency().as_str())
        .bind(tx.source_account_id().map(AccountId::into_inner))
        .bind(tx.destination_account_id().map(AccountId::into_inner))
        .bind(tx.destination_amount().map(PositiveMoney::amount))
        .bind(tx.destination_amount().map(|m| m.currency().as_str()))
        .bind(tx.category_id().map(CategoryId::into_inner))
        .bind(tx.amendment_of_id().map(TransactionId::into_inner))
        .bind(tags_json)
        .bind(tx.description().map(TransactionDescription::as_str))
        .bind(tx.occurred_at())
        .bind(tx.created_at())
        .bind(tx.idempotency_key())
        .bind(tx.deleted_at())
        .bind(tx.source().map(TransactionSource::type_str))
        .bind(tx.source().map(TransactionSource::id))
        .execute(conn)
        .await;

    match result {
        Ok(_) => Ok(()),
        Err(err) if is_unique_violation(&err) => Err(TxFailure::UniqueViolation(err)),
        Err(err) => Err(TxFailure::Db(err)),
    }
}

fn serialize_tags(tags: &[Tag]) -> Result<Value, DomainError> {
    let raw_tags: Vec<&str> = tags.iter().map(Tag::as_str).collect();
    serde_json::to_value(raw_tags)
        .map_err(|err| internal_err("Failed to serialize transaction tags", err))
}

fn is_unique_violation(err: &sqlx::Error) -> bool {
    matches!(
        err,
        sqlx::Error::Database(db_err) if db_err.code().as_deref() == Some(PG_UNIQUE_VIOLATION)
    )
}

fn reconstitute_account_access(row: AccountAccessRow) -> Result<AccountAccess, DomainError> {
    let kind = AccountKind::try_from(row.kind.as_str())
        .map_err(|err| internal_err("Invalid persisted account kind", err))?;
    let currency = CurrencyCode::try_new(row.currency.trim())
        .map_err(|err| internal_err("Invalid persisted account currency", err))?;

    Ok(AccountAccess {
        account_id: AccountId::from_uuid_unchecked(row.id),
        owner_member_id: MemberId::from_uuid_unchecked(row.owner_member_id),
        kind,
        currency,
        is_deleted: row.deleted_at.is_some(),
    })
}

fn reconstitute_listed_transaction(
    row: ListedTransactionRow,
) -> Result<ListedTransaction, DomainError> {
    let legs = [
        joined_account_row(
            row.src_id,
            row.src_owner_member_id,
            row.src_kind,
            row.src_currency,
            row.src_deleted_at,
        ),
        joined_account_row(
            row.dst_id,
            row.dst_owner_member_id,
            row.dst_kind,
            row.dst_currency,
            row.dst_deleted_at,
        ),
    ];
    let touched_accounts = legs
        .into_iter()
        .flatten()
        .map(reconstitute_account_access)
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ListedTransaction {
        transaction: reconstitute_transaction(row.tx)?,
        state: MutationTargetState {
            is_already_amended: row.is_amended,
            touched_accounts,
        },
    })
}

/// A `LEFT JOIN`ed leg is present only when every account column is non-NULL.
fn joined_account_row(
    id: Option<Uuid>,
    owner_member_id: Option<Uuid>,
    kind: Option<String>,
    currency: Option<String>,
    deleted_at: Option<DateTime<Utc>>,
) -> Option<AccountAccessRow> {
    Some(AccountAccessRow {
        id: id?,
        owner_member_id: owner_member_id?,
        kind: kind?,
        currency: currency?,
        deleted_at,
    })
}

fn reconstitute_transaction(row: TransactionRow) -> Result<Transaction, DomainError> {
    let kind = TransactionKind::try_from(row.kind.as_str())
        .map_err(|err| internal_err("Invalid persisted transaction kind", err))?;
    let amount_currency = CurrencyCode::try_new(row.amount_currency.trim())
        .map_err(|err| internal_err("Invalid persisted transaction currency", err))?;
    let amount = PositiveMoney::new(row.amount_value, amount_currency)
        .map_err(|err| internal_err("Invalid persisted transaction amount", err))?;
    let destination_amount = parse_optional_destination_amount(
        row.destination_amount_value,
        row.destination_amount_currency,
    )?;
    let tags = parse_tags(row.tags)?;
    let description = parse_optional_description(row.description)?;
    let source = parse_optional_source(row.source_type.as_deref(), row.source_id)?;

    Ok(Transaction::reconstitute(TransactionParams {
        id: TransactionId::from_uuid_unchecked(row.id),
        family_id: FamilyId::from_uuid_unchecked(row.family_id),
        recorded_by: MemberId::from_uuid_unchecked(row.recorded_by),
        kind,
        amount,
        destination_amount,
        source_account_id: row.source_account_id.map(AccountId::from_uuid_unchecked),
        destination_account_id: row
            .destination_account_id
            .map(AccountId::from_uuid_unchecked),
        category_id: row.category_id.map(CategoryId::from_uuid_unchecked),
        amendment_of_id: row.amendment_of_id.map(TransactionId::from_uuid_unchecked),
        tags,
        description,
        occurred_at: row.occurred_at,
        created_at: row.created_at,
        idempotency_key: row.idempotency_key,
        deleted_at: row.deleted_at,
        source,
    }))
}

/// `source_type` + `source_id` (`LD-48`): both NULL or both set, with a known type and a UUID v7
/// id; anything else is a corrupt row.
fn parse_optional_source(
    source_type: Option<&str>,
    source_id: Option<Uuid>,
) -> Result<Option<TransactionSource>, DomainError> {
    match (source_type, source_id) {
        (Some(raw_type), Some(id)) => TransactionSource::from_stored(raw_type, id)
            .map(Some)
            .ok_or_else(|| DomainError::Internal {
                message: format!("Invalid persisted transaction source: {raw_type} {id}"),
            }),
        (None, None) => Ok(None),
        _ => Err(DomainError::Internal {
            message: "Corrupt persisted source_type/source_id columns".to_owned(),
        }),
    }
}

fn parse_optional_destination_amount(
    value: Option<Decimal>,
    currency: Option<String>,
) -> Result<Option<PositiveMoney>, DomainError> {
    match (value, currency) {
        (Some(amount), Some(raw_currency)) => {
            let code = CurrencyCode::try_new(raw_currency.trim())
                .map_err(|err| internal_err("Invalid persisted destination currency", err))?;
            let money = PositiveMoney::new(amount, code)
                .map_err(|err| internal_err("Invalid persisted destination amount", err))?;
            Ok(Some(money))
        }
        (None, None) => Ok(None),
        _ => Err(DomainError::Internal {
            message: "Corrupt persisted destination_amount columns".to_owned(),
        }),
    }
}

fn parse_tags(raw: Value) -> Result<Vec<Tag>, DomainError> {
    let strings: Vec<String> = serde_json::from_value(raw)
        .map_err(|err| internal_err("Invalid persisted transaction tags JSONB", err))?;
    strings
        .into_iter()
        .map(Tag::try_new)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| internal_err("Invalid persisted transaction tag", err))
}

fn parse_optional_description(
    raw: Option<String>,
) -> Result<Option<TransactionDescription>, DomainError> {
    raw.map(TransactionDescription::try_new)
        .transpose()
        .map_err(|err| internal_err("Invalid persisted transaction description", err))
}

fn internal_err(context: &'static str, err: impl std::fmt::Display) -> DomainError {
    DomainError::Internal {
        message: format!("{context}: {err}"),
    }
}

#[cfg(test)]
mod tests {
    use chrono::SubsecRound;
    use serde_json::json;

    use super::*;

    fn valid_tx_row() -> TransactionRow {
        let now = Utc::now().trunc_subsecs(6);
        TransactionRow {
            id: Uuid::now_v7(),
            family_id: Uuid::new_v4(),
            recorded_by: Uuid::new_v4(),
            kind: "transfer".to_owned(),
            amount_value: Decimal::new(15050, 2),
            amount_currency: "USD  ".to_owned(),
            source_account_id: Some(Uuid::new_v4()),
            destination_account_id: Some(Uuid::new_v4()),
            destination_amount_value: Some(Decimal::new(13925, 2)),
            destination_amount_currency: Some("EUR ".to_owned()),
            category_id: Some(Uuid::new_v4()),
            amendment_of_id: None,
            tags: json!(["travel", "fx"]),
            description: Some("Airport exchange".to_owned()),
            occurred_at: now,
            created_at: now,
            idempotency_key: Uuid::new_v4(),
            deleted_at: None,
            source_type: None,
            source_id: None,
        }
    }

    #[test]
    fn reconstitute_account_access_trims_currency_and_sets_deleted_flag() {
        let row = AccountAccessRow {
            id: Uuid::new_v4(),
            owner_member_id: Uuid::new_v4(),
            kind: "cash".to_owned(),
            currency: "EUR  ".to_owned(),
            deleted_at: Some(Utc::now()),
        };
        let access = reconstitute_account_access(row).expect("valid account access row");
        assert_eq!(access.kind, AccountKind::Cash);
        assert_eq!(access.currency.as_str(), "EUR");
        assert!(access.is_deleted);
    }

    #[test]
    fn reconstitute_transaction_trims_currencies_and_parses_tags() {
        let row = valid_tx_row();
        let expected_id = TransactionId::from_uuid_unchecked(row.id);
        let tx = reconstitute_transaction(row).expect("valid transaction row");

        assert_eq!(tx.id(), expected_id);
        assert_eq!(tx.id().as_uuid().get_version_num(), 7);
        assert_eq!(tx.kind(), TransactionKind::Transfer);
        assert_eq!(tx.amount().currency().as_str(), "USD");
        assert_eq!(
            tx.destination_amount().map(|m| m.currency().as_str()),
            Some("EUR")
        );
        let tag_strs: Vec<&str> = tx.tags().iter().map(Tag::as_str).collect();
        assert_eq!(tag_strs, vec!["travel", "fx"]);
        assert_eq!(
            tx.description().map(TransactionDescription::as_str),
            Some("Airport exchange")
        );
    }

    #[test]
    fn reconstitute_transaction_rejects_corrupt_destination_amount_or_tags() {
        let mut partial_dest = valid_tx_row();
        partial_dest.destination_amount_currency = None;
        assert!(matches!(
            reconstitute_transaction(partial_dest),
            Err(DomainError::Internal { .. })
        ));

        let mut bad_tags = valid_tx_row();
        bad_tags.tags = json!({"not": "an-array"});
        assert!(matches!(
            reconstitute_transaction(bad_tags),
            Err(DomainError::Internal { .. })
        ));
    }

    #[test]
    fn reconstitute_transaction_reads_source_and_rejects_corrupt_source() {
        let record_uuid = Uuid::now_v7();
        let mut sourced = valid_tx_row();
        sourced.source_type = Some("recurring_record".to_owned());
        sourced.source_id = Some(record_uuid);
        let tx = reconstitute_transaction(sourced).expect("valid sourced row");
        assert_eq!(tx.source().map(TransactionSource::id), Some(record_uuid));
        assert_eq!(
            tx.source().map(TransactionSource::type_str),
            Some("recurring_record")
        );

        let unsourced = reconstitute_transaction(valid_tx_row()).expect("valid row");
        assert_eq!(unsourced.source(), None);

        let mut unknown_type = valid_tx_row();
        unknown_type.source_type = Some("mystery".to_owned());
        unknown_type.source_id = Some(Uuid::now_v7());
        let mut non_v7_id = valid_tx_row();
        non_v7_id.source_type = Some("goal_contribution".to_owned());
        non_v7_id.source_id = Some(Uuid::new_v4());
        let mut half_set = valid_tx_row();
        half_set.source_type = Some("recurring_record".to_owned());
        for corrupt in [unknown_type, non_v7_id, half_set] {
            assert!(matches!(
                reconstitute_transaction(corrupt),
                Err(DomainError::Internal { .. })
            ));
        }
    }

    #[test]
    fn build_list_keyset_query_uses_parameterized_filters_and_never_offset() {
        let now = Utc::now().trunc_subsecs(6);
        let filter = TransactionListFilter {
            cursor: Some((now, TransactionId::now_v7())),
            fetch_limit: 99,
            category_id: Some(CategoryId::new_v4()),
            account_id: Some(AccountId::new_v4()),
            kind: Some(TransactionKind::Expense),
            from: Some(now),
            to: Some(now),
            include_audit: false,
            scoped_to_member_id: Some(MemberId::new_v4()),
        };

        let qb = build_list_keyset_query(FamilyId::new_v4(), &filter);
        let sql_str = qb.sql();
        let sql = sql_str.as_str();

        assert!(!sql.contains("OFFSET"));
        assert!(sql.contains("WHERE t.family_id = $1 AND t.deleted_at IS NULL"));
        assert!(sql.contains("AND (t.occurred_at, t.id) < ($2, $3)"));
        assert!(sql.contains("AND t.category_id = $4"));
        assert!(sql.contains("AND (t.source_account_id = $5 OR t.destination_account_id = $6)"));
        assert!(sql.contains("AND t.kind = $7"));
        assert!(sql.contains("AND t.occurred_at >= $8"));
        assert!(sql.contains("AND t.occurred_at <= $9"));
        assert!(sql.contains("AND t.kind <> 'reversal'"));
        assert!(sql.contains("AND (t.recorded_by = $10 OR EXISTS"));
        assert!(sql.contains("AND pa.owner_member_id = $11"));
        assert!(sql.contains("ORDER BY t.occurred_at DESC, t.id DESC LIMIT $12"));
    }

    #[test]
    fn build_list_keyset_query_omits_audit_filter_when_include_audit_is_true() {
        let filter = TransactionListFilter {
            fetch_limit: 0,
            include_audit: true,
            ..TransactionListFilter::default()
        };

        let qb = build_list_keyset_query(FamilyId::new_v4(), &filter);
        let sql_str = qb.sql();
        let sql = sql_str.as_str();

        assert!(!sql.contains("OFFSET"));
        assert!(!sql.contains("t.kind <> 'reversal'"));
        assert!(!sql.contains("NOT EXISTS"));
        assert!(sql.contains("ORDER BY t.occurred_at DESC, t.id DESC LIMIT $2"));
    }
}
