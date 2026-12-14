//! Aurora DSQL persistence helpers for `RecurringPaymentRecord` writes and keyset queries
//! (`RC-22..33`).

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::{PgConnection, PgPool, Postgres, Transaction, types::Decimal};
use tracing::warn;
use uuid::Uuid;

use domain::{
    accounts::AccountKind,
    errors::DomainError,
    events::DomainEvent,
    ledger::{AccountAccess, Category},
    recurring::{
        RecordIdempotencyPayload, RecordListFilter, RecordPaymentOutcome, RecurringPayment,
        RecurringPaymentRecord, RecurringPaymentRecordParams,
    },
    shared_kernel::{
        AccountId, CategoryId, FamilyId, MemberId, RecurringPaymentId, RecurringPaymentRecordId,
        TransactionId,
    },
};

use super::category_repository::{CategoryRow, reconstitute_category};
use super::loan_repository::{TxFailure, finish_tx, internal_err};
use super::recurring_payment_repository::{
    lock_recurring_payment, not_found, parse_currency, parse_positive, update_recurring_row,
};

/// Column list shared by every `recurring_payment_records` read mapped onto [`RecordRow`].
macro_rules! record_columns {
    () => {
        "id, recurring_payment_id, family_id, actual_amount_value, actual_amount_currency, \
         paid_date, payment_account_id, category_id, recorded_by, prev_next_due_date, \
         linked_transaction_id, idempotency_key, created_at, reversed_at, reversed_by, \
         reversal_transaction_id, ledger_attempts, ledger_failed_at"
    };
}
pub(super) use record_columns;

const PG_UNIQUE_VIOLATION: &str = "23505";
const MAX_LIST_FETCH_LIMIT: u32 = 51;

const SELECT_BY_IDEMPOTENCY_SQL: &str = concat!(
    "SELECT ",
    record_columns!(),
    " FROM recurring_payment_records WHERE family_id = $1 AND idempotency_key = $2"
);

const LOCK_ACCOUNT_SQL: &str = "\
    SELECT id, owner_member_id, kind, currency, deleted_at \
    FROM payment_accounts \
    WHERE family_id = $1 AND id = $2 \
    FOR KEY SHARE";

/// The item's category, soft-deleted included (the aggregate reports a deleted one).
const LOCK_CATEGORY_SQL: &str = "\
    SELECT id, family_id, name, kind, icon, color, deleted_at \
    FROM ledger_categories \
    WHERE id = $1 AND (family_id = $2 OR family_id IS NULL) \
    FOR KEY SHARE";

const INSERT_RECORD_SQL: &str = "\
    INSERT INTO recurring_payment_records ( \
        id, recurring_payment_id, family_id, actual_amount_value, actual_amount_currency, \
        paid_date, payment_account_id, category_id, recorded_by, prev_next_due_date, \
        linked_transaction_id, idempotency_key, created_at, reversed_at, reversed_by, \
        reversal_transaction_id, ledger_attempts, last_republished_at, ledger_failed_at \
    ) VALUES ( \
        $1, $2, $3, $4, $5, \
        $6, $7, $8, $9, $10, \
        $11, $12, $13, $14, $15, \
        $16, $17, NULL, $18 \
    )";

const LIST_RECORDS_HEAD_SQL: &str = concat!(
    "SELECT ",
    record_columns!(),
    " FROM recurring_payment_records \
      WHERE family_id = $1 AND recurring_payment_id = $2 \
      ORDER BY id DESC \
      LIMIT $3"
);

const LIST_RECORDS_AFTER_CURSOR_SQL: &str = concat!(
    "SELECT ",
    record_columns!(),
    " FROM recurring_payment_records \
      WHERE family_id = $1 AND recurring_payment_id = $2 AND id < $3 \
      ORDER BY id DESC \
      LIMIT $4"
);

const SELECT_RECORD_BY_ID_SQL: &str = concat!(
    "SELECT ",
    record_columns!(),
    " FROM recurring_payment_records \
      WHERE family_id = $1 AND recurring_payment_id = $2 AND id = $3"
);

const SELECT_LATEST_NON_REVERSED_ID_SQL: &str = "\
    SELECT id \
    FROM recurring_payment_records \
    WHERE family_id = $1 AND recurring_payment_id = $2 AND reversed_at IS NULL \
    ORDER BY id DESC \
    LIMIT 1";

