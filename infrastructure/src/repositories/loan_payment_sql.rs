//! Aurora DSQL persistence helpers for `LoanPayment` writes and keyset queries.

use chrono::{DateTime, NaiveDate, Utc};
use sqlx::{PgConnection, PgPool, Postgres, Transaction, types::Decimal};
use tracing::warn;
use uuid::Uuid;

use domain::{
    accounts::AccountKind,
    debt::{
        DebtError, LinkedCard, Loan, LoanPayment, LoanPaymentIdempotencyPayload,
        LoanPaymentListFilter, LoanPaymentParams, PaymentPurpose, RecordLoanPaymentOutcome,
    },
    errors::DomainError,
    events::DomainEvent,
    ledger::AccountAccess,
    shared_kernel::{
        AccountId, CurrencyCode, FamilyId, LoanId, LoanPaymentId, MemberId, NonNegativeMoney,
        PositiveMoney, TransactionId,
    },
};

use super::linked_card_balance::read_card_balance;
use super::loan_repository::{
    LoanRow, SELECT_FOR_UPDATE_SQL, TxFailure, finish_tx, internal_err, parse_non_negative,
    parse_positive, reconstitute_loan, update_loan_row,
};

/// Column list shared by every `debt_loan_payments` read mapped onto [`LoanPaymentRow`].
macro_rules! payment_columns {
    () => {
        "id, loan_id, family_id, paid_date, amount_value, amount_currency, \
         principal_portion, interest_portion, remaining_balance, linked_transaction_id, \
         created_at, idempotency_key, source_account_id, recorded_by, purpose, \
         prev_next_payment_date, prev_payment_due_day, reversed_at, reversed_by, \
         reversal_transaction_id, ledger_attempts, ledger_failed_at, destination_account_id, \
         source_amount_value, source_amount_currency"
    };
}
pub(super) use payment_columns;

const PG_UNIQUE_VIOLATION: &str = "23505";
const MAX_LIST_FETCH_LIMIT: u32 = 51;

const SELECT_PAYMENT_BY_IDEMPOTENCY_SQL: &str = concat!(
    "SELECT ",
    payment_columns!(),
    " FROM debt_loan_payments WHERE family_id = $1 AND idempotency_key = $2"
);

const LOCK_PAYER_ACCOUNT_SQL: &str = "\
    SELECT id, owner_member_id, kind, currency, deleted_at \
    FROM payment_accounts \
    WHERE family_id = $1 AND id = $2 \
    FOR KEY SHARE";

const INSERT_PAYMENT_SQL: &str = "\
    INSERT INTO debt_loan_payments ( \
        id, loan_id, family_id, paid_date, amount_value, amount_currency, \
        principal_portion, interest_portion, remaining_balance, linked_transaction_id, \
        created_at, idempotency_key, source_account_id, recorded_by, purpose, \
        prev_next_payment_date, prev_payment_due_day, reversed_at, reversed_by, \
        reversal_transaction_id, ledger_attempts, last_republished_at, ledger_failed_at, \
        destination_account_id, source_amount_value, source_amount_currency \
    ) VALUES ( \
        $1, $2, $3, $4, $5, $6, \
        $7, $8, $9, $10, \
        $11, $12, $13, $14, $15, \
        $16, $17, $18, $19, \
        $20, $21, NULL, $22, \
        $23, $24, $25 \
    )";

/// Locks the linked card while a payment into it is recorded (`LN-26`).
const LOCK_LINKED_CARD_SQL: &str = LOCK_PAYER_ACCOUNT_SQL;

/// Locks a card row before linking it, so two concurrent links of one card conflict (`LN-23`).
const LOCK_CARD_FOR_LINK_SQL: &str = "\
    SELECT id, owner_member_id, kind, currency, deleted_at \
    FROM payment_accounts \
    WHERE family_id = $1 AND id = $2 \
    FOR UPDATE";

const LIST_PAYMENTS_HEAD_SQL: &str = concat!(
    "SELECT ",
    payment_columns!(),
    " FROM debt_loan_payments \
      WHERE family_id = $1 AND loan_id = $2 \
      ORDER BY paid_date DESC, id DESC \
      LIMIT $3"
);

const LIST_PAYMENTS_AFTER_CURSOR_SQL: &str = concat!(
    "SELECT ",
    payment_columns!(),
    " FROM debt_loan_payments \
      WHERE family_id = $1 AND loan_id = $2 AND (paid_date, id) < ($3, $4) \
      ORDER BY paid_date DESC, id DESC \
      LIMIT $5"
);

