//! Aurora DSQL persistence adapter for [`SavingsGoalRepository`] (`SG-01..36`).

use aurora_dsql_sqlx_connector::{OCCRetryConfig, retry_on_occ};
use chrono::{DateTime, NaiveDate, Utc};
use sqlx::{PgConnection, PgPool, types::Decimal};
use uuid::Uuid;

use domain::{
    errors::DomainError,
    events::DomainEvent,
    ledger::AccountAccess,
    planning::{
        ContributionIdempotencyPayload, ContributionListFilter, ContributionSweepClaim,
        GoalContribution, GoalIcon, GoalName, GoalStatus, PlanningError, RecordContributionOutcome,
        SavingsGoal, SavingsGoalParams, SavingsGoalRepository,
    },
    shared_kernel::{
        AccountId, CurrencyCode, FamilyId, GoalContributionId, GoalId, HexColor, NonNegativeMoney,
        PositiveMoney, TransactionId, Updated,
    },
};

use super::goal_contribution_sql::{
    ContributionAttempt, attempt_link_contribution_reversal_transaction,
    attempt_link_contribution_transaction, attempt_record_contribution,
    attempt_reverse_contribution, fetch_contributions_keyset,
};
use super::goal_sweep_sql::{SweepScan, attempt_claim_pending_ledgerization};
use super::loan_repository::{TxFailure, finish_tx, internal_err};

macro_rules! goal_columns {
    () => {
        "id, family_id, name, target_amount_value, target_currency, target_date, \
         linked_account_id, color, icon, status, created_at, deleted_at"
    };
}

const FIND_BY_ID_SQL: &str = concat!(
    "SELECT ",
    goal_columns!(),
    " FROM planning_savings_goals WHERE family_id = $1 AND id = $2"
);

const FIND_WITH_SAVED_SQL: &str = "\
    SELECT g.id, g.family_id, g.name, g.target_amount_value, g.target_currency, g.target_date, \
           g.linked_account_id, g.color, g.icon, g.status, g.created_at, g.deleted_at, \
           COALESCE(SUM(c.amount_value) FILTER (WHERE c.reversed_at IS NULL), 0) AS current_saved \
    FROM planning_savings_goals g \
    LEFT JOIN goal_contributions c ON c.family_id = g.family_id AND c.goal_id = g.id \
    WHERE g.family_id = $1 AND g.id = $2 AND g.deleted_at IS NULL \
    GROUP BY g.id, g.family_id, g.name, g.target_amount_value, g.target_currency, g.target_date, \
             g.linked_account_id, g.color, g.icon, g.status, g.created_at, g.deleted_at";

const LIST_WITH_SAVED_SQL: &str = "\
    SELECT g.id, g.family_id, g.name, g.target_amount_value, g.target_currency, g.target_date, \
           g.linked_account_id, g.color, g.icon, g.status, g.created_at, g.deleted_at, \
           COALESCE(SUM(c.amount_value) FILTER (WHERE c.reversed_at IS NULL), 0) AS current_saved \
    FROM planning_savings_goals g \
    LEFT JOIN goal_contributions c ON c.family_id = g.family_id AND c.goal_id = g.id \
    WHERE g.family_id = $1 AND g.deleted_at IS NULL \
    GROUP BY g.id, g.family_id, g.name, g.target_amount_value, g.target_currency, g.target_date, \
             g.linked_account_id, g.color, g.icon, g.status, g.created_at, g.deleted_at \
    ORDER BY g.created_at ASC, g.id ASC";

pub(super) const SELECT_FOR_UPDATE_SQL: &str = concat!(
    "SELECT ",
    goal_columns!(),
    " FROM planning_savings_goals WHERE family_id = $1 AND id = $2 FOR UPDATE"
);

const SUM_SAVED_SQL: &str = "\
    SELECT COALESCE(SUM(amount_value), 0) \
    FROM goal_contributions \
    WHERE family_id = $1 AND goal_id = $2 AND reversed_at IS NULL";

const INSERT_SQL: &str = "\
    INSERT INTO planning_savings_goals ( \
        id, family_id, name, target_amount_value, target_currency, target_date, \
        linked_account_id, color, icon, status, created_at, deleted_at \
    ) VALUES ( \
        $1, $2, $3, $4, $5, $6, \
        $7, $8, $9, $10, $11, $12 \
    )";