const MARK_RECORD_REVERSED_SQL: &str = "\
    UPDATE recurring_payment_records \
    SET reversed_at = $4, reversed_by = $5 \
    WHERE family_id = $1 AND recurring_payment_id = $2 AND id = $3 AND reversed_at IS NULL";

/// `RC-33`: first store wins and resets the sweep bookkeeping for the next step.
const LINK_RECORD_TRANSACTION_SQL: &str = "\
    UPDATE recurring_payment_records \
    SET linked_transaction_id = $3, ledger_attempts = 0, last_republished_at = NULL, \
        ledger_failed_at = NULL \
    WHERE family_id = $1 AND id = $2 AND linked_transaction_id IS NULL";

/// `RC-33`: as [`LINK_RECORD_TRANSACTION_SQL`], for the `Reversal` row.
const LINK_RECORD_REVERSAL_TRANSACTION_SQL: &str = "\
    UPDATE recurring_payment_records \
    SET reversal_transaction_id = $3, ledger_attempts = 0, last_republished_at = NULL, \
        ledger_failed_at = NULL \
    WHERE family_id = $1 AND id = $2 AND reversal_transaction_id IS NULL";

const RECORD_EXISTS_SQL: &str = "\
    SELECT EXISTS (SELECT 1 FROM recurring_payment_records WHERE family_id = $1 AND id = $2)";

pub(super) struct RecordAttempt<'a> {
    pub family_id: FamilyId,
    pub recurring_payment_id: RecurringPaymentId,
    pub idempotency_key: Uuid,
    pub expected: &'a RecordIdempotencyPayload,
}

#[derive(Debug, Clone, Copy)]
enum LinkStep {
    Record,
    Reversal,
}

type RecordResult = (RecordPaymentOutcome, Vec<DomainEvent>);

#[derive(sqlx::FromRow)]
pub(super) struct RecordRow {
    id: Uuid,
    recurring_payment_id: Uuid,
    family_id: Uuid,
    actual_amount_value: Decimal,
    actual_amount_currency: String,
    paid_date: NaiveDate,
    payment_account_id: Uuid,
    category_id: Uuid,
    recorded_by: Uuid,
    prev_next_due_date: Option<NaiveDate>,
    linked_transaction_id: Option<Uuid>,
    idempotency_key: Uuid,
    created_at: DateTime<Utc>,
    reversed_at: Option<DateTime<Utc>>,
    reversed_by: Option<Uuid>,
    reversal_transaction_id: Option<Uuid>,
    ledger_attempts: i16,
    ledger_failed_at: Option<DateTime<Utc>>,
}

#[derive(sqlx::FromRow)]
struct AccountRow {
    id: Uuid,
    owner_member_id: Uuid,
    kind: String,
    currency: String,
    deleted_at: Option<DateTime<Utc>>,
}

pub(super) async fn attempt_record_payment<F>(
    pool: &PgPool,
    params: &RecordAttempt<'_>,
    op: &F,
) -> Result<Result<RecordResult, DomainError>, sqlx::Error>
where
    F: Fn(
        &mut RecurringPayment,
        &AccountAccess,
        &Category,
    ) -> Result<(RecurringPaymentRecord, Vec<DomainEvent>), DomainError>,
{
    let mut tx = pool.begin().await?;
    let result = run_record_payment(&mut tx, params, op).await;
    finish_record_tx(pool, tx, params, result).await
}

pub(super) async fn attempt_reverse_record<F>(
    pool: &PgPool,
    family_id: FamilyId,
    id: RecurringPaymentId,
    record_id: RecurringPaymentRecordId,
    op: &F,
) -> Result<Result<(RecurringPaymentRecord, Vec<DomainEvent>), DomainError>, sqlx::Error>
where
    F: Fn(
        &mut RecurringPayment,
        &mut RecurringPaymentRecord,
        Option<RecurringPaymentRecordId>,
        &AccountAccess,
    ) -> Result<Vec<DomainEvent>, DomainError>,
{
    let mut tx = pool.begin().await?;
    let result = run_reverse_record(&mut tx, family_id, id, record_id, op).await;
    finish_tx(tx, result).await
}

