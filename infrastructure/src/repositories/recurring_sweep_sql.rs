//! Bounded reconciliation-sweep claim on `recurring_payment_records` (`RC-34`).
//!
//! One OCC transaction per claim, covering both ledger steps of a record: an unlinked record
//! (reversed or not) needs its `expense` row; a linked, reversed record without a reversal row
//! needs its `Reversal` row. First every candidate that already used [`MAX_LEDGER_ATTEMPTS`]
//! republishes is marked `ledger_failed_at = now` (not republished), then up to `limit` other
//! candidates are claimed in `last_republished_at ASC NULLS FIRST, created_at, id` order with
//! `ledger_attempts += 1`, `last_republished_at = now`. Every write is a tenant-qualified
//! `UPDATE … WHERE family_id = $1 AND id = $2`.

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use domain::{
    errors::DomainError,
    recurring::{MAX_LEDGER_ATTEMPTS, PendingRecordLedgerization, RecordSweepClaim, RecurringName},
    shared_kernel::{FamilyId, RecurringPaymentRecordId},
};

use super::loan_repository::{TxFailure, finish_tx, internal_err};
use super::recurring_record_sql::{RecordRow, reconstitute_record, record_columns};

const MAX_SWEEP_SCAN_LIMIT: u32 = 500;

/// Records whose current ledger step is still missing, created (`expense` step) or reversed
/// (`Reversal` step) at or before `$1`.
macro_rules! pending_step_predicate {
    () => {
        "ledger_failed_at IS NULL \
         AND ((linked_transaction_id IS NULL AND created_at <= $1) \
           OR (linked_transaction_id IS NOT NULL AND reversed_at IS NOT NULL \
               AND reversal_transaction_id IS NULL AND reversed_at <= $1))"
    };
}

const FIND_EXHAUSTED_SQL: &str = concat!(
    "SELECT family_id, id \
     FROM recurring_payment_records \
     WHERE ",
    pending_step_predicate!(),
    " AND ledger_attempts >= $2 \
     ORDER BY created_at ASC, id ASC \
     LIMIT $3"
);

const CLAIM_PENDING_SQL: &str = concat!(
    "SELECT c.*, r.name AS recurring_payment_name \
     FROM (SELECT ",
    record_columns!(),
    ", last_republished_at \
       FROM recurring_payment_records \
       WHERE ",
    pending_step_predicate!(),
    " AND ledger_attempts < $2 \
       ORDER BY last_republished_at ASC NULLS FIRST, created_at ASC, id ASC \
       LIMIT $3) AS c \
     JOIN recurring_payments r ON r.family_id = c.family_id AND r.id = c.recurring_payment_id \
     ORDER BY c.last_republished_at ASC NULLS FIRST, c.created_at ASC, c.id ASC"
);

const MARK_LEDGER_FAILED_SQL: &str = "\
    UPDATE recurring_payment_records \
    SET ledger_failed_at = $3 \
    WHERE family_id = $1 AND id = $2 AND ledger_failed_at IS NULL";

const RECORD_REPUBLISH_SQL: &str = "\
    UPDATE recurring_payment_records \
    SET ledger_attempts = ledger_attempts + 1, last_republished_at = $3 \
    WHERE family_id = $1 AND id = $2";

/// Shared bind values of one sweep claim.
#[derive(Debug, Clone, Copy)]
pub(super) struct SweepScan {
    pub now: DateTime<Utc>,
    pub cutoff: DateTime<Utc>,
    pub limit: u32,
}

#[derive(sqlx::FromRow)]
struct PendingRecordRow {
    #[sqlx(flatten)]
    record: RecordRow,
    recurring_payment_name: String,
}

pub(super) async fn attempt_claim_pending_ledgerization(
    pool: &PgPool,
    scan: SweepScan,
) -> Result<Result<RecordSweepClaim, DomainError>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let result = run_claim_pending_ledgerization(&mut tx, scan).await;
    finish_tx(tx, result).await
}

async fn run_claim_pending_ledgerization(
    conn: &mut PgConnection,
    scan: SweepScan,
) -> Result<RecordSweepClaim, TxFailure> {
    let newly_failed = mark_exhausted(conn, scan).await?;
    let rows = sqlx::query_as::<_, PendingRecordRow>(CLAIM_PENDING_SQL)
        .bind(scan.cutoff)
        .bind(max_attempts_sql())
        .bind(scan_limit_sql(scan.limit))
        .fetch_all(&mut *conn)
        .await?;
    let mut claim = RecordSweepClaim {
        newly_failed,
        ..RecordSweepClaim::default()
    };
    for row in rows {
        let name = RecurringName::try_new(row.recurring_payment_name)
            .map_err(|err| internal_err("Invalid persisted recurring name on record", err))?;
        let record = reconstitute_record(row.record)?;
        sqlx::query(RECORD_REPUBLISH_SQL)
            .bind(record.family_id().into_inner())
            .bind(record.id().into_inner())
            .bind(scan.now)
            .execute(&mut *conn)
            .await?;
        if record.linked_transaction_id().is_none() {
            claim.recorded.push(PendingRecordLedgerization {
                record,
                recurring_payment_name: name,
            });
        } else {
            claim.reversed.push(record);
        }
    }
    Ok(claim)
}

/// Marks candidates whose current ledger step used up its republishes as failed (`RC-34`).
async fn mark_exhausted(
    conn: &mut PgConnection,
    scan: SweepScan,
) -> Result<Vec<RecurringPaymentRecordId>, TxFailure> {
    let rows = sqlx::query_as::<_, (Uuid, Uuid)>(FIND_EXHAUSTED_SQL)
        .bind(scan.cutoff)
        .bind(max_attempts_sql())
        .bind(scan_limit_sql(scan.limit))
        .fetch_all(&mut *conn)
        .await?;
    let mut failed = Vec::with_capacity(rows.len());
    for (raw_family_id, raw_record_id) in rows {
        let family_id = FamilyId::try_from_uuid(raw_family_id)
            .map_err(|err| internal_err("Invalid persisted record family_id", err))?;
        let record_id = RecurringPaymentRecordId::try_from_uuid(raw_record_id)
            .map_err(|err| internal_err("Invalid persisted recurring record id", err))?;
        sqlx::query(MARK_LEDGER_FAILED_SQL)
            .bind(family_id.into_inner())
            .bind(record_id.into_inner())
            .bind(scan.now)
            .execute(&mut *conn)
            .await?;
        failed.push(record_id);
    }
    Ok(failed)
}

fn max_attempts_sql() -> i16 {
    i16::try_from(MAX_LEDGER_ATTEMPTS).unwrap_or(i16::MAX)
}

fn scan_limit_sql(limit: u32) -> i64 {
    i64::from(limit.clamp(1, MAX_SWEEP_SCAN_LIMIT))
}
