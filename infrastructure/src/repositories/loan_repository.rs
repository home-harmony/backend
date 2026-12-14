//! Aurora DSQL persistence adapter for [`LoanRepository`].

use aurora_dsql_sqlx_connector::{OCCRetryConfig, retry_on_occ};
use chrono::{DateTime, NaiveDate, Utc};
use sqlx::{PgConnection, PgPool, Postgres, Transaction, types::Decimal};
use uuid::Uuid;

use domain::{
    debt::{
        AnnualInterestRate, DebtError, LedgerSweepClaim, LenderName, LinkedAccountBalanceReader,
        LinkedCard, Loan, LoanKindName, LoanName, LoanParams, LoanPayment,
        LoanPaymentIdempotencyPayload, LoanPaymentListFilter, LoanRepository, LoanStatus,
        LoanWithKind, PendingLedgerizationPayment, RecordLoanPaymentOutcome,
    },
    errors::DomainError,
    events::DomainEvent,
    ledger::AccountAccess,
    shared_kernel::{
        AccountId, CurrencyCode, FamilyId, LoanId, LoanKindId, LoanPaymentId, NonNegativeMoney,
        PositiveMoney, SignedMoney, TransactionId, Updated,
    },
};

use super::linked_card_balance::read_card_balance;
use super::loan_payment_sql::{
    RecordPaymentAttempt, attempt_link_payment_reversal_transaction,
    attempt_link_payment_transaction, attempt_record_payment, attempt_reverse_payment,
    fetch_payments_keyset, lock_card_for_link,
};
use super::loan_payment_sweep_sql::{
    SweepScan, attempt_claim_pending_ledgerization, attempt_claim_pending_reversal_ledgerization,
};

const FIND_BY_ID_SQL: &str = "\
    SELECT l.id, l.family_id, l.name, l.lender, l.loan_kind_id, lk.name AS loan_kind_name, \
           l.linked_account_id, \
           l.principal_value, l.principal_currency, l.balance_value, l.balance_currency, \
           l.annual_interest_rate, l.monthly_payment_value, l.monthly_payment_curr, \
           l.next_payment_date, l.payment_due_day, l.opened_date, l.expected_payoff_date, l.status, \
           l.created_at, l.deleted_at \
    FROM debt_loans l \
    JOIN debt_loan_kinds lk ON lk.id = l.loan_kind_id \
      AND (lk.family_id = l.family_id OR lk.family_id IS NULL) \
    WHERE l.family_id = $1 AND l.id = $2";

const LIST_ALL_SQL: &str = "\
    SELECT l.id, l.family_id, l.name, l.lender, l.loan_kind_id, lk.name AS loan_kind_name, \
           l.linked_account_id, \
           l.principal_value, l.principal_currency, l.balance_value, l.balance_currency, \
           l.annual_interest_rate, l.monthly_payment_value, l.monthly_payment_curr, \
           l.next_payment_date, l.payment_due_day, l.opened_date, l.expected_payoff_date, l.status, \
           l.created_at, l.deleted_at \
    FROM debt_loans l \
    JOIN debt_loan_kinds lk ON lk.id = l.loan_kind_id \
      AND (lk.family_id = l.family_id OR lk.family_id IS NULL) \
    WHERE l.family_id = $1 \
    ORDER BY l.created_at ASC, l.id ASC";

const LIST_ACTIVE_SQL: &str = "\
    SELECT l.id, l.family_id, l.name, l.lender, l.loan_kind_id, lk.name AS loan_kind_name, \
           l.linked_account_id, \
           l.principal_value, l.principal_currency, l.balance_value, l.balance_currency, \
           l.annual_interest_rate, l.monthly_payment_value, l.monthly_payment_curr, \
           l.next_payment_date, l.payment_due_day, l.opened_date, l.expected_payoff_date, l.status, \
           l.created_at, l.deleted_at \
    FROM debt_loans l \
    JOIN debt_loan_kinds lk ON lk.id = l.loan_kind_id \
      AND (lk.family_id = l.family_id OR lk.family_id IS NULL) \
    WHERE l.family_id = $1 AND l.deleted_at IS NULL \
    ORDER BY l.created_at ASC, l.id ASC";