pub(super) async fn fetch_records_keyset(
    pool: &PgPool,
    family_id: FamilyId,
    id: RecurringPaymentId,
    filter: RecordListFilter,
) -> Result<Vec<RecurringPaymentRecord>, DomainError> {
    let mut tx = pool
        .begin_with("BEGIN READ ONLY")
        .await
        .map_err(|err| internal_err("Failed to begin read-only recurring records list tx", err))?;
    let fetch_limit = i64::from(filter.fetch_limit.clamp(1, MAX_LIST_FETCH_LIMIT));
    let rows = match filter.cursor {
        Some(cursor) => {
            sqlx::query_as::<_, RecordRow>(LIST_RECORDS_AFTER_CURSOR_SQL)
                .bind(family_id.into_inner())
                .bind(id.into_inner())
                .bind(cursor.into_inner())
                .bind(fetch_limit)
                .fetch_all(&mut *tx)
                .await
        }
        None => {
            sqlx::query_as::<_, RecordRow>(LIST_RECORDS_HEAD_SQL)
                .bind(family_id.into_inner())
                .bind(id.into_inner())
                .bind(fetch_limit)
                .fetch_all(&mut *tx)
                .await
        }
    }
    .map_err(|err| internal_err("Failed to list recurring_payment_records rows", err))?;
    tx.commit()
        .await
        .map_err(|err| internal_err("Failed to commit read-only recurring records list tx", err))?;
    rows.into_iter().map(reconstitute_record).collect()
}

pub(super) async fn attempt_link_record_transaction(
    pool: &PgPool,
    family_id: FamilyId,
    record_id: RecurringPaymentRecordId,
    transaction_id: TransactionId,
) -> Result<(), sqlx::Error> {
    attempt_link_step(
        pool,
        LINK_RECORD_TRANSACTION_SQL,
        LinkStep::Record,
        (family_id, record_id, transaction_id),
    )
    .await
}

pub(super) async fn attempt_link_record_reversal_transaction(
    pool: &PgPool,
    family_id: FamilyId,
    record_id: RecurringPaymentRecordId,
    reversal_transaction_id: TransactionId,
) -> Result<(), sqlx::Error> {
    attempt_link_step(
        pool,
        LINK_RECORD_REVERSAL_TRANSACTION_SQL,
        LinkStep::Reversal,
        (family_id, record_id, reversal_transaction_id),
    )
    .await
}

/// Runs one idempotent link `UPDATE`; when it touches 0 rows and the record does not exist in
/// the family, logs a warning (the message is still acknowledged).
async fn attempt_link_step(
    pool: &PgPool,
    sql: &'static str,
    step: LinkStep,
    (family_id, record_id, transaction_id): (FamilyId, RecurringPaymentRecordId, TransactionId),
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    let result = sqlx::query(sql)
        .bind(family_id.into_inner())
        .bind(record_id.into_inner())
        .bind(transaction_id.into_inner())
        .execute(&mut *tx)
        .await?;
    let exists = if result.rows_affected() == 0 {
        sqlx::query_scalar::<_, bool>(RECORD_EXISTS_SQL)
            .bind(family_id.into_inner())
            .bind(record_id.into_inner())
            .fetch_one(&mut *tx)
            .await?
    } else {
        true
    };
    tx.commit().await?;
    if !exists {
        warn!(
            %family_id,
            %record_id,
            %transaction_id,
            ?step,
            "ledger link for unknown recurring payment record acknowledged without effect"
        );
    }
    Ok(())
}

async fn run_record_payment<F>(
    conn: &mut PgConnection,
    params: &RecordAttempt<'_>,
    op: &F,
) -> Result<RecordResult, TxFailure>
where
    F: Fn(
        &mut RecurringPayment,
        &AccountAccess,
        &Category,
    ) -> Result<(RecurringPaymentRecord, Vec<DomainEvent>), DomainError>,
{
    if let Some(row) =
        fetch_record_by_idempotency(conn, params.family_id, params.idempotency_key).await?
    {
        let existing = reconstitute_record(row)?;
        existing.verify_idempotent_replay(params.expected)?;
        return Ok((RecordPaymentOutcome::Replayed(existing), Vec::new()));
    }

    let mut item =
        lock_recurring_payment(conn, params.family_id, params.recurring_payment_id).await?;
    let account = lock_account(conn, params.family_id, item.payment_account_id()).await?;
    let category = lock_category(conn, params.family_id, item.category_id()).await?;
    let (record, events) = op(&mut item, &account, &category)?;
    update_recurring_row(conn, &item).await?;
    insert_record_row(conn, &record).await?;
    Ok((RecordPaymentOutcome::Created(record), events))
}