/// `LN-48` link + `LN-51` reset of the ledger sync bookkeeping for the next step.
const LINK_PAYMENT_TRANSACTION_SQL: &str = "\
    UPDATE debt_loan_payments \
    SET linked_transaction_id = $3, ledger_attempts = 0, last_republished_at = NULL, \
        ledger_failed_at = NULL \
    WHERE family_id = $1 AND id = $2 AND linked_transaction_id IS NULL";

const PAYMENT_EXISTS_SQL: &str = "\
    SELECT EXISTS (SELECT 1 FROM debt_loan_payments WHERE family_id = $1 AND id = $2)";

const SELECT_PAYMENT_BY_ID_SQL: &str = concat!(
    "SELECT ",
    payment_columns!(),
    " FROM debt_loan_payments WHERE family_id = $1 AND loan_id = $2 AND id = $3"
);

const SELECT_LATEST_NON_REVERSED_ID_SQL: &str = "\
    SELECT id \
    FROM debt_loan_payments \
    WHERE family_id = $1 AND loan_id = $2 AND reversed_at IS NULL \
    ORDER BY created_at DESC, id DESC \
    LIMIT 1";

/// `LN-50`: the newest `paid_date` among non-reversed payments (reversed ones are ignored).
const SELECT_LATEST_NON_REVERSED_PAID_AT_SQL: &str = "\
    SELECT paid_date \
    FROM debt_loan_payments \
    WHERE family_id = $1 AND loan_id = $2 AND reversed_at IS NULL \
    ORDER BY paid_date DESC, id DESC \
    LIMIT 1";

const MARK_PAYMENT_REVERSED_SQL: &str = "\
    UPDATE debt_loan_payments \
    SET reversed_at = $4, reversed_by = $5 \
    WHERE family_id = $1 AND loan_id = $2 AND id = $3 AND reversed_at IS NULL";

/// `LN-31` link + `LN-51` reset of the ledger sync bookkeeping.
const LINK_PAYMENT_REVERSAL_TRANSACTION_SQL: &str = "\
    UPDATE debt_loan_payments \
    SET reversal_transaction_id = $3, ledger_attempts = 0, last_republished_at = NULL, \
        ledger_failed_at = NULL \
    WHERE family_id = $1 AND id = $2 AND reversal_transaction_id IS NULL";

pub(super) struct RecordPaymentAttempt<'a> {
    pub family_id: FamilyId,
    pub loan_id: LoanId,
    pub source_account_id: AccountId,
    pub idempotency_key: Uuid,
    pub expected: &'a LoanPaymentIdempotencyPayload,
}

#[derive(Debug, Clone, Copy)]
enum LinkStep {
    Payment,
    Reversal,
}

type PaymentAmounts = (
    PositiveMoney,
    NonNegativeMoney,
    NonNegativeMoney,
    NonNegativeMoney,
);

type ReversalLinks = (
    Option<TransactionId>,
    Option<MemberId>,
    Option<TransactionId>,
);

#[derive(sqlx::FromRow)]
pub(super) struct LoanPaymentRow {
    pub(super) id: Uuid,
    pub(super) loan_id: Uuid,
    pub(super) family_id: Uuid,
    pub(super) paid_date: NaiveDate,
    pub(super) amount_value: Decimal,
    pub(super) amount_currency: String,
    pub(super) principal_portion: Decimal,
    pub(super) interest_portion: Decimal,
    pub(super) remaining_balance: Decimal,
    pub(super) linked_transaction_id: Option<Uuid>,
    pub(super) created_at: DateTime<Utc>,
    pub(super) idempotency_key: Uuid,
    pub(super) source_account_id: Uuid,
    pub(super) recorded_by: Uuid,
    pub(super) purpose: String,
    pub(super) prev_next_payment_date: NaiveDate,
    pub(super) prev_payment_due_day: i16,
    pub(super) reversed_at: Option<DateTime<Utc>>,
    pub(super) reversed_by: Option<Uuid>,
    pub(super) reversal_transaction_id: Option<Uuid>,
    pub(super) ledger_attempts: i16,
    pub(super) ledger_failed_at: Option<DateTime<Utc>>,
    pub(super) destination_account_id: Option<Uuid>,
    pub(super) source_amount_value: Option<Decimal>,
    pub(super) source_amount_currency: Option<String>,
}

#[derive(sqlx::FromRow)]
struct PayerAccountRow {
    id: Uuid,
    owner_member_id: Uuid,
    kind: String,
    currency: String,
    deleted_at: Option<DateTime<Utc>>,
}

