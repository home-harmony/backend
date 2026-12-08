//! Aurora DSQL persistence adapter for [`LoanRepository`].

use aurora_dsql_sqlx_connector::{OCCRetryConfig, retry_on_occ};
use chrono::{DateTime, NaiveDate, Utc};
use sqlx::{PgConnection, PgPool, Postgres, Transaction, types::Decimal};
use uuid::Uuid;

use domain::{
    debt::{
        AnnualInterestRate, LenderName, Loan, LoanKindName, LoanName, LoanParams, LoanRepository,
        LoanStatus, LoanWithKind,
    },
    errors::DomainError,
    events::DomainEvent,
    shared_kernel::{
        CurrencyCode, FamilyId, LoanId, LoanKindId, NonNegativeMoney, PositiveMoney, Updated,
    },
};

const FIND_BY_ID_SQL: &str = "\
    SELECT l.id, l.family_id, l.name, l.lender, l.loan_kind_id, lk.name AS loan_kind_name, \
           l.principal_value, l.principal_currency, l.balance_value, l.balance_currency, \
           l.annual_interest_rate, l.monthly_payment_value, l.monthly_payment_curr, \
           l.next_payment_date, l.opened_at, l.expected_payoff_date, l.status, \
           l.created_at, l.deleted_at \
    FROM debt_loans l \
    JOIN debt_loan_kinds lk ON lk.id = l.loan_kind_id \
    WHERE l.family_id = $1 AND l.id = $2";

const LIST_ALL_SQL: &str = "\
    SELECT l.id, l.family_id, l.name, l.lender, l.loan_kind_id, lk.name AS loan_kind_name, \
           l.principal_value, l.principal_currency, l.balance_value, l.balance_currency, \
           l.annual_interest_rate, l.monthly_payment_value, l.monthly_payment_curr, \
           l.next_payment_date, l.opened_at, l.expected_payoff_date, l.status, \
           l.created_at, l.deleted_at \
    FROM debt_loans l \
    JOIN debt_loan_kinds lk ON lk.id = l.loan_kind_id \
    WHERE l.family_id = $1 \
    ORDER BY l.created_at ASC, l.id ASC";

const LIST_ACTIVE_SQL: &str = "\
    SELECT l.id, l.family_id, l.name, l.lender, l.loan_kind_id, lk.name AS loan_kind_name, \
           l.principal_value, l.principal_currency, l.balance_value, l.balance_currency, \
           l.annual_interest_rate, l.monthly_payment_value, l.monthly_payment_curr, \
           l.next_payment_date, l.opened_at, l.expected_payoff_date, l.status, \
           l.created_at, l.deleted_at \
    FROM debt_loans l \
    JOIN debt_loan_kinds lk ON lk.id = l.loan_kind_id \
    WHERE l.family_id = $1 AND l.deleted_at IS NULL \
    ORDER BY l.created_at ASC, l.id ASC";

const SELECT_FOR_UPDATE_SQL: &str = "\
    SELECT id, family_id, name, lender, loan_kind_id, \
           principal_value, principal_currency, balance_value, balance_currency, \
           annual_interest_rate, monthly_payment_value, monthly_payment_curr, \
           next_payment_date, opened_at, expected_payoff_date, status, \
           created_at, deleted_at \
    FROM debt_loans \
    WHERE family_id = $1 AND id = $2 \
    FOR UPDATE";

/// Aurora DSQL implementation of [`LoanRepository`].
#[derive(Debug, Clone)]
pub struct DsqlLoanRepository {
    pool: PgPool,
    occ_config: OCCRetryConfig,
}

#[derive(sqlx::FromRow)]
struct LoanWithKindRow {
    id: Uuid,
    family_id: Uuid,
    name: String,
    lender: Option<String>,
    loan_kind_id: Uuid,
    loan_kind_name: String,
    principal_value: Decimal,
    principal_currency: String,
    balance_value: Decimal,
    balance_currency: String,
    annual_interest_rate: Decimal,
    monthly_payment_value: Decimal,
    monthly_payment_curr: String,
    next_payment_date: NaiveDate,
    opened_at: NaiveDate,
    expected_payoff_date: Option<NaiveDate>,
    status: String,
    created_at: DateTime<Utc>,
    deleted_at: Option<DateTime<Utc>>,
}

#[derive(sqlx::FromRow)]
struct LoanRow {
    id: Uuid,
    family_id: Uuid,
    name: String,
    lender: Option<String>,
    loan_kind_id: Uuid,
    principal_value: Decimal,
    principal_currency: String,
    balance_value: Decimal,
    balance_currency: String,
    annual_interest_rate: Decimal,
    monthly_payment_value: Decimal,
    monthly_payment_curr: String,
    next_payment_date: NaiveDate,
    opened_at: NaiveDate,
    expected_payoff_date: Option<NaiveDate>,
    status: String,
    created_at: DateTime<Utc>,
    deleted_at: Option<DateTime<Utc>>,
}

