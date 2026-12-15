//! Aurora DSQL persistence helpers for `GoalContribution` writes and keyset queries (`SG-11..35`).

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::{PgConnection, PgPool, Postgres, Transaction, types::Decimal};
use tracing::warn;
use uuid::Uuid;

use domain::{
    accounts::AccountKind,
    errors::DomainError,
    events::DomainEvent,
    ledger::AccountAccess,
    planning::{
        ContributionIdempotencyPayload, ContributionListFilter, ContributionNote, GoalContribution,
        GoalContributionParams, PlanningError, RecordContributionOutcome, SavingsGoal,
    },
    shared_kernel::{
        AccountId, FamilyId, GoalContributionId, GoalId, MemberId, NonNegativeMoney, TransactionId,
    },
};

use super::loan_repository::{TxFailure, finish_tx, internal_err};
use super::savings_goal_repository::{
    fetch_current_saved, lock_goal, parse_currency, parse_positive, update_goal_status,
};

macro_rules! contribution_columns {
    () => {
        "id, goal_id, family_id, amount_value, amount_currency, contributed_date, \
         source_account_id, destination_account_id, recorded_by, note, linked_transaction_id, \
         created_at, idempotency_key, reversed_at, reversed_by, reversal_transaction_id, \
         ledger_attempts, ledger_failed_at"
    };
}
pub(super) use contribution_columns;

const PG_UNIQUE_VIOLATION: &str = "23505";
const MAX_LIST_FETCH_LIMIT: u32 = 51;

const SELECT_BY_IDEMPOTENCY_SQL: &str = concat!(
    "SELECT ",
    contribution_columns!(),
    " FROM goal_contributions WHERE family_id = $1 AND idempotency_key = $2"
);

const LOCK_ACCOUNT_SQL: &str = "\
    SELECT id, owner_member_id, kind, currency, deleted_at \
    FROM payment_accounts \
    WHERE family_id = $1 AND id = $2 \
    FOR KEY SHARE";

const INSERT_CONTRIBUTION_SQL: &str = "\
    INSERT INTO goal_contributions ( \
        id, goal_id, family_id, amount_value, amount_currency, contributed_date, \
        source_account_id, destination_account_id, recorded_by, note, linked_transaction_id, \
        created_at, idempotency_key, reversed_at, reversed_by, reversal_transaction_id, \
        ledger_attempts, last_republished_at, ledger_failed_at \
    ) VALUES ( \
        $1, $2, $3, $4, $5, $6, \
        $7, $8, $9, $10, $11, \
        $12, $13, $14, $15, $16, \
        $17, NULL, $18 \
    )";

const LIST_CONTRIBUTIONS_HEAD_SQL: &str = concat!(
    "SELECT ",
    contribution_columns!(),
    " FROM goal_contributions \
      WHERE family_id = $1 AND goal_id = $2 \
      ORDER BY id DESC \
      LIMIT $3"
);

const LIST_CONTRIBUTIONS_AFTER_CURSOR_SQL: &str = concat!(
    "SELECT ",
    contribution_columns!(),
    " FROM goal_contributions \
      WHERE family_id = $1 AND goal_id = $2 AND id < $3 \
      ORDER BY id DESC \
      LIMIT $4"
);

const SELECT_CONTRIBUTION_BY_ID_SQL: &str = concat!(
    "SELECT ",
    contribution_columns!(),
    " FROM goal_contributions \
      WHERE family_id = $1 AND goal_id = $2 AND id = $3"
);

const SELECT_LATEST_NON_REVERSED_ID_SQL: &str = "\
    SELECT id \
    FROM goal_contributions \
    WHERE family_id = $1 AND goal_id = $2 AND reversed_at IS NULL \
    ORDER BY id DESC \
    LIMIT 1";

const MARK_CONTRIBUTION_REVERSED_SQL: &str = "\
    UPDATE goal_contributions \
    SET reversed_at = $4, reversed_by = $5 \
    WHERE family_id = $1 AND goal_id = $2 AND id = $3 AND reversed_at IS NULL";

/// `SG-35`: first store wins and resets the sweep bookkeeping for the next step.
const LINK_CONTRIBUTION_TRANSACTION_SQL: &str = "\
    UPDATE goal_contributions \
    SET linked_transaction_id = $3, ledger_attempts = 0, last_republished_at = NULL, \
        ledger_failed_at = NULL \
    WHERE family_id = $1 AND id = $2 AND linked_transaction_id IS NULL";

