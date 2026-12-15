//! Bounded reconciliation-sweep claim on `goal_contributions` (`SG-36`).
//!
//! Covers contributions expecting a ledger row (`source_account_id IS NOT NULL AND
//! destination_account_id IS NOT NULL`). Bookkeeping-only contributions are never claimed and
//! never marked failed.

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use domain::{
    errors::DomainError,
    planning::{
        ContributionSweepClaim, GoalName, MAX_LEDGER_ATTEMPTS, PendingContributionLedgerization,
    },
    shared_kernel::{FamilyId, GoalContributionId},
};

use super::goal_contribution_sql::{
    ContributionRow, contribution_columns, reconstitute_contribution,
};
use super::loan_repository::{TxFailure, finish_tx, internal_err};

const MAX_SWEEP_SCAN_LIMIT: u32 = 500;

/// Contributions expecting a ledger row whose current ledger step is still missing, created
/// (`transfer` step) or reversed (`Reversal` step) at or before `$1`.
macro_rules! pending_step_predicate {
    () => {
        "source_account_id IS NOT NULL \
         AND destination_account_id IS NOT NULL \
         AND ledger_failed_at IS NULL \
         AND ((linked_transaction_id IS NULL AND created_at <= $1) \
           OR (linked_transaction_id IS NOT NULL AND reversed_at IS NOT NULL \
               AND reversal_transaction_id IS NULL AND reversed_at <= $1))"
    };
}

const FIND_EXHAUSTED_SQL: &str = concat!(
    "SELECT family_id, id \
     FROM goal_contributions \
     WHERE ",
    pending_step_predicate!(),
    " AND ledger_attempts >= $2 \
     ORDER BY created_at ASC, id ASC \
     LIMIT $3"
);

const CLAIM_PENDING_SQL: &str = concat!(
    "SELECT c.*, g.name AS goal_name \
     FROM (SELECT ",
    contribution_columns!(),
    ", last_republished_at \
       FROM goal_contributions \
       WHERE ",
    pending_step_predicate!(),
    " AND ledger_attempts < $2 \
       ORDER BY last_republished_at ASC NULLS FIRST, created_at ASC, id ASC \
       LIMIT $3) AS c \
     JOIN planning_savings_goals g ON g.family_id = c.family_id AND g.id = c.goal_id \
     ORDER BY c.last_republished_at ASC NULLS FIRST, c.created_at ASC, c.id ASC"
);

const MARK_LEDGER_FAILED_SQL: &str = "\
    UPDATE goal_contributions \
    SET ledger_failed_at = $3 \
    WHERE family_id = $1 AND id = $2 AND ledger_failed_at IS NULL";

const RECORD_REPUBLISH_SQL: &str = "\
    UPDATE goal_contributions \
    SET ledger_attempts = ledger_attempts + 1, last_republished_at = $3 \
    WHERE family_id = $1 AND id = $2";

#[derive(Debug, Clone, Copy)]
pub(super) struct SweepScan {
    pub now: DateTime<Utc>,
    pub cutoff: DateTime<Utc>,
    pub limit: u32,
}

#[derive(sqlx::FromRow)]
struct PendingContributionRow {
    #[sqlx(flatten)]
    contribution: ContributionRow,
    goal_name: String,
}

pub(super) async fn attempt_claim_pending_ledgerization(
    pool: &PgPool,
    scan: SweepScan,
) -> Result<Result<ContributionSweepClaim, DomainError>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let result = run_claim_pending_ledgerization(&mut tx, scan).await;
    finish_tx(tx, result).await
}

async fn run_claim_pending_ledgerization(
    conn: &mut PgConnection,
    scan: SweepScan,
) -> Result<ContributionSweepClaim, TxFailure> {
    let newly_failed = mark_exhausted(conn, scan).await?;
    let rows = sqlx::query_as::<_, PendingContributionRow>(CLAIM_PENDING_SQL)
        .bind(scan.cutoff)
        .bind(max_attempts_sql())
        .bind(scan_limit_sql(scan.limit))
        .fetch_all(&mut *conn)
        .await?;
    let mut claim = ContributionSweepClaim {
        newly_failed,
        ..ContributionSweepClaim::default()
    };
    for row in rows {
        let goal_name = GoalName::try_new(row.goal_name)
            .map_err(|err| internal_err("Invalid persisted goal name on contribution", err))?;
        let contribution = reconstitute_contribution(row.contribution)?;
        sqlx::query(RECORD_REPUBLISH_SQL)
            .bind(contribution.family_id().into_inner())
            .bind(contribution.id().into_inner())
            .bind(scan.now)
            .execute(&mut *conn)
            .await?;
        if contribution.linked_transaction_id().is_none() {
            claim.recorded.push(PendingContributionLedgerization {
                contribution,
                goal_name,
            });
        } else {
            claim.reversed.push(contribution);
        }
    }
    Ok(claim)
}

async fn mark_exhausted(
    conn: &mut PgConnection,
    scan: SweepScan,
) -> Result<Vec<GoalContributionId>, TxFailure> {
    let rows = sqlx::query_as::<_, (Uuid, Uuid)>(FIND_EXHAUSTED_SQL)
        .bind(scan.cutoff)
        .bind(max_attempts_sql())
        .bind(scan_limit_sql(scan.limit))
        .fetch_all(&mut *conn)
        .await?;
    let mut failed = Vec::with_capacity(rows.len());
    for (raw_family_id, raw_contribution_id) in rows {
        let family_id = FamilyId::try_from_uuid(raw_family_id)
            .map_err(|err| internal_err("Invalid persisted contribution family_id", err))?;
        let contribution_id = GoalContributionId::try_from_uuid(raw_contribution_id)
            .map_err(|err| internal_err("Invalid persisted goal contribution id", err))?;
        sqlx::query(MARK_LEDGER_FAILED_SQL)
            .bind(family_id.into_inner())
            .bind(contribution_id.into_inner())
            .bind(scan.now)
            .execute(&mut *conn)
            .await?;
        failed.push(contribution_id);
    }
    Ok(failed)
}

fn max_attempts_sql() -> i16 {
    i16::try_from(MAX_LEDGER_ATTEMPTS).unwrap_or(i16::MAX)
}

fn scan_limit_sql(limit: u32) -> i64 {
    i64::from(limit.clamp(1, MAX_SWEEP_SCAN_LIMIT))
}
