//! Aurora DSQL persistence adapter for [`BudgetRepository`] (`BG-01..08`, `BG-16..28`, ADR-0013).

use aurora_dsql_sqlx_connector::{OCCRetryConfig, retry_on_occ};
use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool, types::Decimal};
use uuid::Uuid;

use domain::{
    budget::{
        BudgetEnvelope, BudgetEnvelopeParams, BudgetError, BudgetRepository, BudgetStatus,
        CreateDraftOutcome, EnvelopeKind, MonthlyBudget, MonthlyBudgetParams,
    },
    errors::DomainError,
    events::DomainEvent,
    shared_kernel::{
        BudgetEnvelopeId, BudgetId, CategoryId, CurrencyCode, FamilyId, MemberId, NonNegativeMoney,
        Updated, YearMonth,
    },
};

use super::loan_repository::{TxFailure, finish_tx, internal_err};

const FIND_BUDGET_SQL: &str = "\
    SELECT id, family_id, year_month, total_income_expected_value, total_income_currency, \
           status, created_at, created_by, approved_at, approved_by \
    FROM budget_monthly_budgets \
    WHERE family_id = $1 AND year_month = $2";

const SELECT_BUDGET_FOR_UPDATE_SQL: &str = "\
    SELECT id, family_id, year_month, total_income_expected_value, total_income_currency, \
           status, created_at, created_by, approved_at, approved_by \
    FROM budget_monthly_budgets \
    WHERE family_id = $1 AND year_month = $2 \
    FOR UPDATE";

const LIST_ENVELOPES_SQL: &str = "\
    SELECT id, category_id, kind, limit_amount_value, limit_currency, \
           order_index, alert_threshold_percent \
    FROM budget_envelopes \
    WHERE family_id = $1 AND budget_id = $2 \
    ORDER BY order_index ASC, id ASC";

const INSERT_BUDGET_SQL: &str = "\
    INSERT INTO budget_monthly_budgets ( \
        id, family_id, year_month, total_income_expected_value, total_income_currency, \
        status, created_at, created_by, approved_at, approved_by \
    ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)";

const UPDATE_BUDGET_SQL: &str = "\
    UPDATE budget_monthly_budgets \
    SET total_income_expected_value = $3, total_income_currency = $4, \
        status = $5, approved_at = $6, approved_by = $7 \
    WHERE family_id = $1 AND id = $2";

const DELETE_ENVELOPES_SQL: &str = "\
    DELETE FROM budget_envelopes \
    WHERE family_id = $1 AND budget_id = $2";

const INSERT_ENVELOPE_SQL: &str = "\
    INSERT INTO budget_envelopes ( \
        id, family_id, budget_id, category_id, kind, \
        limit_amount_value, limit_currency, order_index, alert_threshold_percent \
    ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)";

/// Aurora DSQL implementation of [`BudgetRepository`].
#[derive(Debug, Clone)]
pub struct DsqlBudgetRepository {
    pool: PgPool,
    occ_config: OCCRetryConfig,
}

#[derive(sqlx::FromRow)]
struct BudgetRow {
    id: Uuid,
    family_id: Uuid,
    year_month: String,
    total_income_expected_value: Decimal,
    total_income_currency: String,
    status: String,
    created_at: DateTime<Utc>,
    created_by: Uuid,
    approved_at: Option<DateTime<Utc>>,
    approved_by: Option<Uuid>,
}

#[derive(sqlx::FromRow)]
struct EnvelopeRow {
    id: Uuid,
    category_id: Uuid,
    kind: String,
    limit_amount_value: Decimal,
    limit_currency: String,
    order_index: i16,
    alert_threshold_percent: i16,
}

impl DsqlBudgetRepository {
    /// Creates a new [`DsqlBudgetRepository`] backed by `pool`.
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            occ_config: OCCRetryConfig::default(),
        }
    }
}

impl BudgetRepository for DsqlBudgetRepository {
    async fn find_by_month(
        &self,
        family_id: FamilyId,
        year_month: YearMonth,
    ) -> Result<Option<MonthlyBudget>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only budget lookup tx", err))?;
        let ym = year_month.as_str();
        let row = sqlx::query_as::<_, BudgetRow>(FIND_BUDGET_SQL)
            .bind(family_id.into_inner())
            .bind(&ym)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|err| internal_err("Failed to query budget_monthly_budgets", err))?;
        let budget = match row {
            Some(row) => {
                let envelopes = fetch_envelopes(&mut tx, family_id, row.id).await?;
                Some(reconstitute_budget(row, envelopes)?)
            }
            None => None,
        };
        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit read-only budget lookup tx", err))?;
        Ok(budget)
    }

    async fn create_if_absent(
        &self,
        budget: &MonthlyBudget,
    ) -> Result<CreateDraftOutcome, DomainError> {
        retry_on_occ(&self.occ_config, || {
            attempt_create_if_absent(&self.pool, budget)
        })
        .await
        .map_err(|err| internal_err("Failed to create MonthlyBudget draft", err))?
    }

    async fn update_budget<F>(
        &self,
        family_id: FamilyId,
        year_month: YearMonth,
        op: F,
    ) -> Result<Updated<MonthlyBudget>, DomainError>
    where
        F: Fn(&mut MonthlyBudget) -> Result<Vec<DomainEvent>, DomainError> + Send + Sync,
    {
        retry_on_occ(&self.occ_config, || {
            attempt_update_budget(&self.pool, family_id, year_month, &op)
        })
        .await
        .map_err(|err| internal_err("Failed to update MonthlyBudget aggregate", err))?
    }
}