async fn run_reverse_record<F>(
    conn: &mut PgConnection,
    family_id: FamilyId,
    id: RecurringPaymentId,
    record_id: RecurringPaymentRecordId,
    op: &F,
) -> Result<(RecurringPaymentRecord, Vec<DomainEvent>), TxFailure>
where
    F: Fn(
        &mut RecurringPayment,
        &mut RecurringPaymentRecord,
        Option<RecurringPaymentRecordId>,
        &AccountAccess,
    ) -> Result<Vec<DomainEvent>, DomainError>,
{
    let mut item = lock_recurring_payment(conn, family_id, id).await?;
    let row = sqlx::query_as::<_, RecordRow>(SELECT_RECORD_BY_ID_SQL)
        .bind(family_id.into_inner())
        .bind(id.into_inner())
        .bind(record_id.into_inner())
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| not_found(id))?;
    let mut record = reconstitute_record(row)?;
    let latest_id = fetch_latest_non_reversed_id(conn, family_id, id).await?;
    let account = lock_account(conn, family_id, record.payment_account_id()).await?;
    let events = op(&mut item, &mut record, latest_id, &account)?;
    update_recurring_row(conn, &item).await?;
    mark_record_reversed_row(conn, &record).await?;
    Ok((record, events))
}

async fn fetch_latest_non_reversed_id(
    conn: &mut PgConnection,
    family_id: FamilyId,
    id: RecurringPaymentId,
) -> Result<Option<RecurringPaymentRecordId>, TxFailure> {
    let raw = sqlx::query_scalar::<_, Uuid>(SELECT_LATEST_NON_REVERSED_ID_SQL)
        .bind(family_id.into_inner())
        .bind(id.into_inner())
        .fetch_optional(conn)
        .await?;
    raw.map(|raw| {
        RecurringPaymentRecordId::try_from_uuid(raw)
            .map_err(|err| TxFailure::Domain(internal_err("Invalid latest record id", err)))
    })
    .transpose()
}

async fn mark_record_reversed_row(
    conn: &mut PgConnection,
    record: &RecurringPaymentRecord,
) -> Result<(), TxFailure> {
    let result = sqlx::query(MARK_RECORD_REVERSED_SQL)
        .bind(record.family_id().into_inner())
        .bind(record.recurring_payment_id().into_inner())
        .bind(record.id().into_inner())
        .bind(record.reversed_at())
        .bind(record.reversed_by().map(MemberId::into_inner))
        .execute(conn)
        .await?;
    if result.rows_affected() != 1 {
        return Err(TxFailure::Domain(DomainError::Internal {
            message: "Recurring record reversal update affected zero rows".to_owned(),
        }));
    }
    Ok(())
}

async fn lock_account(
    conn: &mut PgConnection,
    family_id: FamilyId,
    account_id: AccountId,
) -> Result<AccountAccess, TxFailure> {
    let row = sqlx::query_as::<_, AccountRow>(LOCK_ACCOUNT_SQL)
        .bind(family_id.into_inner())
        .bind(account_id.into_inner())
        .fetch_optional(conn)
        .await?
        .ok_or(DomainError::AccountNotFound { account_id })?;
    Ok(reconstitute_account(row)?)
}

async fn lock_category(
    conn: &mut PgConnection,
    family_id: FamilyId,
    category_id: CategoryId,
) -> Result<Category, TxFailure> {
    let row = sqlx::query_as::<_, CategoryRow>(LOCK_CATEGORY_SQL)
        .bind(category_id.into_inner())
        .bind(family_id.into_inner())
        .fetch_optional(conn)
        .await?
        .ok_or(DomainError::CategoryNotFound { category_id })?;
    Ok(reconstitute_category(row)?)
}

async fn fetch_record_by_idempotency(
    conn: &mut PgConnection,
    family_id: FamilyId,
    idempotency_key: Uuid,
) -> Result<Option<RecordRow>, sqlx::Error> {
    sqlx::query_as::<_, RecordRow>(SELECT_BY_IDEMPOTENCY_SQL)
        .bind(family_id.into_inner())
        .bind(idempotency_key)
        .fetch_optional(conn)
        .await
}