pub(super) async fn attempt_record_payment<F>(
    pool: &PgPool,
    params: &RecordPaymentAttempt<'_>,
    op: &F,
) -> Result<Result<(RecordLoanPaymentOutcome, Vec<DomainEvent>), DomainError>, sqlx::Error>
where
    F: Fn(
        &mut Loan,
        &AccountAccess,
        Option<&LinkedCard>,
        Option<NaiveDate>,
    ) -> Result<(LoanPayment, Vec<DomainEvent>), DomainError>,
{
    let mut tx = pool.begin().await?;
    let result = run_record_payment(&mut tx, params, op).await;
    finish_record_payment_tx(pool, tx, params, result).await
}

pub(super) async fn attempt_reverse_payment<F>(
    pool: &PgPool,
    family_id: FamilyId,
    loan_id: LoanId,
    payment_id: LoanPaymentId,
    op: &F,
) -> Result<Result<(LoanPayment, Vec<DomainEvent>), DomainError>, sqlx::Error>
where
    F: Fn(
        &mut Loan,
        &mut LoanPayment,
        Option<LoanPaymentId>,
        &AccountAccess,
    ) -> Result<Vec<DomainEvent>, DomainError>,
{
    let mut tx = pool.begin().await?;
    let result = run_reverse_payment(&mut tx, family_id, loan_id, payment_id, op).await;
    finish_tx(tx, result).await
}

pub(super) async fn fetch_payments_keyset(
    pool: &PgPool,
    family_id: FamilyId,
    loan_id: LoanId,
    filter: &LoanPaymentListFilter,
) -> Result<Vec<LoanPayment>, DomainError> {
    let mut tx = pool
        .begin_with("BEGIN READ ONLY")
        .await
        .map_err(|err| internal_err("Failed to begin read-only loan payments list tx", err))?;

    let fetch_limit = i64::from(filter.fetch_limit.clamp(1, MAX_LIST_FETCH_LIMIT));
    let rows = match filter.cursor {
        Some((paid_date, cursor_id)) => {
            sqlx::query_as::<_, LoanPaymentRow>(LIST_PAYMENTS_AFTER_CURSOR_SQL)
                .bind(family_id.into_inner())
                .bind(loan_id.into_inner())
                .bind(paid_date)
                .bind(cursor_id.into_inner())
                .bind(fetch_limit)
                .fetch_all(&mut *tx)
                .await
        }
        None => {
            sqlx::query_as::<_, LoanPaymentRow>(LIST_PAYMENTS_HEAD_SQL)
                .bind(family_id.into_inner())
                .bind(loan_id.into_inner())
                .bind(fetch_limit)
                .fetch_all(&mut *tx)
                .await
        }
    }
    .map_err(|err| internal_err("Failed to list debt_loan_payments rows", err))?;

    tx.commit()
        .await
        .map_err(|err| internal_err("Failed to commit read-only loan payments list tx", err))?;

    rows.into_iter().map(reconstitute_loan_payment).collect()
}

pub(super) async fn attempt_link_payment_transaction(
    pool: &PgPool,
    family_id: FamilyId,
    payment_id: LoanPaymentId,
    transaction_id: TransactionId,
) -> Result<(), sqlx::Error> {
    attempt_link_step(
        pool,
        LINK_PAYMENT_TRANSACTION_SQL,
        LinkStep::Payment,
        (family_id, payment_id, transaction_id),
    )
    .await
}

pub(super) async fn attempt_link_payment_reversal_transaction(
    pool: &PgPool,
    family_id: FamilyId,
    payment_id: LoanPaymentId,
    reversal_transaction_id: TransactionId,
) -> Result<(), sqlx::Error> {
    attempt_link_step(
        pool,
        LINK_PAYMENT_REVERSAL_TRANSACTION_SQL,
        LinkStep::Reversal,
        (family_id, payment_id, reversal_transaction_id),
    )
    .await
}

/// Runs one idempotent link `UPDATE`; when it touches 0 rows and the payment does not exist in
/// the family, logs a warning (the message is still acknowledged).
async fn attempt_link_step(
    pool: &PgPool,
    sql: &'static str,
    step: LinkStep,
    (family_id, payment_id, transaction_id): (FamilyId, LoanPaymentId, TransactionId),
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    let result = sqlx::query(sql)
        .bind(family_id.into_inner())
        .bind(payment_id.into_inner())
        .bind(transaction_id.into_inner())
        .execute(&mut *tx)
        .await?;
    let exists = if result.rows_affected() == 0 {
        sqlx::query_scalar::<_, bool>(PAYMENT_EXISTS_SQL)
            .bind(family_id.into_inner())
            .bind(payment_id.into_inner())
            .fetch_one(&mut *tx)
            .await?
    } else {
        true
    };
    tx.commit().await?;
    if !exists {
        warn!(
            %family_id,
            %payment_id,
            %transaction_id,
            ?step,
            "ledger link for unknown loan payment acknowledged without effect"
        );
    }
    Ok(())
}