async fn attempt_create_if_absent(
    pool: &PgPool,
    budget: &MonthlyBudget,
) -> Result<Result<CreateDraftOutcome, DomainError>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let result = run_create_if_absent(&mut tx, budget).await;
    finish_tx(tx, result).await
}

async fn run_create_if_absent(
    conn: &mut PgConnection,
    budget: &MonthlyBudget,
) -> Result<CreateDraftOutcome, TxFailure> {
    let ym = budget.year_month().as_str();
    if let Some(existing_row) = sqlx::query_as::<_, BudgetRow>(FIND_BUDGET_SQL)
        .bind(budget.family_id().into_inner())
        .bind(&ym)
        .fetch_optional(&mut *conn)
        .await?
    {
        let envelopes = fetch_envelopes_tx(conn, budget.family_id(), existing_row.id).await?;
        let existing = reconstitute_budget(existing_row, envelopes).map_err(TxFailure::Domain)?;
        return Ok(CreateDraftOutcome::Existing(existing));
    }

    insert_budget_row(conn, budget).await?;
    insert_envelopes(conn, budget).await?;
    Ok(CreateDraftOutcome::Created(budget.clone()))
}

async fn attempt_update_budget<F>(
    pool: &PgPool,
    family_id: FamilyId,
    year_month: YearMonth,
    op: &F,
) -> Result<Result<Updated<MonthlyBudget>, DomainError>, sqlx::Error>
where
    F: Fn(&mut MonthlyBudget) -> Result<Vec<DomainEvent>, DomainError> + Send + Sync,
{
    let mut tx = pool.begin().await?;
    let result = run_update_budget(&mut tx, family_id, year_month, op).await;
    finish_tx(tx, result).await
}

async fn run_update_budget<F>(
    conn: &mut PgConnection,
    family_id: FamilyId,
    year_month: YearMonth,
    op: &F,
) -> Result<Updated<MonthlyBudget>, TxFailure>
where
    F: Fn(&mut MonthlyBudget) -> Result<Vec<DomainEvent>, DomainError> + Send + Sync,
{
    let ym = year_month.as_str();
    let row = sqlx::query_as::<_, BudgetRow>(SELECT_BUDGET_FOR_UPDATE_SQL)
        .bind(family_id.into_inner())
        .bind(&ym)
        .fetch_optional(&mut *conn)
        .await?
        .ok_or_else(|| TxFailure::Domain(BudgetError::BudgetNotFound { year_month }.into()))?;

    let envelopes = fetch_envelopes_tx(conn, family_id, row.id).await?;
    let mut budget = reconstitute_budget(row, envelopes).map_err(TxFailure::Domain)?;
    let prev_status = budget.status();
    let events = op(&mut budget).map_err(TxFailure::Domain)?;

    sqlx::query(UPDATE_BUDGET_SQL)
        .bind(family_id.into_inner())
        .bind(budget.id().into_inner())
        .bind(budget.total_income_expected().amount())
        .bind(budget.currency().as_str())
        .bind(budget.status().as_str())
        .bind(budget.approved_at())
        .bind(budget.approved_by().map(MemberId::into_inner))
        .execute(&mut *conn)
        .await?;

    // Only draft envelope-replacement mutates envelopes; approval keeps envelopes untouched.
    if prev_status == BudgetStatus::Draft && budget.status() == BudgetStatus::Draft {
        sqlx::query(DELETE_ENVELOPES_SQL)
            .bind(family_id.into_inner())
            .bind(budget.id().into_inner())
            .execute(&mut *conn)
            .await?;
        insert_envelopes(conn, &budget).await?;
    }

    Ok(Updated {
        value: budget,
        events,
    })
}

async fn insert_budget_row(
    conn: &mut PgConnection,
    budget: &MonthlyBudget,
) -> Result<(), TxFailure> {
    sqlx::query(INSERT_BUDGET_SQL)
        .bind(budget.id().into_inner())
        .bind(budget.family_id().into_inner())
        .bind(budget.year_month().as_str())
        .bind(budget.total_income_expected().amount())
        .bind(budget.currency().as_str())
        .bind(budget.status().as_str())
        .bind(budget.created_at())
        .bind(budget.created_by().into_inner())
        .bind(budget.approved_at())
        .bind(budget.approved_by().map(MemberId::into_inner))
        .execute(conn)
        .await?;
    Ok(())
}