async fn insert_record_row(
    conn: &mut PgConnection,
    record: &RecurringPaymentRecord,
) -> Result<(), TxFailure> {
    let result = sqlx::query(INSERT_RECORD_SQL)
        .bind(record.id().into_inner())
        .bind(record.recurring_payment_id().into_inner())
        .bind(record.family_id().into_inner())
        .bind(record.actual_amount().amount())
        .bind(record.actual_amount().currency().as_str())
        .bind(record.paid_date())
        .bind(record.payment_account_id().into_inner())
        .bind(record.category_id().into_inner())
        .bind(record.recorded_by().into_inner())
        .bind(record.prev_next_due_date())
        .bind(
            record
                .linked_transaction_id()
                .map(TransactionId::into_inner),
        )
        .bind(record.idempotency_key())
        .bind(record.created_at())
        .bind(record.reversed_at())
        .bind(record.reversed_by().map(MemberId::into_inner))
        .bind(
            record
                .reversal_transaction_id()
                .map(TransactionId::into_inner),
        )
        .bind(ledger_attempts_to_sql(record.ledger_attempts()))
        .bind(record.ledger_failed_at())
        .execute(conn)
        .await;
    match result {
        Ok(_) => Ok(()),
        Err(err) if is_unique_violation(&err) => Err(TxFailure::UniqueViolation(err)),
        Err(err) => Err(TxFailure::Db(err)),
    }
}

