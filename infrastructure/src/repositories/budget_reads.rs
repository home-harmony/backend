//! Aurora DSQL read-only adapters for budget evaluation and planner TDS (`BG-09..15`,
//! `BG-36`, `LN-63..65`): [`DsqlMonthlySpendingReader`], [`DsqlBudgetLoanReader`], and
//! [`DsqlSurplusReader`].

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Datelike, NaiveDate, Utc};
use sqlx::{PgPool, types::Decimal};
use uuid::Uuid;

use domain::{
    budget::{
        BudgetLoanCommitment, BudgetLoanReader, BudgetRepository, BudgetStatus,
        MonthlySpendingEntry, MonthlySpendingReader, SpendingEntryKind, TdsInput,
        compute_true_disposable_surplus,
    },
    debt::{LinkedObligationsReader, LoanStatus, SurplusReader, SurplusSource, SurplusView},
    errors::DomainError,
    ledger::ExchangeRateReader,
    recurring::{
        PaymentFrequency, RecurringListFilter, RecurringPayment, RecurringPaymentRepository,
    },
    shared_kernel::{CategoryId, CurrencyCode, FamilyId, LoanId, PositiveMoney, YearMonth},
};

use super::{
    budget_repository::DsqlBudgetRepository, exchange_rate_repository::DsqlExchangeRateRepository,
    linked_obligations_reader::DsqlLinkedObligationsReader,
    recurring_payment_repository::DsqlRecurringPaymentRepository,
};

const MONTHLY_SPENDING_SQL: &str = "\
    SELECT t.kind, t.category_id, t.amount_value, t.amount_currency, t.occurred_at \
    FROM ledger_transactions t \
    WHERE t.family_id = $1 \
      AND t.deleted_at IS NULL \
      AND t.kind IN ('expense', 'loan_payment') \
      AND t.occurred_at >= $2 \
      AND t.occurred_at < $3 \
      AND NOT EXISTS ( \
          SELECT 1 FROM ledger_transactions rev \
          WHERE rev.family_id = t.family_id \
            AND rev.amendment_of_id = t.id \
            AND rev.deleted_at IS NULL \
      )";

const BUDGET_LOANS_SQL: &str = "\
    SELECT id, family_id, status, monthly_payment_value, monthly_payment_curr \
    FROM debt_loans \
    WHERE family_id = $1 \
      AND deleted_at IS NULL \
      AND status IN ('active', 'paused')";

/// Aurora DSQL implementation of [`MonthlySpendingReader`].
#[derive(Debug, Clone)]
pub struct DsqlMonthlySpendingReader {
    pool: PgPool,
}

/// Aurora DSQL implementation of [`BudgetLoanReader`].
#[derive(Debug, Clone)]
pub struct DsqlBudgetLoanReader {
    pool: PgPool,
}

/// Aurora DSQL implementation of [`SurplusReader`] reusing [`compute_true_disposable_surplus`].
#[derive(Debug, Clone)]
pub struct DsqlSurplusReader {
    budget_repo: DsqlBudgetRepository,
    recurring_repo: DsqlRecurringPaymentRepository,
    loan_reader: DsqlBudgetLoanReader,
    obligations_reader: DsqlLinkedObligationsReader,
    rate_reader: DsqlExchangeRateRepository,
}

#[derive(sqlx::FromRow)]
struct SpendingRow {
    kind: String,
    category_id: Option<Uuid>,
    amount_value: Decimal,
    amount_currency: String,
    occurred_at: DateTime<Utc>,
}

#[derive(sqlx::FromRow)]
struct BudgetLoanRow {
    id: Uuid,
    family_id: Uuid,
    status: String,
    monthly_payment_value: Decimal,
    monthly_payment_curr: String,
}

impl DsqlMonthlySpendingReader {
    /// Creates a new [`DsqlMonthlySpendingReader`] backed by `pool`.
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

impl DsqlBudgetLoanReader {
    /// Creates a new [`DsqlBudgetLoanReader`] backed by `pool`.
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

impl DsqlSurplusReader {
    /// Creates a new [`DsqlSurplusReader`] backed by `pool`.
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self {
            budget_repo: DsqlBudgetRepository::new(pool.clone()),
            recurring_repo: DsqlRecurringPaymentRepository::new(pool.clone()),
            loan_reader: DsqlBudgetLoanReader::new(pool.clone()),
            obligations_reader: DsqlLinkedObligationsReader::new(pool.clone()),
            rate_reader: DsqlExchangeRateRepository::new(pool),
        }
    }
}

impl MonthlySpendingReader for DsqlMonthlySpendingReader {
    async fn list_monthly_spending(
        &self,
        family_id: FamilyId,
        year_month: YearMonth,
    ) -> Result<Vec<MonthlySpendingEntry>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only spending tx", err))?;
        let rows = sqlx::query_as::<_, SpendingRow>(MONTHLY_SPENDING_SQL)
            .bind(family_id.into_inner())
            .bind(year_month.start_of_month_utc())
            .bind(year_month.next_month_start_utc())
            .fetch_all(&mut *tx)
            .await
            .map_err(|err| internal_err("Failed to query monthly spending rows", err))?;
        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit read-only spending tx", err))?;
        rows.into_iter().map(reconstitute_spending_entry).collect()
    }
}