const UPDATE_SQL: &str = "\
    UPDATE planning_savings_goals \
    SET name = $3, target_amount_value = $4, target_currency = $5, target_date = $6, \
        linked_account_id = $7, color = $8, icon = $9, status = $10, deleted_at = $11 \
    WHERE family_id = $1 AND id = $2";

const UPDATE_STATUS_SQL: &str = "\
    UPDATE planning_savings_goals \
    SET status = $3 \
    WHERE family_id = $1 AND id = $2";

/// Aurora DSQL implementation of [`SavingsGoalRepository`].
#[derive(Debug, Clone)]
pub struct DsqlSavingsGoalRepository {
    pool: PgPool,
    occ_config: OCCRetryConfig,
}

#[derive(sqlx::FromRow)]
pub(super) struct GoalRow {
    id: Uuid,
    family_id: Uuid,
    name: String,
    target_amount_value: Decimal,
    target_currency: String,
    target_date: Option<NaiveDate>,
    linked_account_id: Option<Uuid>,
    color: Option<String>,
    icon: Option<String>,
    status: String,
    created_at: DateTime<Utc>,
    deleted_at: Option<DateTime<Utc>>,
}

#[derive(sqlx::FromRow)]
struct GoalWithSavedRow {
    #[sqlx(flatten)]
    goal: GoalRow,
    current_saved: Decimal,
}

impl DsqlSavingsGoalRepository {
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

impl SavingsGoalRepository for DsqlSavingsGoalRepository {
    async fn find_by_id(
        &self,
        family_id: FamilyId,
        id: GoalId,
    ) -> Result<Option<SavingsGoal>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only savings goal lookup tx", err))?;
        let row = sqlx::query_as::<_, GoalRow>(FIND_BY_ID_SQL)
            .bind(family_id.into_inner())
            .bind(id.into_inner())
            .fetch_optional(&mut *tx)
            .await
            .map_err(|err| internal_err("Failed to query planning_savings_goals row", err))?;
        tx.commit().await.map_err(|err| {
            internal_err("Failed to commit read-only savings goal lookup tx", err)
        })?;
        row.map(reconstitute_goal).transpose()
    }

