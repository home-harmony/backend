//! Bounded reconciliation-sweep claims on `debt_loan_payments` (`LN-21`, `LN-31`, `LN-51`).
//!
//! One OCC transaction per claim: first every candidate that already used
//! [`MAX_LEDGER_ATTEMPTS`] republishes is marked `ledger_failed_at = now` (not republished),
//! then up to `limit` other candidates are claimed in `last_republished_at ASC NULLS FIRST,
//! created_at, id` order with `ledger_attempts += 1`, `last_republished_at = now`. Every write is
//! a tenant-qualified `UPDATE … WHERE family_id = $1 AND id = $2`.

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use domain::{
    debt::{
        LedgerSweepClaim, LoanName, LoanPayment, MAX_LEDGER_ATTEMPTS, PendingLedgerizationPayment,
    },
    errors::DomainError,
    shared_kernel::{FamilyId, LoanPaymentId},
};

use super::loan_payment_sql::{LoanPaymentRow, payment_columns, reconstitute_loan_payment};
use super::loan_repository::{TxFailure, finish_tx, internal_err};

const MAX_SWEEP_SCAN_LIMIT: u32 = 500;

const FIND_EXHAUSTED_PENDING_LEDGER_SQL: &str = "\
    SELECT family_id, id \
    FROM debt_loan_payments \
    WHERE linked_transaction_id IS NULL AND ledger_failed_at IS NULL \
      AND created_at <= $1 AND ledger_attempts >= $2 \
    ORDER BY created_at ASC, id ASC \
    LIMIT $3";

const CLAIM_PENDING_LEDGER_SQL: &str = concat!(
    "SELECT c.*, l.name AS loan_name \
     FROM (SELECT ",
    payment_columns!(),
    ", last_republished_at \
       FROM debt_loan_payments \
       WHERE linked_transaction_id IS NULL AND ledger_failed_at IS NULL \
         AND created_at <= $1 AND ledger_attempts < $2 \
       ORDER BY last_republished_at ASC NULLS FIRST, created_at ASC, id ASC \
       LIMIT $3) AS c \
     JOIN debt_loans l ON l.family_id = c.family_id AND l.id = c.loan_id \
     ORDER BY c.last_republished_at ASC NULLS FIRST, c.created_at ASC, c.id ASC"
);

const FIND_EXHAUSTED_PENDING_REVERSAL_SQL: &str = "\
    SELECT family_id, id \
    FROM debt_loan_payments \
    WHERE reversal_transaction_id IS NULL AND ledger_failed_at IS NULL \
      AND reversed_at IS NOT NULL AND linked_transaction_id IS NOT NULL \
      AND reversed_at <= $1 AND ledger_attempts >= $2 \
    ORDER BY created_at ASC, id ASC \
    LIMIT $3";

const CLAIM_PENDING_REVERSAL_SQL: &str = concat!(
    "SELECT ",
    payment_columns!(),
    " FROM debt_loan_payments \
      WHERE reversal_transaction_id IS NULL AND ledger_failed_at IS NULL \
        AND reversed_at IS NOT NULL AND linked_transaction_id IS NOT NULL \
        AND reversed_at <= $1 AND ledger_attempts < $2 \
      ORDER BY last_republished_at ASC NULLS FIRST, created_at ASC, id ASC \
      LIMIT $3"
);

const MARK_LEDGER_FAILED_SQL: &str = "\
    UPDATE debt_loan_payments \
    SET ledger_failed_at = $3 \
    WHERE family_id = $1 AND id = $2 AND ledger_failed_at IS NULL";

const RECORD_REPUBLISH_SQL: &str = "\
    UPDATE debt_loan_payments \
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
struct PendingLoanPaymentRow {
    #[sqlx(flatten)]
    payment: LoanPaymentRow,
    loan_name: String,
}

pub(super) async fn attempt_claim_pending_ledgerization(
    pool: &PgPool,
    scan: SweepScan,
) -> Result<Result<LedgerSweepClaim<PendingLedgerizationPayment>, DomainError>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let result = run_claim_pending_ledgerization(&mut tx, scan).await;
    finish_tx(tx, result).await
}

pub(super) async fn attempt_claim_pending_reversal_ledgerization(
    pool: &PgPool,
    scan: SweepScan,
) -> Result<Result<LedgerSweepClaim<LoanPayment>, DomainError>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let result = run_claim_pending_reversal_ledgerization(&mut tx, scan).await;
    finish_tx(tx, result).await
}