impl BudgetLoanReader for DsqlBudgetLoanReader {
    async fn list_loans_for_budget(
        &self,
        family_id: FamilyId,
    ) -> Result<Vec<BudgetLoanCommitment>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only budget loans tx", err))?;
        let rows = sqlx::query_as::<_, BudgetLoanRow>(BUDGET_LOANS_SQL)
            .bind(family_id.into_inner())
            .fetch_all(&mut *tx)
            .await
            .map_err(|err| internal_err("Failed to query debt_loans for budget", err))?;
        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit read-only budget loans tx", err))?;
        rows.into_iter().map(reconstitute_budget_loan).collect()
    }
}

impl SurplusReader for DsqlSurplusReader {
    async fn current_month_surplus(
        &self,
        family_id: FamilyId,
        today: NaiveDate,
    ) -> Result<Option<SurplusView>, DomainError> {
        let ym = YearMonth::from_ym(today.year(), today.month())?;
        let Some(budget) = self.budget_repo.find_by_month(family_id, ym).await? else {
            return Ok(None);
        };
        let source = match budget.status() {
            BudgetStatus::Active => SurplusSource::BudgetActive,
            BudgetStatus::Draft => SurplusSource::BudgetDraft,
        };
        let recurring = self
            .recurring_repo
            .list_for_family(
                family_id,
                RecurringListFilter {
                    include_inactive: false,
                    linked_loan_id: None,
                },
            )
            .await?;
        let loans = self.loan_reader.list_loans_for_budget(family_id).await?;
        let linked_obligations = self
            .obligations_reader
            .obligations_by_loan(family_id)
            .await?;
        let rates = load_read_day_rates(
            &self.rate_reader,
            budget.currency(),
            &recurring,
            &loans,
            today,
        )
        .await?;
        let tds = compute_true_disposable_surplus(&TdsInput {
            budget: &budget,
            recurring_payments: &recurring,
            loans: &loans,
            linked_obligations: &linked_obligations,
            read_day_rates: &rates,
        })?;
        Ok(Some(SurplusView {
            amount: tds.amount,
            source,
            missing_pairs: tds.missing_pairs,
        }))
    }
}

async fn load_read_day_rates<E: ExchangeRateReader>(
    reader: &E,
    home: &CurrencyCode,
    recurring: &[RecurringPayment],
    loans: &[BudgetLoanCommitment],
    today: NaiveDate,
) -> Result<BTreeMap<CurrencyCode, Decimal>, DomainError> {
    let mut foreign = BTreeSet::new();
    for item in recurring {
        if item.is_active()
            && !item.is_deleted()
            && item.linked_loan_id().is_none()
            && item.schedule().frequency() != PaymentFrequency::Irregular
            && item.amount().currency() != home
        {
            foreign.insert(item.amount().currency().clone());
        }
    }
    for loan in loans {
        if loan.monthly_payment.currency() != home {
            foreign.insert(loan.monthly_payment.currency().clone());
        }
    }
    let mut rates = BTreeMap::new();
    for quote in foreign {
        if let Some(found) = reader.find_rate(home, &quote, today).await?
            && found.rate > Decimal::ZERO
        {
            rates.insert(quote, found.rate);
        }
    }
    Ok(rates)
}

fn reconstitute_spending_entry(row: SpendingRow) -> Result<MonthlySpendingEntry, DomainError> {
    let kind = match row.kind.as_str() {
        "expense" => SpendingEntryKind::Expense,
        "loan_payment" => SpendingEntryKind::LoanPayment,
        other => {
            return Err(DomainError::Internal {
                message: format!("Unexpected spending entry kind: '{other}'"),
            });
        }
    };
    let category_id = row
        .category_id
        .map(CategoryId::try_from_uuid)
        .transpose()
        .map_err(|err| internal_err("Invalid persisted category_id", err))?;
    let currency = CurrencyCode::try_new(row.amount_currency.trim())
        .map_err(|err| internal_err("Invalid persisted spending currency", err))?;
    let amount = PositiveMoney::new(row.amount_value, currency)
        .map_err(|err| internal_err("Invalid persisted spending amount", err))?;
    Ok(MonthlySpendingEntry {
        kind,
        category_id,
        amount,
        occurred_date: row.occurred_at.date_naive(),
    })
}

fn reconstitute_budget_loan(row: BudgetLoanRow) -> Result<BudgetLoanCommitment, DomainError> {
    let loan_id = LoanId::try_from_uuid(row.id)
        .map_err(|err| internal_err("Invalid persisted loan id", err))?;
    let family_id = FamilyId::try_from_uuid(row.family_id)
        .map_err(|err| internal_err("Invalid persisted loan family_id", err))?;
    let status = LoanStatus::try_from(row.status.trim())
        .map_err(|err| internal_err("Invalid persisted loan status", err))?;
    let currency = CurrencyCode::try_new(row.monthly_payment_curr.trim())
        .map_err(|err| internal_err("Invalid persisted loan currency", err))?;
    let monthly_payment = PositiveMoney::new(row.monthly_payment_value, currency)
        .map_err(|err| internal_err("Invalid persisted loan monthly_payment", err))?;
    Ok(BudgetLoanCommitment {
        loan_id,
        family_id,
        status,
        is_deleted: false,
        monthly_payment,
    })
}

fn internal_err(context: &'static str, err: impl std::fmt::Display) -> DomainError {
    DomainError::Internal {
        message: format!("{context}: {err}"),
    }
}