async fn finish_record_tx(
    pool: &PgPool,
    tx: Transaction<'_, Postgres>,
    params: &RecordAttempt<'_>,
    result: Result<RecordResult, TxFailure>,
) -> Result<Result<RecordResult, DomainError>, sqlx::Error> {
    match result {
        Ok(value) => match tx.commit().await {
            Ok(()) => Ok(Ok(value)),
            Err(err) if is_unique_violation(&err) => {
                resolve_idempotent_race(pool, params, err).await
            }
            Err(err) => Err(err),
        },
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

/// A concurrent request with the same key committed first: replay it (or report the conflict).
async fn resolve_idempotent_race(
    pool: &PgPool,
    params: &RecordAttempt<'_>,
    original_err: sqlx::Error,
) -> Result<Result<RecordResult, DomainError>, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN READ ONLY").await?;
    let row =
        fetch_record_by_idempotency(&mut tx, params.family_id, params.idempotency_key).await?;
    tx.commit().await?;
    let Some(row) = row else {
        return Err(original_err);
    };
    let existing = match reconstitute_record(row) {
        Ok(record) => record,
        Err(err) => return Ok(Err(err)),
    };
    Ok(existing
        .verify_idempotent_replay(params.expected)
        .map(|()| (RecordPaymentOutcome::Replayed(existing), Vec::new())))
}

fn is_unique_violation(err: &sqlx::Error) -> bool {
    matches!(
        err,
        sqlx::Error::Database(db_err) if db_err.code().as_deref() == Some(PG_UNIQUE_VIOLATION)
    )
}

/// `ledger_attempts` is `SMALLINT`; the counter never exceeds `MAX_LEDGER_ATTEMPTS`.
fn ledger_attempts_to_sql(attempts: u16) -> i16 {
    i16::try_from(attempts).unwrap_or(i16::MAX)
}

fn reconstitute_account(row: AccountRow) -> Result<AccountAccess, DomainError> {
    let kind = AccountKind::try_from(row.kind.as_str())
        .map_err(|err| internal_err("Invalid persisted account kind", err))?;
    Ok(AccountAccess {
        account_id: AccountId::try_from_uuid(row.id)
            .map_err(|err| internal_err("Invalid persisted account id", err))?,
        owner_member_id: MemberId::try_from_uuid(row.owner_member_id)
            .map_err(|err| internal_err("Invalid persisted account owner_member_id", err))?,
        kind,
        currency: parse_currency(&row.currency)?,
        is_deleted: row.deleted_at.is_some(),
    })
}

fn parse_optional_tx_id(
    raw: Option<Uuid>,
    context: &'static str,
) -> Result<Option<TransactionId>, DomainError> {
    raw.map(TransactionId::try_from_uuid)
        .transpose()
        .map_err(|err| internal_err(context, err))
}

pub(super) fn reconstitute_record(row: RecordRow) -> Result<RecurringPaymentRecord, DomainError> {
    let actual_amount = parse_positive(
        row.actual_amount_value,
        &row.actual_amount_currency,
        "actual_amount",
    )?;
    let ledger_attempts = u16::try_from(row.ledger_attempts)
        .map_err(|err| internal_err("Invalid persisted ledger_attempts", err))?;
    Ok(RecurringPaymentRecord::reconstitute(
        RecurringPaymentRecordParams {
            id: RecurringPaymentRecordId::try_from_uuid(row.id)
                .map_err(|err| internal_err("Invalid persisted recurring record id", err))?,
            recurring_payment_id: RecurringPaymentId::try_from_uuid(row.recurring_payment_id)
                .map_err(|err| internal_err("Invalid persisted recurring_payment_id", err))?,
            family_id: FamilyId::try_from_uuid(row.family_id)
                .map_err(|err| internal_err("Invalid persisted record family_id", err))?,
            actual_amount,
            paid_date: row.paid_date,
            payment_account_id: AccountId::try_from_uuid(row.payment_account_id)
                .map_err(|err| internal_err("Invalid persisted record payment_account_id", err))?,
            category_id: CategoryId::try_from_uuid(row.category_id)
                .map_err(|err| internal_err("Invalid persisted record category_id", err))?,
            recorded_by: MemberId::try_from_uuid(row.recorded_by)
                .map_err(|err| internal_err("Invalid persisted record recorded_by", err))?,
            prev_next_due_date: row.prev_next_due_date,
            linked_transaction_id: parse_optional_tx_id(
                row.linked_transaction_id,
                "Invalid persisted record linked_transaction_id",
            )?,
            idempotency_key: row.idempotency_key,
            created_at: row.created_at,
            reversed_at: row.reversed_at,
            reversed_by: row
                .reversed_by
                .map(MemberId::try_from_uuid)
                .transpose()
                .map_err(|err| internal_err("Invalid persisted record reversed_by", err))?,
            reversal_transaction_id: parse_optional_tx_id(
                row.reversal_transaction_id,
                "Invalid persisted record reversal_transaction_id",
            )?,
            ledger_attempts,
            ledger_failed_at: row.ledger_failed_at,
        },
    ))
}

#[cfg(test)]
mod tests {
    use domain::recurring::RecordLedgerStatus;

    use super::*;

    fn valid_record_row() -> RecordRow {
        RecordRow {
            id: Uuid::now_v7(),
            recurring_payment_id: Uuid::new_v4(),
            family_id: Uuid::new_v4(),
            actual_amount_value: Decimal::new(4_500, 2),
            actual_amount_currency: "EUR ".to_owned(),
            paid_date: NaiveDate::from_ymd_opt(2026, 12, 10).unwrap(),
            payment_account_id: Uuid::new_v4(),
            category_id: Uuid::new_v4(),
            recorded_by: Uuid::new_v4(),
            prev_next_due_date: None,
            linked_transaction_id: None,
            idempotency_key: Uuid::new_v4(),
            created_at: Utc::now(),
            reversed_at: None,
            reversed_by: None,
            reversal_transaction_id: None,
            ledger_attempts: 0,
            ledger_failed_at: None,
        }
    }

    #[test]
    fn reconstitute_record_trims_currency_and_derives_ledger_status() {
        let record = reconstitute_record(valid_record_row()).expect("valid row");
        assert_eq!(record.actual_amount().currency().as_str(), "EUR");
        assert_eq!(record.ledger_status(), RecordLedgerStatus::Pending);

        let mut failed = valid_record_row();
        failed.ledger_attempts = 8;
        failed.ledger_failed_at = Some(Utc::now());
        let failed = reconstitute_record(failed).expect("failed row");
        assert_eq!(failed.ledger_status(), RecordLedgerStatus::Failed);
    }

    #[test]
    fn reconstitute_record_rejects_v4_id_and_negative_attempts() {
        let mut bad_id = valid_record_row();
        bad_id.id = Uuid::new_v4();
        let mut bad_attempts = valid_record_row();
        bad_attempts.ledger_attempts = -1;
        for row in [bad_id, bad_attempts] {
            assert!(matches!(
                reconstitute_record(row),
                Err(DomainError::Internal { .. })
            ));
        }
    }
}