/// `SG-35`: as [`LINK_CONTRIBUTION_TRANSACTION_SQL`], for the `Reversal` row.
const LINK_CONTRIBUTION_REVERSAL_TRANSACTION_SQL: &str = "\
    UPDATE goal_contributions \
    SET reversal_transaction_id = $3, ledger_attempts = 0, last_republished_at = NULL, \
        ledger_failed_at = NULL \
    WHERE family_id = $1 AND id = $2 AND reversal_transaction_id IS NULL";

const CONTRIBUTION_EXISTS_SQL: &str = "\
    SELECT EXISTS (SELECT 1 FROM goal_contributions WHERE family_id = $1 AND id = $2)";

pub(super) struct ContributionAttempt<'a> {
    pub family_id: FamilyId,
    pub goal_id: GoalId,
    pub idempotency_key: Uuid,
    pub expected: &'a ContributionIdempotencyPayload,
}

#[derive(Debug, Clone, Copy)]
enum LinkStep {
    Contribution,
    Reversal,
}

type ContributionResult = (RecordContributionOutcome, Vec<DomainEvent>);

#[derive(sqlx::FromRow)]
pub(super) struct ContributionRow {
    id: Uuid,
    goal_id: Uuid,
    family_id: Uuid,
    amount_value: Decimal,
    amount_currency: String,
    contributed_date: NaiveDate,
    source_account_id: Option<Uuid>,
    destination_account_id: Option<Uuid>,
    recorded_by: Uuid,
    note: Option<String>,
    linked_transaction_id: Option<Uuid>,
    created_at: DateTime<Utc>,
    idempotency_key: Uuid,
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

pub(super) async fn attempt_record_contribution<F>(
    pool: &PgPool,
    params: &ContributionAttempt<'_>,
    op: &F,
) -> Result<Result<ContributionResult, DomainError>, sqlx::Error>
where
    F: Fn(
        &mut SavingsGoal,
        &NonNegativeMoney,
        Option<&AccountAccess>,
        Option<&AccountAccess>,
    ) -> Result<(GoalContribution, Vec<DomainEvent>), DomainError>,
{
    let mut tx = pool.begin().await?;
    let result = run_record_contribution(&mut tx, params, op).await;
    finish_record_tx(pool, tx, params, result).await
}

pub(super) async fn attempt_reverse_contribution<F>(
    pool: &PgPool,
    family_id: FamilyId,
    goal_id: GoalId,
    contribution_id: GoalContributionId,
    op: &F,
) -> Result<Result<(GoalContribution, Vec<DomainEvent>), DomainError>, sqlx::Error>
where
    F: Fn(
        &mut SavingsGoal,
        &NonNegativeMoney,
        Option<GoalContributionId>,
        &mut GoalContribution,
        Option<&AccountAccess>,
    ) -> Result<Vec<DomainEvent>, DomainError>,
{
    let mut tx = pool.begin().await?;
    let result = run_reverse_contribution(&mut tx, family_id, goal_id, contribution_id, op).await;
    finish_tx(tx, result).await
}

pub(super) async fn fetch_contributions_keyset(
    pool: &PgPool,
    family_id: FamilyId,
    goal_id: GoalId,
    filter: ContributionListFilter,
) -> Result<Vec<GoalContribution>, DomainError> {
    let mut tx = pool
        .begin_with("BEGIN READ ONLY")
        .await
        .map_err(|err| internal_err("Failed to begin read-only goal contributions list tx", err))?;
    let fetch_limit = i64::from(filter.fetch_limit.clamp(1, MAX_LIST_FETCH_LIMIT));
    let rows = match filter.cursor {
        Some(cursor) => {
            sqlx::query_as::<_, ContributionRow>(LIST_CONTRIBUTIONS_AFTER_CURSOR_SQL)
                .bind(family_id.into_inner())
                .bind(goal_id.into_inner())
                .bind(cursor.into_inner())
                .bind(fetch_limit)
                .fetch_all(&mut *tx)
                .await
        }
        None => {
            sqlx::query_as::<_, ContributionRow>(LIST_CONTRIBUTIONS_HEAD_SQL)
                .bind(family_id.into_inner())
                .bind(goal_id.into_inner())
                .bind(fetch_limit)
                .fetch_all(&mut *tx)
                .await
        }
    }
    .map_err(|err| internal_err("Failed to list goal_contributions rows", err))?;
    tx.commit().await.map_err(|err| {
        internal_err("Failed to commit read-only goal contributions list tx", err)
    })?;
    rows.into_iter().map(reconstitute_contribution).collect()
}

pub(super) async fn attempt_link_contribution_transaction(
    pool: &PgPool,
    family_id: FamilyId,
    contribution_id: GoalContributionId,
    transaction_id: TransactionId,
) -> Result<(), sqlx::Error> {
    attempt_link_step(
        pool,
        LINK_CONTRIBUTION_TRANSACTION_SQL,
        LinkStep::Contribution,
        (family_id, contribution_id, transaction_id),
    )
    .await
}

pub(super) async fn attempt_link_contribution_reversal_transaction(
    pool: &PgPool,
    family_id: FamilyId,
    contribution_id: GoalContributionId,
    reversal_transaction_id: TransactionId,
) -> Result<(), sqlx::Error> {
    attempt_link_step(
        pool,
        LINK_CONTRIBUTION_REVERSAL_TRANSACTION_SQL,
        LinkStep::Reversal,
        (family_id, contribution_id, reversal_transaction_id),
    )
    .await
}

async fn attempt_link_step(
    pool: &PgPool,
    sql: &'static str,
    step: LinkStep,
    (family_id, contribution_id, transaction_id): (FamilyId, GoalContributionId, TransactionId),
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    let result = sqlx::query(sql)
        .bind(family_id.into_inner())
        .bind(contribution_id.into_inner())
        .bind(transaction_id.into_inner())
        .execute(&mut *tx)
        .await?;
    let exists = if result.rows_affected() == 0 {
        sqlx::query_scalar::<_, bool>(CONTRIBUTION_EXISTS_SQL)
            .bind(family_id.into_inner())
            .bind(contribution_id.into_inner())
            .fetch_one(&mut *tx)
            .await?
    } else {
        true
    };
    tx.commit().await?;
    if !exists {
        warn!(
            %family_id,
            %contribution_id,
            %transaction_id,
            ?step,
            "ledger link for unknown goal contribution acknowledged without effect"
        );
    }
    Ok(())
}

async fn run_record_contribution<F>(
    conn: &mut PgConnection,
    params: &ContributionAttempt<'_>,
    op: &F,
) -> Result<ContributionResult, TxFailure>
where
    F: Fn(
        &mut SavingsGoal,
        &NonNegativeMoney,
        Option<&AccountAccess>,
        Option<&AccountAccess>,
    ) -> Result<(GoalContribution, Vec<DomainEvent>), DomainError>,
{
    if let Some(row) =
        fetch_contribution_by_idempotency(conn, params.family_id, params.idempotency_key).await?
    {
        let existing = reconstitute_contribution(row)?;
        existing.verify_idempotent_replay(params.expected)?;
        return Ok((RecordContributionOutcome::Replayed(existing), Vec::new()));
    }

    let mut goal = lock_goal(conn, params.family_id, params.goal_id).await?;
    let current_saved =
        fetch_current_saved(conn, params.family_id, params.goal_id, goal.currency()).await?;
    let source = match params.expected.source_account_id {
        Some(src_id) => find_account_optional(conn, params.family_id, src_id).await?,
        None => None,
    };
    let destination = match goal.linked_account_id() {
        Some(dst_id) if Some(dst_id) == params.expected.source_account_id => source.clone(),
        Some(dst_id) => find_account_optional(conn, params.family_id, dst_id).await?,
        None => None,
    };
    let (contribution, events) = op(
        &mut goal,
        &current_saved,
        source.as_ref(),
        destination.as_ref(),
    )?;
    insert_contribution_row(conn, &contribution).await?;
    update_goal_status(conn, &goal).await?;
    Ok((RecordContributionOutcome::Created(contribution), events))
}

async fn run_reverse_contribution<F>(
    conn: &mut PgConnection,
    family_id: FamilyId,
    goal_id: GoalId,
    contribution_id: GoalContributionId,
    op: &F,
) -> Result<(GoalContribution, Vec<DomainEvent>), TxFailure>
where
    F: Fn(
        &mut SavingsGoal,
        &NonNegativeMoney,
        Option<GoalContributionId>,
        &mut GoalContribution,
        Option<&AccountAccess>,
    ) -> Result<Vec<DomainEvent>, DomainError>,
{
    let mut goal = lock_goal(conn, family_id, goal_id).await?;
    let row = sqlx::query_as::<_, ContributionRow>(SELECT_CONTRIBUTION_BY_ID_SQL)
        .bind(family_id.into_inner())
        .bind(goal_id.into_inner())
        .bind(contribution_id.into_inner())
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| {
            TxFailure::Domain(PlanningError::GoalContributionNotFound { contribution_id }.into())
        })?;
    let mut contribution = reconstitute_contribution(row)?;
    let latest_id = fetch_latest_non_reversed_id(conn, family_id, goal_id).await?;
    let current_saved = fetch_current_saved(conn, family_id, goal_id, goal.currency()).await?;
    let source = match contribution.source_account_id() {
        Some(src_id) => find_account_optional(conn, family_id, src_id).await?,
        None => None,
    };
    let events = op(
        &mut goal,
        &current_saved,
        latest_id,
        &mut contribution,
        source.as_ref(),
    )?;
    mark_contribution_reversed_row(conn, &contribution).await?;
    update_goal_status(conn, &goal).await?;
    Ok((contribution, events))
}