async fn insert_envelopes(
    conn: &mut PgConnection,
    budget: &MonthlyBudget,
) -> Result<(), TxFailure> {
    for env in budget.envelopes() {
        sqlx::query(INSERT_ENVELOPE_SQL)
            .bind(env.id().into_inner())
            .bind(budget.family_id().into_inner())
            .bind(budget.id().into_inner())
            .bind(env.category_id().into_inner())
            .bind(env.kind().as_str())
            .bind(env.limit_amount().amount())
            .bind(env.limit_amount().currency().as_str())
            .bind(env.order_index())
            .bind(env.alert_threshold_percent())
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

async fn fetch_envelopes(
    conn: &mut PgConnection,
    family_id: FamilyId,
    budget_id: Uuid,
) -> Result<Vec<EnvelopeRow>, DomainError> {
    sqlx::query_as::<_, EnvelopeRow>(LIST_ENVELOPES_SQL)
        .bind(family_id.into_inner())
        .bind(budget_id)
        .fetch_all(conn)
        .await
        .map_err(|err| internal_err("Failed to query budget_envelopes", err))
}

async fn fetch_envelopes_tx(
    conn: &mut PgConnection,
    family_id: FamilyId,
    budget_id: Uuid,
) -> Result<Vec<EnvelopeRow>, TxFailure> {
    Ok(sqlx::query_as::<_, EnvelopeRow>(LIST_ENVELOPES_SQL)
        .bind(family_id.into_inner())
        .bind(budget_id)
        .fetch_all(conn)
        .await?)
}

fn reconstitute_budget(
    row: BudgetRow,
    envelope_rows: Vec<EnvelopeRow>,
) -> Result<MonthlyBudget, DomainError> {
    let id = BudgetId::try_from_uuid(row.id)
        .map_err(|err| internal_err("Invalid persisted budget id", err))?;
    let family_id = FamilyId::try_from_uuid(row.family_id)
        .map_err(|err| internal_err("Invalid persisted budget family_id", err))?;
    let year_month = YearMonth::try_new(row.year_month.trim())
        .map_err(|err| internal_err("Invalid persisted budget year_month", err))?;
    let currency = CurrencyCode::try_new(row.total_income_currency.trim())
        .map_err(|err| internal_err("Invalid persisted budget currency", err))?;
    let total_income_expected = NonNegativeMoney::new(row.total_income_expected_value, currency)
        .map_err(|err| internal_err("Invalid persisted total_income_expected", err))?;
    let status = BudgetStatus::parse(&row.status)
        .map_err(|err| internal_err("Invalid persisted budget status", err))?;
    let created_by = MemberId::try_from_uuid(row.created_by)
        .map_err(|err| internal_err("Invalid persisted budget created_by", err))?;
    let approved_by = row
        .approved_by
        .map(MemberId::try_from_uuid)
        .transpose()
        .map_err(|err| internal_err("Invalid persisted budget approved_by", err))?;
    let envelopes = envelope_rows
        .into_iter()
        .map(reconstitute_envelope)
        .collect::<Result<Vec<_>, _>>()?;

    Ok(MonthlyBudget::reconstitute(MonthlyBudgetParams {
        id,
        family_id,
        year_month,
        total_income_expected,
        status,
        envelopes,
        created_at: row.created_at,
        created_by,
        approved_at: row.approved_at,
        approved_by,
    }))
}

fn reconstitute_envelope(row: EnvelopeRow) -> Result<BudgetEnvelope, DomainError> {
    let id = BudgetEnvelopeId::try_from_uuid(row.id)
        .map_err(|err| internal_err("Invalid persisted envelope id", err))?;
    let category_id = CategoryId::try_from_uuid(row.category_id)
        .map_err(|err| internal_err("Invalid persisted envelope category_id", err))?;
    let kind = EnvelopeKind::parse(&row.kind)
        .map_err(|err| internal_err("Invalid persisted envelope kind", err))?;
    let currency = CurrencyCode::try_new(row.limit_currency.trim())
        .map_err(|err| internal_err("Invalid persisted envelope currency", err))?;
    let limit_amount = NonNegativeMoney::new(row.limit_amount_value, currency)
        .map_err(|err| internal_err("Invalid persisted envelope limit_amount", err))?;
    Ok(BudgetEnvelope::reconstitute(BudgetEnvelopeParams {
        id,
        category_id,
        kind,
        limit_amount,
        order_index: row.order_index,
        alert_threshold_percent: row.alert_threshold_percent,
    }))
}