pub(super) const SELECT_FOR_UPDATE_SQL: &str = "\
    SELECT id, family_id, name, lender, loan_kind_id, linked_account_id, \
           principal_value, principal_currency, balance_value, balance_currency, \
           annual_interest_rate, monthly_payment_value, monthly_payment_curr, \
           next_payment_date, payment_due_day, opened_date, expected_payoff_date, status, \
           created_at, deleted_at \
    FROM debt_loans \
    WHERE family_id = $1 AND id = $2 \
    FOR UPDATE";

/// Another non-deleted loan of the family already linked to the card (`LN-23`).
const OTHER_LINK_EXISTS_SQL: &str = "\
    SELECT EXISTS ( \
        SELECT 1 FROM debt_loans \
        WHERE family_id = $1 AND linked_account_id = $2 AND deleted_at IS NULL AND id <> $3 \
    )";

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
    linked_account_id: Option<Uuid>,
    principal_value: Decimal,
    principal_currency: String,
    balance_value: Decimal,
    balance_currency: String,
    annual_interest_rate: Decimal,
    monthly_payment_value: Decimal,
    monthly_payment_curr: String,
    next_payment_date: NaiveDate,
    payment_due_day: i16,
    opened_date: NaiveDate,
    expected_payoff_date: Option<NaiveDate>,
    status: String,
    created_at: DateTime<Utc>,
    deleted_at: Option<DateTime<Utc>>,
}

#[derive(sqlx::FromRow)]
pub(super) struct LoanRow {
    id: Uuid,
    family_id: Uuid,
    name: String,
    lender: Option<String>,
    loan_kind_id: Uuid,
    linked_account_id: Option<Uuid>,
    principal_value: Decimal,
    principal_currency: String,
    balance_value: Decimal,
    balance_currency: String,
    annual_interest_rate: Decimal,
    monthly_payment_value: Decimal,
    monthly_payment_curr: String,
    next_payment_date: NaiveDate,
    payment_due_day: i16,
    opened_date: NaiveDate,
    expected_payoff_date: Option<NaiveDate>,
    status: String,
    created_at: DateTime<Utc>,
    deleted_at: Option<DateTime<Utc>>,
}

type LoanScalars = (
    PositiveMoney,
    NonNegativeMoney,
    PositiveMoney,
    AnnualInterestRate,
    LoanStatus,
    u8,
);

pub(super) enum TxFailure {
    Db(sqlx::Error),
    Domain(DomainError),
    UniqueViolation(sqlx::Error),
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

    pub(super) const fn pool(&self) -> &PgPool {
        &self.pool
    }