async fn fetch_latest_non_reversed_id(
    conn: &mut PgConnection,
    family_id: FamilyId,
    goal_id: GoalId,
) -> Result<Option<GoalContributionId>, TxFailure> {
    let raw = sqlx::query_scalar::<_, Uuid>(SELECT_LATEST_NON_REVERSED_ID_SQL)
        .bind(family_id.into_inner())
        .bind(goal_id.into_inner())
        .fetch_optional(conn)
        .await?;
    raw.map(|raw| {
        GoalContributionId::try_from_uuid(raw)
            .map_err(|err| TxFailure::Domain(internal_err("Invalid latest contribution id", err)))
    })
    .transpose()
}

async fn mark_contribution_reversed_row(
    conn: &mut PgConnection,
    contribution: &GoalContribution,
) -> Result<(), TxFailure> {
    let result = sqlx::query(MARK_CONTRIBUTION_REVERSED_SQL)
        .bind(contribution.family_id().into_inner())
        .bind(contribution.goal_id().into_inner())
        .bind(contribution.id().into_inner())
        .bind(contribution.reversed_at())
        .bind(contribution.reversed_by().map(MemberId::into_inner))
        .execute(conn)
        .await?;
    if result.rows_affected() != 1 {
        return Err(TxFailure::Domain(DomainError::Internal {
            message: "Goal contribution reversal update affected zero rows".to_owned(),
        }));
    }
    Ok(())
}