    async fn find_with_saved(
        &self,
        family_id: FamilyId,
        id: GoalId,
    ) -> Result<Option<(SavingsGoal, NonNegativeMoney)>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only goal detail tx", err))?;
        let row = sqlx::query_as::<_, GoalWithSavedRow>(FIND_WITH_SAVED_SQL)
            .bind(family_id.into_inner())
            .bind(id.into_inner())
            .fetch_optional(&mut *tx)
            .await
            .map_err(|err| internal_err("Failed to query goal with saved total", err))?;
        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit read-only goal detail tx", err))?;
        row.map(reconstitute_goal_with_saved).transpose()
    }

    async fn list_for_family(
        &self,
        family_id: FamilyId,
    ) -> Result<Vec<(SavingsGoal, NonNegativeMoney)>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only goals list tx", err))?;
        let rows = sqlx::query_as::<_, GoalWithSavedRow>(LIST_WITH_SAVED_SQL)
            .bind(family_id.into_inner())
            .fetch_all(&mut *tx)
            .await
            .map_err(|err| internal_err("Failed to list planning_savings_goals rows", err))?;
        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit read-only goals list tx", err))?;
        rows.into_iter().map(reconstitute_goal_with_saved).collect()
    }

    async fn insert_new(&self, goal: &SavingsGoal) -> Result<(), DomainError> {
        retry_on_occ(&self.occ_config, || attempt_insert(&self.pool, goal))
            .await
            .map_err(|err| internal_err("Failed to insert SavingsGoal aggregate", err))?
    }

    async fn update<T, F>(
        &self,
        family_id: FamilyId,
        id: GoalId,
        op: F,
    ) -> Result<Updated<T>, DomainError>
    where
        T: Send,
        F: Fn(&mut SavingsGoal, &NonNegativeMoney) -> Result<(T, Vec<DomainEvent>), DomainError>
            + Send
            + Sync,
    {
        retry_on_occ(&self.occ_config, || {
            attempt_update(&self.pool, family_id, id, &op)
        })
        .await
        .map_err(|err| internal_err("Failed to update SavingsGoal aggregate", err))?
    }

    async fn record_contribution<F>(
        &self,
        family_id: FamilyId,
        id: GoalId,
        idempotency_key: Uuid,
        expected: &ContributionIdempotencyPayload,
        op: F,
    ) -> Result<(RecordContributionOutcome, Vec<DomainEvent>), DomainError>
    where
        F: Fn(
                &mut SavingsGoal,
                &NonNegativeMoney,
                Option<&AccountAccess>,
                Option<&AccountAccess>,
            ) -> Result<(GoalContribution, Vec<DomainEvent>), DomainError>
            + Send
            + Sync,
    {
        let attempt = ContributionAttempt {
            family_id,
            goal_id: id,
            idempotency_key,
            expected,
        };
        retry_on_occ(&self.occ_config, || {
            attempt_record_contribution(&self.pool, &attempt, &op)
        })
        .await
        .map_err(|err| internal_err("Failed to record GoalContribution", err))?
    }

    async fn reverse_contribution<F>(
        &self,
        family_id: FamilyId,
        id: GoalId,
        contribution_id: GoalContributionId,
        op: F,
    ) -> Result<(GoalContribution, Vec<DomainEvent>), DomainError>
    where
        F: Fn(
                &mut SavingsGoal,
                &NonNegativeMoney,
                Option<GoalContributionId>,
                &mut GoalContribution,
                Option<&AccountAccess>,
            ) -> Result<Vec<DomainEvent>, DomainError>
            + Send
            + Sync,
    {
        retry_on_occ(&self.occ_config, || {
            attempt_reverse_contribution(&self.pool, family_id, id, contribution_id, &op)
        })
        .await
        .map_err(|err| internal_err("Failed to reverse GoalContribution", err))?
    }

    async fn list_contributions_keyset(
        &self,
        family_id: FamilyId,
        id: GoalId,
        filter: ContributionListFilter,
    ) -> Result<Vec<GoalContribution>, DomainError> {
        fetch_contributions_keyset(&self.pool, family_id, id, filter).await
    }

    async fn link_contribution_transaction(
        &self,
        family_id: FamilyId,
        contribution_id: GoalContributionId,
        transaction_id: TransactionId,
    ) -> Result<(), DomainError> {
        retry_on_occ(&self.occ_config, || {
            attempt_link_contribution_transaction(
                &self.pool,
                family_id,
                contribution_id,
                transaction_id,
            )
        })
        .await
        .map_err(|err| internal_err("Failed to link transaction to goal contribution", err))
    }

    async fn link_contribution_reversal_transaction(
        &self,
        family_id: FamilyId,
        contribution_id: GoalContributionId,
        reversal_transaction_id: TransactionId,
    ) -> Result<(), DomainError> {
        retry_on_occ(&self.occ_config, || {
            attempt_link_contribution_reversal_transaction(
                &self.pool,
                family_id,
                contribution_id,
                reversal_transaction_id,
            )
        })
        .await
        .map_err(|err| {
            internal_err(
                "Failed to link reversal transaction to goal contribution",
                err,
            )
        })
    }

    async fn claim_pending_ledgerization(
        &self,
        now: DateTime<Utc>,
        older_than: DateTime<Utc>,
        limit: u32,
    ) -> Result<ContributionSweepClaim, DomainError> {
        let scan = SweepScan {
            now,
            cutoff: older_than,
            limit,
        };
        retry_on_occ(&self.occ_config, || {
            attempt_claim_pending_ledgerization(&self.pool, scan)
        })
        .await
        .map_err(|err| {
            internal_err(
                "Failed to claim pending goal contribution ledgerizations",
                err,
            )
        })?
    }
}

async fn attempt_insert(
    pool: &PgPool,
    goal: &SavingsGoal,
) -> Result<Result<(), DomainError>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let result = insert_goal_row(&mut tx, goal).await;
    finish_tx(tx, result).await
}