    pub(super) const fn occ_config(&self) -> &OCCRetryConfig {
        &self.occ_config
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

    async fn register_linked<F>(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
        op: F,
    ) -> Result<(Loan, Vec<DomainEvent>), DomainError>
    where
        F: Fn(&AccountAccess) -> Result<(Loan, Vec<DomainEvent>), DomainError> + Send + Sync,
    {
        retry_on_occ(&self.occ_config, || {
            attempt_register_linked(&self.pool, family_id, account_id, &op)
        })
        .await
        .map_err(|err| internal_err("Failed to register linked Loan", err))?
    }

    async fn link_account<F>(
        &self,
        family_id: FamilyId,
        loan_id: LoanId,
        account_id: AccountId,
        op: F,
    ) -> Result<Updated<Loan>, DomainError>
    where
        F: Fn(&mut Loan, &AccountAccess) -> Result<Vec<DomainEvent>, DomainError> + Send + Sync,
    {
        retry_on_occ(&self.occ_config, || {
            attempt_link_account(&self.pool, family_id, loan_id, account_id, &op)
        })
        .await
        .map_err(|err| internal_err("Failed to link card to Loan", err))?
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

    async fn record_payment<F>(
        &self,
        family_id: FamilyId,
        loan_id: LoanId,
        source_account_id: AccountId,
        idempotency_key: Uuid,
        expected: &LoanPaymentIdempotencyPayload,
        op: F,
    ) -> Result<(RecordLoanPaymentOutcome, Vec<DomainEvent>), DomainError>
    where
        F: Fn(
                &mut Loan,
                &AccountAccess,
                Option<&LinkedCard>,
                Option<NaiveDate>,
            ) -> Result<(LoanPayment, Vec<DomainEvent>), DomainError>
            + Send
            + Sync,
    {
        let attempt = RecordPaymentAttempt {
            family_id,
            loan_id,
            source_account_id,
            idempotency_key,
            expected,
        };
        retry_on_occ(&self.occ_config, || {
            attempt_record_payment(&self.pool, &attempt, &op)
        })
        .await
        .map_err(|err| internal_err("Failed to record LoanPayment", err))?
    }

    async fn list_payments_keyset(
        &self,
        family_id: FamilyId,
        loan_id: LoanId,
        filter: &LoanPaymentListFilter,
    ) -> Result<Vec<LoanPayment>, DomainError> {
        fetch_payments_keyset(&self.pool, family_id, loan_id, filter).await
    }

    async fn link_payment_transaction(
        &self,
        family_id: FamilyId,
        payment_id: LoanPaymentId,
        transaction_id: TransactionId,
    ) -> Result<(), DomainError> {
        retry_on_occ(&self.occ_config, || {
            attempt_link_payment_transaction(&self.pool, family_id, payment_id, transaction_id)
        })
        .await
        .map_err(|err| internal_err("Failed to link transaction to LoanPayment", err))
    }

    async fn claim_pending_ledgerization(
        &self,
        now: DateTime<Utc>,
        created_before: DateTime<Utc>,
        limit: u32,
    ) -> Result<LedgerSweepClaim<PendingLedgerizationPayment>, DomainError> {
        let scan = SweepScan {
            now,
            cutoff: created_before,
            limit,
        };
        retry_on_occ(&self.occ_config, || {
            attempt_claim_pending_ledgerization(&self.pool, scan)
        })
        .await
        .map_err(|err| internal_err("Failed to claim pending loan payment ledgerizations", err))?
    }

    async fn reverse_payment<F>(
        &self,
        family_id: FamilyId,
        loan_id: LoanId,
        payment_id: LoanPaymentId,
        op: F,
    ) -> Result<(LoanPayment, Vec<DomainEvent>), DomainError>
    where
        F: Fn(
                &mut Loan,
                &mut LoanPayment,
                Option<LoanPaymentId>,
                &AccountAccess,
            ) -> Result<Vec<DomainEvent>, DomainError>
            + Send
            + Sync,
    {
        retry_on_occ(&self.occ_config, || {
            attempt_reverse_payment(&self.pool, family_id, loan_id, payment_id, &op)
        })
        .await
        .map_err(|err| internal_err("Failed to reverse LoanPayment", err))?
    }

    async fn link_payment_reversal_transaction(
        &self,
        family_id: FamilyId,
        payment_id: LoanPaymentId,
        reversal_transaction_id: TransactionId,
    ) -> Result<(), DomainError> {
        retry_on_occ(&self.occ_config, || {
            attempt_link_payment_reversal_transaction(
                &self.pool,
                family_id,
                payment_id,
                reversal_transaction_id,
            )
        })
        .await
        .map_err(|err| internal_err("Failed to link reversal transaction to LoanPayment", err))
    }

    async fn claim_pending_reversal_ledgerization(
        &self,
        now: DateTime<Utc>,
        reversed_before: DateTime<Utc>,
        limit: u32,
    ) -> Result<LedgerSweepClaim<LoanPayment>, DomainError> {
        let scan = SweepScan {
            now,
            cutoff: reversed_before,
            limit,
        };
        retry_on_occ(&self.occ_config, || {
            attempt_claim_pending_reversal_ledgerization(&self.pool, scan)
        })
        .await
        .map_err(|err| internal_err("Failed to claim pending loan payment reversals", err))?
    }
}

impl LinkedAccountBalanceReader for DsqlLoanRepository {
    async fn read_card_balances(
        &self,
        family_id: FamilyId,
        account_ids: &[AccountId],
    ) -> Result<Vec<(AccountId, SignedMoney)>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin linked card balance tx", err))?;
        let mut balances = Vec::with_capacity(account_ids.len());
        for &account_id in account_ids {
            if balances.iter().any(|(id, _)| *id == account_id) {
                continue;
            }
            match read_card_balance(&mut tx, family_id, account_id).await {
                Ok(Some(balance)) => balances.push((account_id, balance)),
                Ok(None) => {}
                Err(TxFailure::Domain(err)) => return Err(err),
                Err(TxFailure::Db(err) | TxFailure::UniqueViolation(err)) => {
                    return Err(internal_err("Failed to read linked card balance", err));
                }
            }
        }
        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit linked card balance tx", err))?;
        Ok(balances)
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
        linked_account_id: row.linked_account_id,
        principal_value: row.principal_value,
        principal_currency: row.principal_currency,
        balance_value: row.balance_value,
        balance_currency: row.balance_currency,
        annual_interest_rate: row.annual_interest_rate,
        monthly_payment_value: row.monthly_payment_value,
        monthly_payment_curr: row.monthly_payment_curr,
        next_payment_date: row.next_payment_date,
        payment_due_day: row.payment_due_day,
        opened_date: row.opened_date,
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

fn parse_loan_scalars(row: &LoanRow) -> Result<LoanScalars, DomainError> {
    let principal = parse_positive(row.principal_value, &row.principal_currency, "principal")?;
    let current_balance = parse_non_negative(row.balance_value, &row.balance_currency, "balance")?;
    let monthly_payment = parse_positive(
        row.monthly_payment_value,
        &row.monthly_payment_curr,
        "monthly",
    )?;
    if principal.currency() != current_balance.currency()
        || current_balance.currency() != monthly_payment.currency()
    {
        return Err(internal_err(
            "Persisted loan currency mismatch",
            format!(
                "principal={}, balance={}, monthly_payment={}",
                principal.currency(),
                current_balance.currency(),
                monthly_payment.currency()
            ),
        ));
    }
    let rate = AnnualInterestRate::from_fraction(row.annual_interest_rate)
        .map_err(|err| internal_err("Invalid persisted loan interest rate", err))?;
    let status = LoanStatus::try_from(row.status.as_str())
        .map_err(|err| internal_err("Invalid persisted loan status", err))?;
    let payment_due_day = parse_due_day(row.payment_due_day)?;
    Ok((
        principal,
        current_balance,
        monthly_payment,
        rate,
        status,
        payment_due_day,
    ))
}

pub(super) fn reconstitute_loan(row: LoanRow) -> Result<Loan, DomainError> {
    let (principal, current_balance, monthly_payment, rate, status, payment_due_day) =
        parse_loan_scalars(&row)?;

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
        linked_account_id: row
            .linked_account_id
            .map(AccountId::try_from_uuid)
            .transpose()
            .map_err(|err| internal_err("Invalid persisted linked_account_id", err))?,
        principal,
        current_balance,
        annual_interest_rate: rate,
        monthly_payment,
        next_payment_date: row.next_payment_date,
        payment_due_day,
        opened_date: row.opened_date,
        expected_payoff_date: row.expected_payoff_date,
        status,
        created_at: row.created_at,
        deleted_at: row.deleted_at,
    }))
}