async fn find_account_optional(
    conn: &mut PgConnection,
    family_id: FamilyId,
    account_id: AccountId,
) -> Result<Option<AccountAccess>, TxFailure> {
    let row = sqlx::query_as::<_, AccountRow>(LOCK_ACCOUNT_SQL)
        .bind(family_id.into_inner())
        .bind(account_id.into_inner())
        .fetch_optional(conn)
        .await?;
    Ok(row.map(reconstitute_account).transpose()?)
}

async fn fetch_contribution_by_idempotency(
    conn: &mut PgConnection,
    family_id: FamilyId,
    idempotency_key: Uuid,
) -> Result<Option<ContributionRow>, sqlx::Error> {
    sqlx::query_as::<_, ContributionRow>(SELECT_BY_IDEMPOTENCY_SQL)
        .bind(family_id.into_inner())
        .bind(idempotency_key)
        .fetch_optional(conn)
        .await
}

async fn insert_contribution_row(
    conn: &mut PgConnection,
    contribution: &GoalContribution,
) -> Result<(), TxFailure> {
    let result = sqlx::query(INSERT_CONTRIBUTION_SQL)
        .bind(contribution.id().into_inner())
        .bind(contribution.goal_id().into_inner())
        .bind(contribution.family_id().into_inner())
        .bind(contribution.amount().amount())
        .bind(contribution.amount().currency().as_str())
        .bind(contribution.contributed_date())
        .bind(contribution.source_account_id().map(AccountId::into_inner))
        .bind(
            contribution
                .destination_account_id()
                .map(AccountId::into_inner),
        )
        .bind(contribution.recorded_by().into_inner())
        .bind(contribution.note().map(ContributionNote::as_str))
        .bind(
            contribution
                .linked_transaction_id()
                .map(TransactionId::into_inner),
        )
        .bind(contribution.created_at())
        .bind(contribution.idempotency_key())
        .bind(contribution.reversed_at())
        .bind(contribution.reversed_by().map(MemberId::into_inner))
        .bind(
            contribution
                .reversal_transaction_id()
                .map(TransactionId::into_inner),
        )
        .bind(ledger_attempts_to_sql(contribution.ledger_attempts()))
        .bind(contribution.ledger_failed_at())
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
    params: &ContributionAttempt<'_>,
    result: Result<ContributionResult, TxFailure>,
) -> Result<Result<ContributionResult, DomainError>, sqlx::Error> {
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

async fn resolve_idempotent_race(
    pool: &PgPool,
    params: &ContributionAttempt<'_>,
    original_err: sqlx::Error,
) -> Result<Result<ContributionResult, DomainError>, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN READ ONLY").await?;
    let row = fetch_contribution_by_idempotency(&mut tx, params.family_id, params.idempotency_key)
        .await?;
    tx.commit().await?;
    let Some(row) = row else {
        return Err(original_err);
    };
    let existing = match reconstitute_contribution(row) {
        Ok(contribution) => contribution,
        Err(err) => return Ok(Err(err)),
    };
    Ok(existing
        .verify_idempotent_replay(params.expected)
        .map(|()| (RecordContributionOutcome::Replayed(existing), Vec::new())))
}

