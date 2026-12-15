//! [`RepaymentPlanRepository`] for [`DsqlLoanRepository`] over `debt_repayment_plans`
//! (`LN-52`, `LN-54`).
//!
//! The whole engine result is stored as JSONB in `projection`; `estimated_payoff_date` (last day
//! of the strategy's payoff month) and `interest_saved_value` are denormalized copies for SQL use.

use aurora_dsql_sqlx_connector::retry_on_occ;
use chrono::{DateTime, NaiveDate, Utc};
use serde_json::Value;
use sqlx::{PgPool, types::Decimal};
use uuid::Uuid;

use domain::{
    debt::{
        ExtraBudgetSource, PlanResult, PortfolioHash, RepaymentPlan, RepaymentPlanParams,
        RepaymentPlanRepository, Strategy,
    },
    errors::DomainError,
    shared_kernel::{CurrencyCode, FamilyId, NonNegativeMoney, PlanId},
};

use super::loan_repository::DsqlLoanRepository;

const INSERT_PLAN_SQL: &str = "INSERT INTO debt_repayment_plans ( \
        id, family_id, strategy, extra_budget_value, extra_budget_currency, extra_budget_source, \
        plan_currency, portfolio_hash, generated_at, estimated_payoff_date, interest_saved_value, \
        projection \
     ) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)";

const FIND_LATEST_PLAN_SQL: &str = "SELECT id, family_id, extra_budget_value, \
        extra_budget_currency, extra_budget_source, portfolio_hash, generated_at, projection \
     FROM debt_repayment_plans \
     WHERE family_id = $1 AND strategy = $2 \
     ORDER BY generated_at DESC, id DESC \
     LIMIT 1";

#[derive(sqlx::FromRow)]
struct PlanRow {
    id: Uuid,
    family_id: Uuid,
    extra_budget_value: Decimal,
    extra_budget_currency: String,
    extra_budget_source: String,
    portfolio_hash: String,
    generated_at: DateTime<Utc>,
    projection: Value,
}

impl RepaymentPlanRepository for DsqlLoanRepository {
    async fn insert_plan(&self, plan: &RepaymentPlan) -> Result<(), DomainError> {
        let projection = serde_json::to_value(plan.result())
            .map_err(|err| internal_err("Failed to serialize repayment plan", err))?;
        retry_on_occ(self.occ_config(), || {
            attempt_insert_plan(self.pool(), plan, &projection)
        })
        .await
        .map_err(|err| internal_err("Failed to insert debt_repayment_plans row", err))
    }

    async fn find_latest_plan(
        &self,
        family_id: FamilyId,
        strategy: Strategy,
    ) -> Result<Option<RepaymentPlan>, DomainError> {
        let mut tx = self
            .pool()
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin repayment plan read tx", err))?;
        let row = sqlx::query_as::<_, PlanRow>(FIND_LATEST_PLAN_SQL)
            .bind(family_id.into_inner())
            .bind(strategy.as_str())
            .fetch_optional(&mut *tx)
            .await
            .map_err(|err| internal_err("Failed to query debt_repayment_plans", err))?;
        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit repayment plan read tx", err))?;
        row.map(reconstitute_plan).transpose()
    }
}

async fn attempt_insert_plan(
    pool: &PgPool,
    plan: &RepaymentPlan,
    projection: &Value,
) -> Result<(), sqlx::Error> {
    let result = plan.result();
    sqlx::query(INSERT_PLAN_SQL)
        .bind(plan.id().into_inner())
        .bind(plan.family_id().into_inner())
        .bind(plan.strategy().as_str())
        .bind(plan.extra_budget().amount())
        .bind(plan.extra_budget().currency().as_str())
        .bind(plan.extra_budget_source().as_str())
        .bind(plan.plan_currency().as_str())
        .bind(plan.portfolio_hash().as_str())
        .bind(plan.generated_at())
        .bind(estimated_payoff_date(result))
        .bind(result.interest_saved.amount())
        .bind(projection)
        .execute(pool)
        .await?;
    Ok(())
}

/// Last day of the strategy's payoff month, or `None` when the 600-month horizon was hit.
fn estimated_payoff_date(result: &PlanResult) -> Option<NaiveDate> {
    result
        .summary
        .payoff_month
        .map(|month| month.end_of_month_utc().date_naive())
}

fn reconstitute_plan(row: PlanRow) -> Result<RepaymentPlan, DomainError> {
    let result: PlanResult = serde_json::from_value(row.projection)
        .map_err(|err| internal_err("Invalid persisted repayment plan projection", err))?;
    let currency = CurrencyCode::try_new(row.extra_budget_currency.trim())?;
    let extra_budget_source = ExtraBudgetSource::try_from_str(row.extra_budget_source.trim())?;
    Ok(RepaymentPlan::from_params(RepaymentPlanParams {
        id: PlanId::try_from_uuid(row.id)
            .map_err(|err| internal_err("Invalid persisted plan id", err))?,
        family_id: FamilyId::from_uuid_unchecked(row.family_id),
        extra_budget: NonNegativeMoney::new(row.extra_budget_value, currency)?,
        extra_budget_source,
        portfolio_hash: PortfolioHash::try_from_hex(row.portfolio_hash.trim())?,
        generated_at: row.generated_at,
        result,
    }))
}

fn internal_err(context: &'static str, err: impl std::fmt::Display) -> DomainError {
    DomainError::Internal {
        message: format!("{context}: {err}"),
    }
}