enum TxFailure {
    Db(sqlx::Error),
    Domain(DomainError),
}

impl DsqlLoanRepository {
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

impl From<sqlx::Error> for TxFailure {
    fn from(err: sqlx::Error) -> Self {
        Self::Db(err)
    }
}

impl From<DomainError> for TxFailure {
    fn from(err: DomainError) -> Self {
        Self::Domain(err)
    }
}

impl LoanRepository for DsqlLoanRepository {
    async fn find_by_id(
        &self,
        family_id: FamilyId,
        loan_id: LoanId,
    ) -> Result<Option<LoanWithKind>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only loan lookup tx", err))?;

        let row = sqlx::query_as::<_, LoanWithKindRow>(FIND_BY_ID_SQL)
            .bind(family_id.into_inner())
            .bind(loan_id.into_inner())
            .fetch_optional(&mut *tx)
            .await
            .map_err(|err| internal_err("Failed to query debt_loans row", err))?;

        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit read-only loan lookup tx", err))?;

        row.map(reconstitute_loan_with_kind).transpose()
    }

    async fn list_for_family(
        &self,
        family_id: FamilyId,
        include_deleted: bool,
    ) -> Result<Vec<LoanWithKind>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only loans list tx", err))?;

        let sql = if include_deleted {
            LIST_ALL_SQL
        } else {
            LIST_ACTIVE_SQL
        };
        let rows = sqlx::query_as::<_, LoanWithKindRow>(sql)
            .bind(family_id.into_inner())
            .fetch_all(&mut *tx)
            .await
            .map_err(|err| internal_err("Failed to list debt_loans rows", err))?;

        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit read-only loans list tx", err))?;

        rows.into_iter().map(reconstitute_loan_with_kind).collect()
    }

    async fn insert_new(&self, loan: &Loan) -> Result<(), DomainError> {
        retry_on_occ(&self.occ_config, || attempt_insert(&self.pool, loan))
            .await
            .map_err(|err| internal_err("Failed to insert Loan aggregate", err))?
    }

    async fn update<T, F>(
        &self,
        family_id: FamilyId,
        loan_id: LoanId,
        op: F,
    ) -> Result<Updated<T>, DomainError>
    where
        T: Send,
        F: Fn(&mut Loan) -> Result<(T, Vec<DomainEvent>), DomainError> + Send + Sync,
    {
        retry_on_occ(&self.occ_config, || {
            attempt_update(&self.pool, family_id, loan_id, &op)
        })
        .await
        .map_err(|err| internal_err("Failed to update Loan aggregate", err))?
    }
}

fn reconstitute_loan_with_kind(row: LoanWithKindRow) -> Result<LoanWithKind, DomainError> {
    let loan_kind_name = LoanKindName::try_new(row.loan_kind_name)
        .map_err(|err| internal_err("Invalid persisted loan_kind_name", err))?;
    let loan = reconstitute_loan(LoanRow {
        id: row.id,
        family_id: row.family_id,
        name: row.name,
        lender: row.lender,
        loan_kind_id: row.loan_kind_id,
        principal_value: row.principal_value,
        principal_currency: row.principal_currency,
        balance_value: row.balance_value,
        balance_currency: row.balance_currency,
        annual_interest_rate: row.annual_interest_rate,
        monthly_payment_value: row.monthly_payment_value,
        monthly_payment_curr: row.monthly_payment_curr,
        next_payment_date: row.next_payment_date,
        opened_at: row.opened_at,
        expected_payoff_date: row.expected_payoff_date,
        status: row.status,
        created_at: row.created_at,
        deleted_at: row.deleted_at,
    })?;
    Ok(LoanWithKind {
        loan,
        loan_kind_name,
    })
}