async fn run_reverse_payment<F>(
    conn: &mut PgConnection,
    family_id: FamilyId,
    loan_id: LoanId,
    payment_id: LoanPaymentId,
    op: &F,
) -> Result<(LoanPayment, Vec<DomainEvent>), TxFailure>
where
    F: Fn(
        &mut Loan,
        &mut LoanPayment,
        Option<LoanPaymentId>,
        &AccountAccess,
    ) -> Result<Vec<DomainEvent>, DomainError>,
{
    let mut loan = lock_loan(conn, family_id, loan_id).await?;
    let mut payment = fetch_payment_by_id(conn, family_id, loan_id, payment_id).await?;
    let latest_id = fetch_latest_non_reversed_id(conn, family_id, loan_id).await?;
    let payer_account = lock_payer_account(conn, family_id, payment.source_account_id()).await?;
    let events = op(&mut loan, &mut payment, latest_id, &payer_account)?;
    update_loan_row(conn, family_id, &loan).await?;
    mark_payment_reversed_row(conn, family_id, &payment).await?;
    Ok((payment, events))
}

async fn fetch_payment_by_id(
    conn: &mut PgConnection,
    family_id: FamilyId,
    loan_id: LoanId,
    payment_id: LoanPaymentId,
) -> Result<LoanPayment, TxFailure> {
    let row = sqlx::query_as::<_, LoanPaymentRow>(SELECT_PAYMENT_BY_ID_SQL)
        .bind(family_id.into_inner())
        .bind(loan_id.into_inner())
        .bind(payment_id.into_inner())
        .fetch_optional(conn)
        .await?
        .ok_or(DomainError::Debt(DebtError::LoanPaymentNotFound {
            payment_id,
        }))?;
    Ok(reconstitute_loan_payment(row)?)
}

async fn fetch_latest_non_reversed_id(
    conn: &mut PgConnection,
    family_id: FamilyId,
    loan_id: LoanId,
) -> Result<Option<LoanPaymentId>, TxFailure> {
    let raw = sqlx::query_scalar::<_, Uuid>(SELECT_LATEST_NON_REVERSED_ID_SQL)
        .bind(family_id.into_inner())
        .bind(loan_id.into_inner())
        .fetch_optional(conn)
        .await?;
    raw.map(|id| {
        LoanPaymentId::try_from_uuid(id)
            .map_err(|err| TxFailure::Domain(internal_err("Invalid latest payment id", err)))
    })
    .transpose()
}

async fn fetch_latest_non_reversed_paid_date(
    conn: &mut PgConnection,
    family_id: FamilyId,
    loan_id: LoanId,
) -> Result<Option<NaiveDate>, sqlx::Error> {
    sqlx::query_scalar::<_, NaiveDate>(SELECT_LATEST_NON_REVERSED_PAID_AT_SQL)
        .bind(family_id.into_inner())
        .bind(loan_id.into_inner())
        .fetch_optional(conn)
        .await
}

async fn mark_payment_reversed_row(
    conn: &mut PgConnection,
    family_id: FamilyId,
    payment: &LoanPayment,
) -> Result<(), TxFailure> {
    let result = sqlx::query(MARK_PAYMENT_REVERSED_SQL)
        .bind(family_id.into_inner())
        .bind(payment.loan_id().into_inner())
        .bind(payment.id().into_inner())
        .bind(payment.reversed_at())
        .bind(payment.reversed_by().map(MemberId::into_inner))
        .execute(conn)
        .await?;
    if result.rows_affected() != 1 {
        return Err(TxFailure::Domain(DomainError::Internal {
            message: "Loan payment reversal update affected zero rows".to_owned(),
        }));
    }
    Ok(())
}