fn parse_due_day(raw: i16) -> Result<u8, DomainError> {
    if !(1..=31).contains(&raw) {
        return Err(internal_err(
            "Invalid persisted payment_due_day",
            format!("expected 1..=31, got {raw}"),
        ));
    }
    u8::try_from(raw).map_err(|err| internal_err("Invalid persisted payment_due_day", err))
}

pub(super) fn parse_positive(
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

pub(super) fn parse_non_negative(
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
    lock_active_loan_kind(conn, loan.family_id(), loan.loan_kind_id()).await?;
    sqlx::query(
        "INSERT INTO debt_loans ( \
            id, family_id, name, lender, loan_kind_id, linked_account_id, \
            principal_value, principal_currency, balance_value, balance_currency, \
            annual_interest_rate, monthly_payment_value, monthly_payment_curr, \
            next_payment_date, payment_due_day, opened_date, expected_payoff_date, status, \
            created_at, deleted_at \
         ) VALUES ( \
            $1, $2, $3, $4, $5, $20, \
            $6, $7, $8, $9, \
            $10, $11, $12, \
            $13, $14, $15, $16, $17, $18, $19 \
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
    .bind(i16::from(loan.payment_due_day()))
    .bind(loan.opened_date())
    .bind(loan.expected_payoff_date())
    .bind(loan.status().as_str())
    .bind(loan.created_at())
    .bind(loan.deleted_at())
    .bind(loan.linked_account_id().map(AccountId::into_inner))
    .execute(conn)
    .await?;

    Ok(())
}

/// Fails with [`DebtError::AccountAlreadyLinked`] when a non-deleted loan other than
/// `loan_id` links `card_id` (`LN-23`). Runs after the card row is locked `FOR UPDATE`, so
/// concurrent links of one card serialize on that lock (`LN-57`).
async fn ensure_card_not_linked_elsewhere(
    conn: &mut PgConnection,
    family_id: FamilyId,
    card_id: AccountId,
    loan_id: LoanId,
) -> Result<(), TxFailure> {
    let exists = sqlx::query_scalar::<_, bool>(OTHER_LINK_EXISTS_SQL)
        .bind(family_id.into_inner())
        .bind(card_id.into_inner())
        .bind(loan_id.into_inner())
        .fetch_one(conn)
        .await?;
    if exists {
        return Err(TxFailure::Domain(DomainError::Debt(
            DebtError::AccountAlreadyLinked {
                account_id: card_id,
            },
        )));
    }
    Ok(())
}

async fn attempt_register_linked<F>(
    pool: &PgPool,
    family_id: FamilyId,
    account_id: AccountId,
    op: &F,
) -> Result<Result<(Loan, Vec<DomainEvent>), DomainError>, sqlx::Error>
where
    F: Fn(&AccountAccess) -> Result<(Loan, Vec<DomainEvent>), DomainError>,
{
    let mut tx = pool.begin().await?;
    let result = run_register_linked(&mut tx, family_id, account_id, op).await;
    finish_tx(tx, result).await
}

async fn run_register_linked<F>(
    conn: &mut PgConnection,
    family_id: FamilyId,
    account_id: AccountId,
    op: &F,
) -> Result<(Loan, Vec<DomainEvent>), TxFailure>
where
    F: Fn(&AccountAccess) -> Result<(Loan, Vec<DomainEvent>), DomainError>,
{
    let card = lock_card_for_link(conn, family_id, account_id).await?;
    let (loan, events) = op(&card)?;
    ensure_card_not_linked_elsewhere(conn, family_id, account_id, loan.id()).await?;
    insert_loan_row(conn, &loan).await?;
    Ok((loan, events))
}

async fn attempt_link_account<F>(
    pool: &PgPool,
    family_id: FamilyId,
    loan_id: LoanId,
    account_id: AccountId,
    op: &F,
) -> Result<Result<Updated<Loan>, DomainError>, sqlx::Error>
where
    F: Fn(&mut Loan, &AccountAccess) -> Result<Vec<DomainEvent>, DomainError>,
{
    let mut tx = pool.begin().await?;
    let result = run_link_account(&mut tx, family_id, loan_id, account_id, op).await;
    finish_tx(tx, result).await
}

async fn run_link_account<F>(
    conn: &mut PgConnection,
    family_id: FamilyId,
    loan_id: LoanId,
    account_id: AccountId,
    op: &F,
) -> Result<Updated<Loan>, TxFailure>
where
    F: Fn(&mut Loan, &AccountAccess) -> Result<Vec<DomainEvent>, DomainError>,
{
    let card = lock_card_for_link(conn, family_id, account_id).await?;
    let row = sqlx::query_as::<_, LoanRow>(SELECT_FOR_UPDATE_SQL)
        .bind(family_id.into_inner())
        .bind(loan_id.into_inner())
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(DomainError::Debt(DebtError::LoanNotFound { loan_id }))?;
    let mut loan = reconstitute_loan(row)?;
    let events = op(&mut loan, &card)?;
    ensure_card_not_linked_elsewhere(conn, family_id, account_id, loan_id).await?;
    update_loan_row(conn, family_id, &loan).await?;
    Ok(Updated {
        value: loan,
        events,
    })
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
        .ok_or(DomainError::Debt(DebtError::LoanNotFound { loan_id }))?;
    let mut loan = reconstitute_loan(row)?;
    let original_kind_id = loan.loan_kind_id();
    let (value, events) = op(&mut loan)?;
    // `LN-05` / `IMP-16`: lock (and re-check) the kind only when the update changes it, so a
    // loan whose custom kind was soft-deleted stays editable.
    if !loan.is_deleted() && loan.loan_kind_id() != original_kind_id {
        lock_active_loan_kind(conn, family_id, loan.loan_kind_id()).await?;
    }
    update_loan_row(conn, family_id, &loan).await?;
    Ok(Updated { value, events })
}

async fn lock_active_loan_kind(
    conn: &mut PgConnection,
    family_id: FamilyId,
    loan_kind_id: LoanKindId,
) -> Result<(), TxFailure> {
    let deleted_at = sqlx::query_scalar::<_, Option<DateTime<Utc>>>(
        "SELECT deleted_at \
         FROM debt_loan_kinds \
         WHERE id = $1 AND (family_id = $2 OR family_id IS NULL) \
         FOR KEY SHARE",
    )
    .bind(loan_kind_id.into_inner())
    .bind(family_id.into_inner())
    .fetch_optional(&mut *conn)
    .await?
    .ok_or(DomainError::Debt(DebtError::LoanKindNotFound {
        loan_kind_id,
    }))?;

    if deleted_at.is_some() {
        return Err(TxFailure::Domain(DomainError::Debt(
            DebtError::LoanKindDeleted { loan_kind_id },
        )));
    }
    Ok(())
}

pub(super) async fn update_loan_row(
    conn: &mut PgConnection,
    family_id: FamilyId,
    loan: &Loan,
) -> Result<(), TxFailure> {
    let result = sqlx::query(
        "UPDATE debt_loans \
         SET name = $3, lender = $4, loan_kind_id = $5, balance_value = $6, balance_currency = $7, \
             annual_interest_rate = $8, monthly_payment_value = $9, monthly_payment_curr = $10, \
             next_payment_date = $11, payment_due_day = $12, expected_payoff_date = $13, \
             status = $14, deleted_at = $15, linked_account_id = $16 \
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
    .bind(i16::from(loan.payment_due_day()))
    .bind(loan.expected_payoff_date())
    .bind(loan.status().as_str())
    .bind(loan.deleted_at())
    .bind(loan.linked_account_id().map(AccountId::into_inner))
    .execute(conn)
    .await?;

    if result.rows_affected() == 0 {
        return Err(TxFailure::Domain(DomainError::Internal {
            message: "Loan row to update was not found in its family".to_owned(),
        }));
    }
    Ok(())
}

pub(super) async fn finish_tx<T>(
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
        Err(TxFailure::Db(err) | TxFailure::UniqueViolation(err)) => Err(err),
    }
}

pub(super) fn internal_err(context: &'static str, err: impl std::fmt::Display) -> DomainError {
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
            linked_account_id: None,
            principal_value: Decimal::new(1_000_000, 2),
            principal_currency: "EUR".to_owned(),
            balance_value: Decimal::new(750_000, 2),
            balance_currency: "EUR".to_owned(),
            annual_interest_rate: Decimal::new(2499, 4),
            monthly_payment_value: Decimal::new(25_000, 2),
            monthly_payment_curr: "EUR".to_owned(),
            next_payment_date: date,
            payment_due_day: 15,
            opened_date: date,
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

        for invalid_day in [0_i16, 32_i16] {
            let mut bad_day = valid_row();
            bad_day.payment_due_day = invalid_day;
            assert!(matches!(
                reconstitute_loan(bad_day),
                Err(DomainError::Internal { .. })
            ));
        }
    }
}