fn reconstitute_loan(row: LoanRow) -> Result<Loan, DomainError> {
    let principal = parse_positive(row.principal_value, &row.principal_currency, "principal")?;
    let current_balance = parse_non_negative(row.balance_value, &row.balance_currency, "balance")?;
    let monthly_payment = parse_positive(
        row.monthly_payment_value,
        &row.monthly_payment_curr,
        "monthly",
    )?;
    let rate = AnnualInterestRate::from_fraction(row.annual_interest_rate)
        .map_err(|err| internal_err("Invalid persisted loan interest rate", err))?;
    let status = LoanStatus::try_from(row.status.as_str())
        .map_err(|err| internal_err("Invalid persisted loan status", err))?;

    Ok(Loan::reconstitute(LoanParams {
        id: LoanId::try_from_uuid(row.id)
            .map_err(|err| internal_err("Invalid persisted loan id", err))?,
        family_id: FamilyId::try_from_uuid(row.family_id)
            .map_err(|err| internal_err("Invalid persisted loan family_id", err))?,
        name: LoanName::try_new(row.name)
            .map_err(|err| internal_err("Invalid persisted loan name", err))?,
        lender: row
            .lender
            .map(LenderName::try_new)
            .transpose()
            .map_err(|err| internal_err("Invalid persisted lender name", err))?,
        loan_kind_id: LoanKindId::try_from_uuid(row.loan_kind_id)
            .map_err(|err| internal_err("Invalid persisted loan_kind_id", err))?,
        principal,
        current_balance,
        annual_interest_rate: rate,
        monthly_payment,
        next_payment_date: row.next_payment_date,
        opened_at: row.opened_at,
        expected_payoff_date: row.expected_payoff_date,
        status,
        created_at: row.created_at,
        deleted_at: row.deleted_at,
    }))
}

fn parse_positive(
    amount: Decimal,
    raw_currency: &str,
    field: &'static str,
) -> Result<PositiveMoney, DomainError> {
    let currency = CurrencyCode::try_new(raw_currency.trim())
        .map_err(|err| internal_err("Invalid persisted loan currency", err))?;
    PositiveMoney::new(amount, currency).map_err(|err| {
        internal_err(
            "Invalid persisted positive loan amount",
            format!("{field}: {err}"),
        )
    })
}

fn parse_non_negative(
    amount: Decimal,
    raw_currency: &str,
    field: &'static str,
) -> Result<NonNegativeMoney, DomainError> {
    let currency = CurrencyCode::try_new(raw_currency.trim())
        .map_err(|err| internal_err("Invalid persisted loan currency", err))?;
    NonNegativeMoney::new(amount, currency)
        .map_err(|err| internal_err("Invalid persisted loan balance", format!("{field}: {err}")))
}

async fn attempt_insert(
    pool: &PgPool,
    loan: &Loan,
) -> Result<Result<(), DomainError>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let result = insert_loan_row(&mut tx, loan).await;
    finish_tx(tx, result).await
}

async fn insert_loan_row(conn: &mut PgConnection, loan: &Loan) -> Result<(), TxFailure> {
    sqlx::query(
        "INSERT INTO debt_loans ( \
            id, family_id, name, lender, loan_kind_id, linked_account_id, \
            principal_value, principal_currency, balance_value, balance_currency, \
            annual_interest_rate, monthly_payment_value, monthly_payment_curr, \
            next_payment_date, opened_at, expected_payoff_date, status, created_at, deleted_at \
         ) VALUES ( \
            $1, $2, $3, $4, $5, NULL, \
            $6, $7, $8, $9, \
            $10, $11, $12, \
            $13, $14, $15, $16, $17, $18 \
         )",
    )
    .bind(loan.id().into_inner())
    .bind(loan.family_id().into_inner())
    .bind(loan.name().as_str())
    .bind(loan.lender().map(LenderName::as_str))
    .bind(loan.loan_kind_id().into_inner())
    .bind(loan.principal().amount())
    .bind(loan.principal().currency().as_str())
    .bind(loan.current_balance().amount())
    .bind(loan.current_balance().currency().as_str())
    .bind(loan.annual_interest_rate().as_fraction())
    .bind(loan.monthly_payment().amount())
    .bind(loan.monthly_payment().currency().as_str())
    .bind(loan.next_payment_date())
    .bind(loan.opened_at())
    .bind(loan.expected_payoff_date())
    .bind(loan.status().as_str())
    .bind(loan.created_at())
    .bind(loan.deleted_at())
    .execute(conn)
    .await?;

    Ok(())
}

async fn attempt_update<T, F>(
    pool: &PgPool,
    family_id: FamilyId,
    loan_id: LoanId,
    op: &F,
) -> Result<Result<Updated<T>, DomainError>, sqlx::Error>
where
    F: Fn(&mut Loan) -> Result<(T, Vec<DomainEvent>), DomainError>,
{
    let mut tx = pool.begin().await?;
    let result = run_update(&mut tx, family_id, loan_id, op).await;
    finish_tx(tx, result).await
}

async fn run_update<T, F>(
    conn: &mut PgConnection,
    family_id: FamilyId,
    loan_id: LoanId,
    op: &F,
) -> Result<Updated<T>, TxFailure>
where
    F: Fn(&mut Loan) -> Result<(T, Vec<DomainEvent>), DomainError>,
{
    let row = sqlx::query_as::<_, LoanRow>(SELECT_FOR_UPDATE_SQL)
        .bind(family_id.into_inner())
        .bind(loan_id.into_inner())
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(DomainError::LoanNotFound { loan_id })?;
    let mut loan = reconstitute_loan(row)?;
    let (value, events) = op(&mut loan)?;
    update_loan_row(conn, family_id, &loan).await?;
    Ok(Updated { value, events })
}