async fn run_claim_pending_ledgerization(
    conn: &mut PgConnection,
    scan: SweepScan,
) -> Result<LedgerSweepClaim<PendingLedgerizationPayment>, TxFailure> {
    let newly_failed = mark_exhausted(conn, FIND_EXHAUSTED_PENDING_LEDGER_SQL, scan).await?;
    let rows = sqlx::query_as::<_, PendingLoanPaymentRow>(CLAIM_PENDING_LEDGER_SQL)
        .bind(scan.cutoff)
        .bind(max_attempts_sql())
        .bind(scan_limit_sql(scan.limit))
        .fetch_all(&mut *conn)
        .await?;
    let mut republish = Vec::with_capacity(rows.len());
    for row in rows {
        let entry = reconstitute_pending_payment(row)?;
        record_republish(conn, &entry.payment, scan.now).await?;
        republish.push(entry);
    }
    Ok(LedgerSweepClaim {
        republish,
        newly_failed,
    })
}

async fn run_claim_pending_reversal_ledgerization(
    conn: &mut PgConnection,
    scan: SweepScan,
) -> Result<LedgerSweepClaim<LoanPayment>, TxFailure> {
    let newly_failed = mark_exhausted(conn, FIND_EXHAUSTED_PENDING_REVERSAL_SQL, scan).await?;
    let rows = sqlx::query_as::<_, LoanPaymentRow>(CLAIM_PENDING_REVERSAL_SQL)
        .bind(scan.cutoff)
        .bind(max_attempts_sql())
        .bind(scan_limit_sql(scan.limit))
        .fetch_all(&mut *conn)
        .await?;
    let mut republish = Vec::with_capacity(rows.len());
    for row in rows {
        let payment = reconstitute_loan_payment(row)?;
        record_republish(conn, &payment, scan.now).await?;
        republish.push(payment);
    }
    Ok(LedgerSweepClaim {
        republish,
        newly_failed,
    })
}

/// Marks candidates whose current ledger step used up its republishes as failed (`LN-51`).
async fn mark_exhausted(
    conn: &mut PgConnection,
    find_sql: &'static str,
    scan: SweepScan,
) -> Result<Vec<LoanPaymentId>, TxFailure> {
    let rows = sqlx::query_as::<_, (Uuid, Uuid)>(find_sql)
        .bind(scan.cutoff)
        .bind(max_attempts_sql())
        .bind(scan_limit_sql(scan.limit))
        .fetch_all(&mut *conn)
        .await?;
    let mut failed = Vec::with_capacity(rows.len());
    for (raw_family_id, raw_payment_id) in rows {
        let family_id = FamilyId::try_from_uuid(raw_family_id)
            .map_err(|err| internal_err("Invalid persisted loan payment family_id", err))?;
        let payment_id = LoanPaymentId::try_from_uuid(raw_payment_id)
            .map_err(|err| internal_err("Invalid persisted loan payment id", err))?;
        sqlx::query(MARK_LEDGER_FAILED_SQL)
            .bind(family_id.into_inner())
            .bind(payment_id.into_inner())
            .bind(scan.now)
            .execute(&mut *conn)
            .await?;
        failed.push(payment_id);
    }
    Ok(failed)
}

async fn record_republish(
    conn: &mut PgConnection,
    payment: &LoanPayment,
    now: DateTime<Utc>,
) -> Result<(), TxFailure> {
    sqlx::query(RECORD_REPUBLISH_SQL)
        .bind(payment.family_id().into_inner())
        .bind(payment.id().into_inner())
        .bind(now)
        .execute(&mut *conn)
        .await?;
    Ok(())
}

fn max_attempts_sql() -> i16 {
    i16::try_from(MAX_LEDGER_ATTEMPTS).unwrap_or(i16::MAX)
}

fn scan_limit_sql(limit: u32) -> i64 {
    i64::from(limit.clamp(1, MAX_SWEEP_SCAN_LIMIT))
}

fn reconstitute_pending_payment(
    row: PendingLoanPaymentRow,
) -> Result<PendingLedgerizationPayment, DomainError> {
    let loan_name = LoanName::try_new(row.loan_name)
        .map_err(|err| internal_err("Invalid persisted loan_name on pending payment", err))?;
    let payment = reconstitute_loan_payment(row.payment)?;
    Ok(PendingLedgerizationPayment { payment, loan_name })
}