async fn insert_goal_row(conn: &mut PgConnection, goal: &SavingsGoal) -> Result<(), TxFailure> {
    sqlx::query(INSERT_SQL)
        .bind(goal.id().into_inner())
        .bind(goal.family_id().into_inner())
        .bind(goal.name().as_str())
        .bind(goal.target_amount().amount())
        .bind(goal.currency().as_str())
        .bind(goal.target_date())
        .bind(goal.linked_account_id().map(AccountId::into_inner))
        .bind(goal.color().map(HexColor::as_str))
        .bind(goal.icon().map(GoalIcon::as_str))
        .bind(goal.status().as_str())
        .bind(goal.created_at())
        .bind(goal.deleted_at())
        .execute(conn)
        .await?;
    Ok(())
}

async fn attempt_update<T, F>(
    pool: &PgPool,
    family_id: FamilyId,
    id: GoalId,
    op: &F,
) -> Result<Result<Updated<T>, DomainError>, sqlx::Error>
where
    F: Fn(&mut SavingsGoal, &NonNegativeMoney) -> Result<(T, Vec<DomainEvent>), DomainError>,
{
    let mut tx = pool.begin().await?;
    let result = run_update(&mut tx, family_id, id, op).await;
    finish_tx(tx, result).await
}

async fn run_update<T, F>(
    conn: &mut PgConnection,
    family_id: FamilyId,
    id: GoalId,
    op: &F,
) -> Result<Updated<T>, TxFailure>
where
    F: Fn(&mut SavingsGoal, &NonNegativeMoney) -> Result<(T, Vec<DomainEvent>), DomainError>,
{
    let mut goal = lock_goal(conn, family_id, id).await?;
    let current_saved = fetch_current_saved(conn, family_id, id, goal.currency()).await?;
    let (value, events) = op(&mut goal, &current_saved)?;
    update_goal_row(conn, &goal).await?;
    Ok(Updated { value, events })
}

pub(super) async fn lock_goal(
    conn: &mut PgConnection,
    family_id: FamilyId,
    id: GoalId,
) -> Result<SavingsGoal, TxFailure> {
    let row = sqlx::query_as::<_, GoalRow>(SELECT_FOR_UPDATE_SQL)
        .bind(family_id.into_inner())
        .bind(id.into_inner())
        .fetch_optional(conn)
        .await?
        .ok_or_else(|| not_found(id))?;
    Ok(reconstitute_goal(row)?)
}

pub(super) async fn fetch_current_saved(
    conn: &mut PgConnection,
    family_id: FamilyId,
    goal_id: GoalId,
    currency: &CurrencyCode,
) -> Result<NonNegativeMoney, TxFailure> {
    let raw = sqlx::query_scalar::<_, Decimal>(SUM_SAVED_SQL)
        .bind(family_id.into_inner())
        .bind(goal_id.into_inner())
        .fetch_one(conn)
        .await?;
    Ok(NonNegativeMoney::new(raw, currency.clone())
        .map_err(|err| internal_err("Invalid persisted goal saved total", err))?)
}

pub(super) async fn update_goal_status(
    conn: &mut PgConnection,
    goal: &SavingsGoal,
) -> Result<(), TxFailure> {
    let result = sqlx::query(UPDATE_STATUS_SQL)
        .bind(goal.family_id().into_inner())
        .bind(goal.id().into_inner())
        .bind(goal.status().as_str())
        .execute(conn)
        .await?;
    if result.rows_affected() == 0 {
        return Err(TxFailure::Domain(DomainError::Internal {
            message: "Savings goal row to update status was not found in its family".to_owned(),
        }));
    }
    Ok(())
}

async fn update_goal_row(conn: &mut PgConnection, goal: &SavingsGoal) -> Result<(), TxFailure> {
    let result = sqlx::query(UPDATE_SQL)
        .bind(goal.family_id().into_inner())
        .bind(goal.id().into_inner())
        .bind(goal.name().as_str())
        .bind(goal.target_amount().amount())
        .bind(goal.currency().as_str())
        .bind(goal.target_date())
        .bind(goal.linked_account_id().map(AccountId::into_inner))
        .bind(goal.color().map(HexColor::as_str))
        .bind(goal.icon().map(GoalIcon::as_str))
        .bind(goal.status().as_str())
        .bind(goal.deleted_at())
        .execute(conn)
        .await?;
    if result.rows_affected() == 0 {
        return Err(TxFailure::Domain(DomainError::Internal {
            message: "Savings goal row to update was not found in its family".to_owned(),
        }));
    }
    Ok(())
}