async fn run_record_payment<F>(
    conn: &mut PgConnection,
    params: &RecordPaymentAttempt<'_>,
    op: &F,
) -> Result<(RecordLoanPaymentOutcome, Vec<DomainEvent>), TxFailure>
where
    F: Fn(
        &mut Loan,
        &AccountAccess,
        Option<&LinkedCard>,
        Option<NaiveDate>,
    ) -> Result<(LoanPayment, Vec<DomainEvent>), DomainError>,
{
    if let Some(row) =
        fetch_payment_by_idempotency(conn, params.family_id, params.idempotency_key).await?
    {
        let existing = reconstitute_loan_payment(row)?;
        existing.verify_idempotent_replay(params.expected)?;
        return Ok((RecordLoanPaymentOutcome::Replayed(existing), Vec::new()));
    }

    let mut loan = lock_loan(conn, params.family_id, params.loan_id).await?;
    let payer_account =
        lock_payer_account(conn, params.family_id, params.source_account_id).await?;
    let linked_card = match loan.linked_account_id() {
        Some(card_id) => Some(lock_linked_card(conn, params.family_id, card_id).await?),
        None => None,
    };
    let latest_paid_date =
        fetch_latest_non_reversed_paid_date(conn, params.family_id, params.loan_id).await?;
    let (payment, events) = op(
        &mut loan,
        &payer_account,
        linked_card.as_ref(),
        latest_paid_date,
    )?;
    update_loan_row(conn, params.family_id, &loan).await?;
    insert_payment_row(conn, &payment).await?;
    Ok((RecordLoanPaymentOutcome::Created(payment), events))
}

async fn lock_loan(
    conn: &mut PgConnection,
    family_id: FamilyId,
    loan_id: LoanId,
) -> Result<Loan, TxFailure> {
    let row = sqlx::query_as::<_, LoanRow>(SELECT_FOR_UPDATE_SQL)
        .bind(family_id.into_inner())
        .bind(loan_id.into_inner())
        .fetch_optional(conn)
        .await?
        .ok_or(DomainError::Debt(DebtError::LoanNotFound { loan_id }))?;
    Ok(reconstitute_loan(row)?)
}

async fn lock_payer_account(
    conn: &mut PgConnection,
    family_id: FamilyId,
    account_id: AccountId,
) -> Result<AccountAccess, TxFailure> {
    let row = sqlx::query_as::<_, PayerAccountRow>(LOCK_PAYER_ACCOUNT_SQL)
        .bind(family_id.into_inner())
        .bind(account_id.into_inner())
        .fetch_optional(conn)
        .await?
        .ok_or(DomainError::AccountNotFound { account_id })?;
    Ok(reconstitute_payer_account(row)?)
}

/// Locks the linked card (`FOR KEY SHARE`) and reads its ledger-derived balance in the same
/// transaction (`LN-26`).
async fn lock_linked_card(
    conn: &mut PgConnection,
    family_id: FamilyId,
    card_id: AccountId,
) -> Result<LinkedCard, TxFailure> {
    let row = sqlx::query_as::<_, PayerAccountRow>(LOCK_LINKED_CARD_SQL)
        .bind(family_id.into_inner())
        .bind(card_id.into_inner())
        .fetch_optional(&mut *conn)
        .await?
        .ok_or(DomainError::AccountNotFound {
            account_id: card_id,
        })?;
    let access = reconstitute_payer_account(row)?;
    let balance =
        read_card_balance(conn, family_id, card_id)
            .await?
            .ok_or(DomainError::AccountNotFound {
                account_id: card_id,
            })?;
    Ok(LinkedCard { access, balance })
}

/// Locks a card account `FOR UPDATE` before linking it (`LN-23`, `LN-57`).
pub(super) async fn lock_card_for_link(
    conn: &mut PgConnection,
    family_id: FamilyId,
    card_id: AccountId,
) -> Result<AccountAccess, TxFailure> {
    let row = sqlx::query_as::<_, PayerAccountRow>(LOCK_CARD_FOR_LINK_SQL)
        .bind(family_id.into_inner())
        .bind(card_id.into_inner())
        .fetch_optional(conn)
        .await?
        .ok_or(DomainError::AccountNotFound {
            account_id: card_id,
        })?;
    Ok(reconstitute_payer_account(row)?)
}

async fn fetch_payment_by_idempotency(
    conn: &mut PgConnection,
    family_id: FamilyId,
    idempotency_key: Uuid,
) -> Result<Option<LoanPaymentRow>, sqlx::Error> {
    sqlx::query_as::<_, LoanPaymentRow>(SELECT_PAYMENT_BY_IDEMPOTENCY_SQL)
        .bind(family_id.into_inner())
        .bind(idempotency_key)
        .fetch_optional(conn)
        .await
}

