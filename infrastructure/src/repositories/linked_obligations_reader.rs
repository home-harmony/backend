//! Aurora DSQL adapter for [`LinkedObligationsReader`] (`RC-21`, `LN-58`, `LN-66`, ADR-0010).
//!
//! Reads active, non-deleted loan-bound insurance rows from `recurring_payments` in a single
//! read-only query per family so `debt` never imports `recurring` (ADR-0023 amendment).

use std::collections::HashMap;

use sqlx::{PgPool, types::Decimal};
use uuid::Uuid;

use domain::{
    debt::LinkedObligationsReader,
    errors::DomainError,
    recurring::{PaymentFrequency, monthly_share_of},
    shared_kernel::{CurrencyCode, FamilyId, LoanId, NonNegativeMoney, PositiveMoney},
};

use super::loan_repository::internal_err;

const OBLIGATIONS_BY_LOAN_SQL: &str = "\
    SELECT linked_loan_id, frequency, amount_value, amount_currency \
    FROM recurring_payments \
    WHERE family_id = $1 \
      AND deleted_at IS NULL \
      AND is_active = true \
      AND kind = 'insurance' \
      AND linked_loan_id IS NOT NULL";

const LINKED_INSURANCE_COUNTS_SQL: &str = "\
    SELECT linked_loan_id, COUNT(*) AS count \
    FROM recurring_payments \
    WHERE family_id = $1 \
      AND deleted_at IS NULL \
      AND is_active = true \
      AND kind = 'insurance' \
      AND linked_loan_id IS NOT NULL \
    GROUP BY linked_loan_id";

/// Aurora DSQL implementation of [`LinkedObligationsReader`] over `recurring_payments`.
#[derive(Debug, Clone)]
pub struct DsqlLinkedObligationsReader {
    pool: PgPool,
}

#[derive(sqlx::FromRow)]
struct LinkedInsuranceRow {
    linked_loan_id: Uuid,
    frequency: String,
    amount_value: Decimal,
    amount_currency: String,
}

#[derive(sqlx::FromRow)]
struct LinkedInsuranceCountRow {
    linked_loan_id: Uuid,
    count: i64,
}

impl DsqlLinkedObligationsReader {
    /// Creates a new [`DsqlLinkedObligationsReader`] backed by `pool`.
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

impl LinkedObligationsReader for DsqlLinkedObligationsReader {
    async fn obligations_by_loan(
        &self,
        family_id: FamilyId,
    ) -> Result<HashMap<LoanId, NonNegativeMoney>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only linked obligations tx", err))?;
        let rows = sqlx::query_as::<_, LinkedInsuranceRow>(OBLIGATIONS_BY_LOAN_SQL)
            .bind(family_id.into_inner())
            .fetch_all(&mut *tx)
            .await
            .map_err(|err| internal_err("Failed to query linked insurance obligations", err))?;
        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit read-only linked obligations tx", err))?;
        aggregate_obligations(rows)
    }

    async fn linked_insurance_counts(
        &self,
        family_id: FamilyId,
    ) -> Result<HashMap<LoanId, u32>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only insurance counts tx", err))?;
        let rows = sqlx::query_as::<_, LinkedInsuranceCountRow>(LINKED_INSURANCE_COUNTS_SQL)
            .bind(family_id.into_inner())
            .fetch_all(&mut *tx)
            .await
            .map_err(|err| internal_err("Failed to query linked insurance counts", err))?;
        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit read-only insurance counts tx", err))?;
        map_counts(rows)
    }
}

/// Computes each row's individually rounded monthly share and sums per loan (`RC-21`, `LN-58`).
/// Items with a zero share (e.g. `Irregular`) are omitted so loans without positive obligations
/// stay absent from the map.
fn aggregate_obligations(
    rows: Vec<LinkedInsuranceRow>,
) -> Result<HashMap<LoanId, NonNegativeMoney>, DomainError> {
    let mut totals: HashMap<LoanId, NonNegativeMoney> = HashMap::new();
    for row in rows {
        let loan_id = LoanId::try_from_uuid(row.linked_loan_id)
            .map_err(|err| internal_err("Invalid persisted linked_loan_id", err))?;
        let share = row_monthly_share(&row)?;
        if share.is_zero() {
            continue;
        }
        match totals.get(&loan_id) {
            Some(existing) => {
                let summed = existing.add(&share)?;
                totals.insert(loan_id, summed);
            }
            None => {
                totals.insert(loan_id, share);
            }
        }
    }
    Ok(totals)
}

fn row_monthly_share(row: &LinkedInsuranceRow) -> Result<NonNegativeMoney, DomainError> {
    let frequency = PaymentFrequency::parse(&row.frequency)
        .map_err(|err| internal_err("Invalid persisted recurring frequency", err))?;
    let currency = CurrencyCode::try_new(&row.amount_currency)
        .map_err(|err| internal_err("Invalid persisted recurring currency", err))?;
    let amount = PositiveMoney::new(row.amount_value, currency)
        .map_err(|err| internal_err("Invalid persisted recurring amount", err))?;
    monthly_share_of(&amount, frequency)
}

fn map_counts(rows: Vec<LinkedInsuranceCountRow>) -> Result<HashMap<LoanId, u32>, DomainError> {
    let mut counts = HashMap::with_capacity(rows.len());
    for row in rows {
        let loan_id = LoanId::try_from_uuid(row.linked_loan_id)
            .map_err(|err| internal_err("Invalid persisted linked_loan_id", err))?;
        let count = u32::try_from(row.count)
            .map_err(|err| internal_err("Linked insurance count overflow", err))?;
        if count > 0 {
            counts.insert(loan_id, count);
        }
    }
    Ok(counts)
}