pub(super) fn not_found(goal_id: GoalId) -> DomainError {
    PlanningError::GoalNotFound { goal_id }.into()
}

fn reconstitute_goal_with_saved(
    row: GoalWithSavedRow,
) -> Result<(SavingsGoal, NonNegativeMoney), DomainError> {
    let goal = reconstitute_goal(row.goal)?;
    let saved = NonNegativeMoney::new(row.current_saved, goal.currency().clone())
        .map_err(|err| internal_err("Invalid persisted goal current_saved", err))?;
    Ok((goal, saved))
}

pub(super) fn reconstitute_goal(row: GoalRow) -> Result<SavingsGoal, DomainError> {
    let status = GoalStatus::parse(&row.status)
        .ok_or_else(|| internal_err("Invalid persisted goal status", &row.status))?;
    Ok(SavingsGoal::reconstitute(SavingsGoalParams {
        id: GoalId::try_from_uuid(row.id)
            .map_err(|err| internal_err("Invalid persisted goal id", err))?,
        family_id: FamilyId::try_from_uuid(row.family_id)
            .map_err(|err| internal_err("Invalid persisted goal family_id", err))?,
        name: GoalName::try_new(row.name)
            .map_err(|err| internal_err("Invalid persisted goal name", err))?,
        target_amount: parse_positive(
            row.target_amount_value,
            &row.target_currency,
            "target_amount",
        )?,
        target_date: row.target_date,
        linked_account_id: row
            .linked_account_id
            .map(AccountId::try_from_uuid)
            .transpose()
            .map_err(|err| internal_err("Invalid persisted goal linked_account_id", err))?,
        color: row
            .color
            .map(HexColor::try_new)
            .transpose()
            .map_err(|err| internal_err("Invalid persisted goal color", err))?,
        icon: row
            .icon
            .map(GoalIcon::try_new)
            .transpose()
            .map_err(|err| internal_err("Invalid persisted goal icon", err))?,
        status,
        created_at: row.created_at,
        deleted_at: row.deleted_at,
    }))
}

pub(super) fn parse_currency(raw: &str) -> Result<CurrencyCode, DomainError> {
    CurrencyCode::try_new(raw.trim())
        .map_err(|err| internal_err("Invalid persisted goal currency", err))
}

pub(super) fn parse_positive(
    amount: Decimal,
    raw_currency: &str,
    field: &'static str,
) -> Result<PositiveMoney, DomainError> {
    PositiveMoney::new(amount, parse_currency(raw_currency)?).map_err(|err| {
        internal_err(
            "Invalid persisted positive goal amount",
            format!("{field}: {err}"),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_row() -> GoalRow {
        GoalRow {
            id: Uuid::new_v4(),
            family_id: Uuid::new_v4(),
            name: "Summer trip".to_owned(),
            target_amount_value: Decimal::new(120_000, 2),
            target_currency: "EUR ".to_owned(),
            target_date: NaiveDate::from_ymd_opt(2027, 6, 1),
            linked_account_id: Some(Uuid::new_v4()),
            color: Some("#1A2B3C".to_owned()),
            icon: Some("plane".to_owned()),
            status: "in_progress".to_owned(),
            created_at: Utc::now(),
            deleted_at: None,
        }
    }

    #[test]
    fn reconstitute_goal_trims_currency_and_maps_fields() {
        let goal = reconstitute_goal(valid_row()).expect("valid goal row");
        assert_eq!(goal.currency().as_str(), "EUR");
        assert_eq!(goal.status(), GoalStatus::InProgress);
        assert_eq!(goal.name().as_str(), "Summer trip");
    }

    #[test]
    fn reconstitute_goal_rejects_v7_id_and_unknown_status() {
        let mut bad_id = valid_row();
        bad_id.id = Uuid::now_v7();
        let mut bad_status = valid_row();
        bad_status.status = "paused".to_owned();
        for row in [bad_id, bad_status] {
            assert!(matches!(
                reconstitute_goal(row),
                Err(DomainError::Internal { .. })
            ));
        }
    }
}