async fn insert_payment_row(
    conn: &mut PgConnection,
    payment: &LoanPayment,
) -> Result<(), TxFailure> {
    let result = sqlx::query(INSERT_PAYMENT_SQL)
        .bind(payment.id().into_inner())
        .bind(payment.loan_id().into_inner())
        .bind(payment.family_id().into_inner())
        .bind(payment.paid_date())
        .bind(payment.amount().amount())
        .bind(payment.amount().currency().as_str())
        .bind(payment.principal_portion().amount())
        .bind(payment.interest_portion().amount())
        .bind(payment.remaining_balance().amount())
        .bind(
            payment
                .linked_transaction_id()
                .map(TransactionId::into_inner),
        )
        .bind(payment.created_at())
        .bind(payment.idempotency_key())
        .bind(payment.source_account_id().into_inner())
        .bind(payment.recorded_by().into_inner())
        .bind(payment.purpose().as_str())
        .bind(payment.prev_next_payment_date())
        .bind(i16::from(payment.prev_payment_due_day()))
        .bind(payment.reversed_at())
        .bind(payment.reversed_by().map(MemberId::into_inner))
        .bind(
            payment
                .reversal_transaction_id()
                .map(TransactionId::into_inner),
        )
        .bind(ledger_attempts_to_sql(payment.ledger_attempts()))
        .bind(payment.ledger_failed_at())
        .bind(payment.destination_account_id().map(AccountId::into_inner))
        .bind(payment.source_amount().map(PositiveMoney::amount))
        .bind(
            payment
                .source_amount()
                .map(|source| source.currency().as_str().to_owned()),
        )
        .execute(conn)
        .await;

    match result {
        Ok(_) => Ok(()),
        Err(err) if is_unique_violation(&err) => Err(TxFailure::UniqueViolation(err)),
        Err(err) => Err(TxFailure::Db(err)),
    }
}