fn is_unique_violation(err: &sqlx::Error) -> bool {
    matches!(
        err,
        sqlx::Error::Database(db_err) if db_err.code().as_deref() == Some(PG_UNIQUE_VIOLATION)
    )
}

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

fn parse_optional_account_id(
    raw: Option<Uuid>,
    context: &'static str,
) -> Result<Option<AccountId>, DomainError> {
    raw.map(AccountId::try_from_uuid)
        .transpose()
        .map_err(|err| internal_err(context, err))
}

pub(super) fn reconstitute_contribution(
    row: ContributionRow,
) -> Result<GoalContribution, DomainError> {
    let amount = parse_positive(row.amount_value, &row.amount_currency, "amount")?;
    let ledger_attempts = u16::try_from(row.ledger_attempts)
        .map_err(|err| internal_err("Invalid persisted ledger_attempts", err))?;
    Ok(GoalContribution::reconstitute(GoalContributionParams {
        id: GoalContributionId::try_from_uuid(row.id)
            .map_err(|err| internal_err("Invalid persisted goal contribution id", err))?,
        goal_id: GoalId::try_from_uuid(row.goal_id)
            .map_err(|err| internal_err("Invalid persisted contribution goal_id", err))?,
        family_id: FamilyId::try_from_uuid(row.family_id)
            .map_err(|err| internal_err("Invalid persisted contribution family_id", err))?,
        amount,
        contributed_date: row.contributed_date,
        source_account_id: parse_optional_account_id(
            row.source_account_id,
            "Invalid persisted contribution source_account_id",
        )?,
        destination_account_id: parse_optional_account_id(
            row.destination_account_id,
            "Invalid persisted contribution destination_account_id",
        )?,
        recorded_by: MemberId::try_from_uuid(row.recorded_by)
            .map_err(|err| internal_err("Invalid persisted contribution recorded_by", err))?,
        note: ContributionNote::parse_optional(row.note)
            .map_err(|err| internal_err("Invalid persisted contribution note", err))?,
        linked_transaction_id: parse_optional_tx_id(
            row.linked_transaction_id,
            "Invalid persisted contribution linked_transaction_id",
        )?,
        idempotency_key: row.idempotency_key,
        created_at: row.created_at,
        reversed_at: row.reversed_at,
        reversed_by: row
            .reversed_by
            .map(MemberId::try_from_uuid)
            .transpose()
            .map_err(|err| internal_err("Invalid persisted contribution reversed_by", err))?,
        reversal_transaction_id: parse_optional_tx_id(
            row.reversal_transaction_id,
            "Invalid persisted contribution reversal_transaction_id",
        )?,
        ledger_attempts,
        ledger_failed_at: row.ledger_failed_at,
    }))
}