async fn update_loan_row(
    conn: &mut PgConnection,
    family_id: FamilyId,
    loan: &Loan,
) -> Result<(), TxFailure> {
    let result = sqlx::query(
        "UPDATE debt_loans \
         SET name = $3, lender = $4, loan_kind_id = $5, balance_value = $6, balance_currency = $7, \
             annual_interest_rate = $8, monthly_payment_value = $9, monthly_payment_curr = $10, \
             next_payment_date = $11, expected_payoff_date = $12, status = $13, deleted_at = $14 \
         WHERE family_id = $1 AND id = $2",
    )
    .bind(family_id.into_inner())
    .bind(loan.id().into_inner())
    .bind(loan.name().as_str())
    .bind(loan.lender().map(LenderName::as_str))
    .bind(loan.loan_kind_id().into_inner())
    .bind(loan.current_balance().amount())
    .bind(loan.current_balance().currency().as_str())
    .bind(loan.annual_interest_rate().as_fraction())
    .bind(loan.monthly_payment().amount())
    .bind(loan.monthly_payment().currency().as_str())
    .bind(loan.next_payment_date())
    .bind(loan.expected_payoff_date())
    .bind(loan.status().as_str())
    .bind(loan.deleted_at())
    .execute(conn)
    .await?;

    if result.rows_affected() == 0 {
        return Err(TxFailure::Domain(DomainError::Internal {
            message: "Loan row to update was not found in its family".to_owned(),
        }));
    }
    Ok(())
}

async fn finish_tx<T>(
    tx: Transaction<'_, Postgres>,
    result: Result<T, TxFailure>,
) -> Result<Result<T, DomainError>, sqlx::Error> {
    match result {
        Ok(value) => {
            tx.commit().await?;
            Ok(Ok(value))
        }
        Err(TxFailure::Domain(err)) => {
            tx.rollback().await?;
            Ok(Err(err))
        }
        Err(TxFailure::Db(err)) => Err(err),
    }
}

fn internal_err(context: &'static str, err: impl std::fmt::Display) -> DomainError {
    DomainError::Internal {
        message: format!("{context}: {err}"),
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod tests {
    use super::*;

    fn valid_row() -> LoanRow {
        let date = NaiveDate::from_ymd_opt(2026, 12, 15).unwrap();
        LoanRow {
            id: Uuid::new_v4(),
            family_id: Uuid::new_v4(),
            name: "Home Loan".to_owned(),
            lender: Some("maib".to_owned()),
            loan_kind_id: Uuid::new_v4(),
            principal_value: Decimal::new(1_000_000, 2),
            principal_currency: "EUR".to_owned(),
            balance_value: Decimal::new(750_000, 2),
            balance_currency: "EUR".to_owned(),
            annual_interest_rate: Decimal::new(2499, 4),
            monthly_payment_value: Decimal::new(25_000, 2),
            monthly_payment_curr: "EUR".to_owned(),
            next_payment_date: date,
            opened_at: date,
            expected_payoff_date: None,
            status: "active".to_owned(),
            created_at: Utc::now(),
            deleted_at: None,
        }
    }

    #[test]
    fn reconstitute_loan_trims_char3_currencies_and_maps_fields() {
        let mut row = valid_row();
        row.principal_currency = "EUR ".to_owned();
        row.balance_currency = " EUR".to_owned();
        row.monthly_payment_curr = "EUR  ".to_owned();
        let loan = reconstitute_loan(row).expect("valid loan row");
        assert_eq!(loan.currency().as_str(), "EUR");
        assert_eq!(loan.status(), LoanStatus::Active);
        assert_eq!(loan.annual_interest_rate().to_percent_string(), "24.99");
    }

    #[test]
    fn reconstitute_loan_maps_corrupt_values_to_internal_error() {
        let mut bad_uuid = valid_row();
        bad_uuid.id = Uuid::now_v7();
        assert!(matches!(
            reconstitute_loan(bad_uuid),
            Err(DomainError::Internal { .. })
        ));

        let mut bad_status = valid_row();
        bad_status.status = "unknown".to_owned();
        assert!(matches!(
            reconstitute_loan(bad_status),
            Err(DomainError::Internal { .. })
        ));

        let mut bad_bal = valid_row();
        bad_bal.balance_value = Decimal::new(-100, 2);
        assert!(matches!(
            reconstitute_loan(bad_bal),
            Err(DomainError::Internal { .. })
        ));

        let mut bad_rate = valid_row();
        bad_rate.annual_interest_rate = Decimal::new(10, 0);
        assert!(matches!(
            reconstitute_loan(bad_rate),
            Err(DomainError::Internal { .. })
        ));
    }
}