async fn finish_record_payment_tx(
    pool: &PgPool,
    tx: Transaction<'_, Postgres>,
    params: &RecordPaymentAttempt<'_>,
    result: Result<(RecordLoanPaymentOutcome, Vec<DomainEvent>), TxFailure>,
) -> Result<Result<(RecordLoanPaymentOutcome, Vec<DomainEvent>), DomainError>, sqlx::Error> {
    match result {
        Ok(value) => commit_record_payment_tx(pool, tx, params, value).await,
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

async fn commit_record_payment_tx(
    pool: &PgPool,
    tx: Transaction<'_, Postgres>,
    params: &RecordPaymentAttempt<'_>,
    value: (RecordLoanPaymentOutcome, Vec<DomainEvent>),
) -> Result<Result<(RecordLoanPaymentOutcome, Vec<DomainEvent>), DomainError>, sqlx::Error> {
    match tx.commit().await {
        Ok(()) => Ok(Ok(value)),
        Err(err) if is_unique_violation(&err) => resolve_idempotent_race(pool, params, err).await,
        Err(err) => Err(err),
    }
}

async fn resolve_idempotent_race(
    pool: &PgPool,
    params: &RecordPaymentAttempt<'_>,
    original_err: sqlx::Error,
) -> Result<Result<(RecordLoanPaymentOutcome, Vec<DomainEvent>), DomainError>, sqlx::Error> {
    let mut tx = pool.begin_with("BEGIN READ ONLY").await?;
    let row =
        fetch_payment_by_idempotency(&mut tx, params.family_id, params.idempotency_key).await?;
    tx.commit().await?;

    let Some(row) = row else {
        return Err(original_err);
    };
    let existing = match reconstitute_loan_payment(row) {
        Ok(payment) => payment,
        Err(err) => return Ok(Err(err)),
    };
    match existing.verify_idempotent_replay(params.expected) {
        Ok(()) => Ok(Ok((
            RecordLoanPaymentOutcome::Replayed(existing),
            Vec::new(),
        ))),
        Err(err) => Ok(Err(err)),
    }
}

fn is_unique_violation(err: &sqlx::Error) -> bool {
    matches!(
        err,
        sqlx::Error::Database(db_err) if db_err.code().as_deref() == Some(PG_UNIQUE_VIOLATION)
    )
}

/// `ledger_attempts` is `SMALLINT`; the domain counter never exceeds `MAX_LEDGER_ATTEMPTS`.
fn ledger_attempts_to_sql(attempts: u16) -> i16 {
    i16::try_from(attempts).unwrap_or(i16::MAX)
}

fn reconstitute_payer_account(row: PayerAccountRow) -> Result<AccountAccess, DomainError> {
    let kind = AccountKind::try_from(row.kind.as_str())
        .map_err(|err| internal_err("Invalid persisted account kind", err))?;
    let currency = CurrencyCode::try_new(row.currency.trim())
        .map_err(|err| internal_err("Invalid persisted account currency", err))?;
    Ok(AccountAccess {
        account_id: AccountId::try_from_uuid(row.id)
            .map_err(|err| internal_err("Invalid persisted account id", err))?,
        owner_member_id: MemberId::try_from_uuid(row.owner_member_id)
            .map_err(|err| internal_err("Invalid persisted account owner_member_id", err))?,
        kind,
        currency,
        is_deleted: row.deleted_at.is_some(),
    })
}

fn parse_payment_amounts(row: &LoanPaymentRow) -> Result<PaymentAmounts, DomainError> {
    let amount = parse_positive(row.amount_value, &row.amount_currency, "amount")?;
    let principal = parse_non_negative(
        row.principal_portion,
        &row.amount_currency,
        "principal_portion",
    )?;
    let interest = parse_non_negative(
        row.interest_portion,
        &row.amount_currency,
        "interest_portion",
    )?;
    let balance = parse_non_negative(
        row.remaining_balance,
        &row.amount_currency,
        "remaining_balance",
    )?;
    Ok((amount, principal, interest, balance))
}

/// `source_amount` of a cross-currency payment (`LN-55`): both columns or neither.
fn parse_source_amount(row: &LoanPaymentRow) -> Result<Option<PositiveMoney>, DomainError> {
    match (
        row.source_amount_value,
        row.source_amount_currency.as_deref(),
    ) {
        (Some(value), Some(currency)) => parse_positive(value, currency, "source_amount").map(Some),
        (None, None) => Ok(None),
        _ => Err(DomainError::Internal {
            message: "Corrupt persisted source_amount columns on debt_loan_payments".to_owned(),
        }),
    }
}

fn parse_reversal_links(row: &LoanPaymentRow) -> Result<ReversalLinks, DomainError> {
    let linked = row
        .linked_transaction_id
        .map(TransactionId::try_from_uuid)
        .transpose()
        .map_err(|err| internal_err("Invalid persisted linked_transaction_id", err))?;
    let reversed_by = row
        .reversed_by
        .map(MemberId::try_from_uuid)
        .transpose()
        .map_err(|err| internal_err("Invalid persisted reversed_by", err))?;
    let reversal_tx = row
        .reversal_transaction_id
        .map(TransactionId::try_from_uuid)
        .transpose()
        .map_err(|err| internal_err("Invalid persisted reversal_transaction_id", err))?;
    Ok((linked, reversed_by, reversal_tx))
}

/// Parses `purpose`, `prev_payment_due_day` and `ledger_attempts` (`LN-16`, `LN-28`, `LN-51`).
fn parse_schedule_and_bookkeeping(
    row: &LoanPaymentRow,
) -> Result<(PaymentPurpose, u8, u16), DomainError> {
    let purpose = PaymentPurpose::try_from(row.purpose.as_str())
        .map_err(|err| internal_err("Invalid persisted payment purpose", err))?;
    let due_day = u8::try_from(row.prev_payment_due_day)
        .ok()
        .filter(|day| (1..=31).contains(day))
        .ok_or_else(|| {
            internal_err(
                "Invalid persisted prev_payment_due_day",
                row.prev_payment_due_day,
            )
        })?;
    let attempts = u16::try_from(row.ledger_attempts)
        .map_err(|err| internal_err("Invalid persisted ledger_attempts", err))?;
    Ok((purpose, due_day, attempts))
}

pub(super) fn reconstitute_loan_payment(row: LoanPaymentRow) -> Result<LoanPayment, DomainError> {
    let (amount, principal_portion, interest_portion, remaining_balance) =
        parse_payment_amounts(&row)?;
    let (linked_transaction_id, reversed_by, reversal_transaction_id) = parse_reversal_links(&row)?;
    let (purpose, prev_payment_due_day, ledger_attempts) = parse_schedule_and_bookkeeping(&row)?;

    Ok(LoanPayment::reconstitute(LoanPaymentParams {
        id: LoanPaymentId::try_from_uuid(row.id)
            .map_err(|err| internal_err("Invalid persisted loan payment id", err))?,
        loan_id: LoanId::try_from_uuid(row.loan_id)
            .map_err(|err| internal_err("Invalid persisted loan payment loan_id", err))?,
        family_id: FamilyId::try_from_uuid(row.family_id)
            .map_err(|err| internal_err("Invalid persisted loan payment family_id", err))?,
        source_account_id: AccountId::try_from_uuid(row.source_account_id)
            .map_err(|err| internal_err("Invalid persisted source_account_id", err))?,
        destination_account_id: row
            .destination_account_id
            .map(AccountId::try_from_uuid)
            .transpose()
            .map_err(|err| internal_err("Invalid persisted destination_account_id", err))?,
        recorded_by: MemberId::try_from_uuid(row.recorded_by)
            .map_err(|err| internal_err("Invalid persisted recorded_by", err))?,
        paid_date: row.paid_date,
        amount,
        source_amount: parse_source_amount(&row)?,
        principal_portion,
        interest_portion,
        remaining_balance,
        purpose,
        prev_next_payment_date: row.prev_next_payment_date,
        prev_payment_due_day,
        linked_transaction_id,
        idempotency_key: row.idempotency_key,
        created_at: row.created_at,
        reversed_at: row.reversed_at,
        reversed_by,
        reversal_transaction_id,
        ledger_attempts,
        ledger_failed_at: row.ledger_failed_at,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_payment_row() -> LoanPaymentRow {
        LoanPaymentRow {
            id: LoanPaymentId::now_v7().into_inner(),
            loan_id: LoanId::new_v4().into_inner(),
            family_id: FamilyId::new_v4().into_inner(),
            paid_date: NaiveDate::from_ymd_opt(2026, 12, 15).unwrap(),
            amount_value: Decimal::new(25_000, 2),
            amount_currency: "EUR ".to_owned(),
            principal_portion: Decimal::new(24_000, 2),
            interest_portion: Decimal::new(1_000, 2),
            remaining_balance: Decimal::new(76_000, 2),
            linked_transaction_id: None,
            created_at: Utc::now(),
            idempotency_key: Uuid::new_v4(),
            source_account_id: AccountId::new_v4().into_inner(),
            recorded_by: MemberId::new_v4().into_inner(),
            purpose: "installment".to_owned(),
            prev_next_payment_date: NaiveDate::from_ymd_opt(2026, 12, 15).unwrap(),
            prev_payment_due_day: 15,
            reversed_at: None,
            reversed_by: None,
            reversal_transaction_id: None,
            ledger_attempts: 0,
            ledger_failed_at: None,
            destination_account_id: None,
            source_amount_value: None,
            source_amount_currency: None,
        }
    }

    #[test]
    fn reconstitute_loan_payment_trims_currency_and_maps_fields() {
        let row = valid_payment_row();
        let payment = reconstitute_loan_payment(row).expect("valid payment row");
        assert_eq!(payment.amount().currency().as_str(), "EUR");
        assert_eq!(payment.purpose(), PaymentPurpose::Installment);
        assert_eq!(payment.prev_payment_due_day(), 15);
        assert_eq!(payment.ledger_status(), "pending");

        let mut failed = valid_payment_row();
        failed.ledger_attempts = 8;
        failed.ledger_failed_at = Some(Utc::now());
        let failed = reconstitute_loan_payment(failed).expect("valid failed row");
        assert_eq!(failed.ledger_attempts(), 8);
        assert_eq!(failed.ledger_status(), "failed");
    }

    #[test]
    fn reconstitute_loan_payment_rejects_v4_id_and_negative_portions() {
        let mut bad_id = valid_payment_row();
        bad_id.id = Uuid::new_v4();
        assert!(matches!(
            reconstitute_loan_payment(bad_id),
            Err(DomainError::Internal { .. })
        ));

        let mut bad_principal = valid_payment_row();
        bad_principal.principal_portion = Decimal::new(-1, 2);
        assert!(matches!(
            reconstitute_loan_payment(bad_principal),
            Err(DomainError::Internal { .. })
        ));

        let mut bad_interest = valid_payment_row();
        bad_interest.interest_portion = Decimal::new(-1, 2);
        assert!(matches!(
            reconstitute_loan_payment(bad_interest),
            Err(DomainError::Internal { .. })
        ));
    }

    #[test]
    fn reconstitute_loan_payment_rejects_corrupt_purpose_due_day_and_attempts() {
        let mut bad_purpose = valid_payment_row();
        bad_purpose.purpose = "bonus".to_owned();
        let mut bad_day = valid_payment_row();
        bad_day.prev_payment_due_day = 32;
        let mut bad_attempts = valid_payment_row();
        bad_attempts.ledger_attempts = -1;
        for row in [bad_purpose, bad_day, bad_attempts] {
            assert!(matches!(
                reconstitute_loan_payment(row),
                Err(DomainError::Internal { .. })
            ));
        }
    }
}
