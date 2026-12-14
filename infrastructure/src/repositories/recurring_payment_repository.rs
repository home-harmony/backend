//! Aurora DSQL persistence adapters for [`RecurringPaymentRepository`] and [`LoanLinkReader`]
//! (`RC-14`, `RC-15`, `RC-22..34`).

use aurora_dsql_sqlx_connector::{OCCRetryConfig, retry_on_occ};
use chrono::{DateTime, NaiveDate, Utc};
use serde_json::Value;
use sqlx::{PgConnection, PgPool, types::Decimal};
use uuid::Uuid;

use domain::{
    errors::DomainError,
    events::DomainEvent,
    ledger::{AccountAccess, Category},
    recurring::{
        LinkedLoanStatus, LinkedLoanView, LoanLinkReader, PaymentFrequency, RawFrequencyConfig,
        RecordIdempotencyPayload, RecordListFilter, RecordPaymentOutcome, RecordSweepClaim,
        RecurringError, RecurringKind, RecurringListFilter, RecurringName, RecurringNotes,
        RecurringPayment, RecurringPaymentParams, RecurringPaymentRecord,
        RecurringPaymentRepository, Schedule,
    },
    shared_kernel::{
        AccountId, CategoryId, CurrencyCode, FamilyId, LoanId, PositiveMoney, RecurringPaymentId,
        RecurringPaymentRecordId, TransactionId, Updated,
    },
};

use super::loan_repository::{TxFailure, finish_tx, internal_err};
use super::recurring_record_sql::{
    RecordAttempt, attempt_link_record_reversal_transaction, attempt_link_record_transaction,
    attempt_record_payment, attempt_reverse_record, fetch_records_keyset,
};
use super::recurring_sweep_sql::{SweepScan, attempt_claim_pending_ledgerization};

/// Column list shared by every `recurring_payments` read mapped onto [`RecurringPaymentRow`].
macro_rules! recurring_columns {
    () => {
        "id, family_id, name, kind, amount_value, amount_currency, is_variable_amount, \
         frequency, frequency_config, payment_account_id, category_id, linked_loan_id, \
         next_due_date, is_active, notes, created_at, deleted_at"
    };
}

const FIND_BY_ID_SQL: &str = concat!(
    "SELECT ",
    recurring_columns!(),
    " FROM recurring_payments WHERE family_id = $1 AND id = $2"
);

/// `RC-15` / Q10: soft-deleted never listed; `$2 = true` adds inactive items.
const LIST_SQL: &str = concat!(
    "SELECT ",
    recurring_columns!(),
    " FROM recurring_payments \
      WHERE family_id = $1 AND deleted_at IS NULL AND ($2 OR is_active = true) \
      ORDER BY next_due_date ASC NULLS LAST, name ASC, id ASC"
);

/// As [`LIST_SQL`], restricted to the items linked to loan `$3`.
const LIST_BY_LOAN_SQL: &str = concat!(
    "SELECT ",
    recurring_columns!(),
    " FROM recurring_payments \
      WHERE family_id = $1 AND deleted_at IS NULL AND ($2 OR is_active = true) \
        AND linked_loan_id = $3 \
      ORDER BY next_due_date ASC NULLS LAST, name ASC, id ASC"
);

pub(super) const SELECT_FOR_UPDATE_SQL: &str = concat!(
    "SELECT ",
    recurring_columns!(),
    " FROM recurring_payments WHERE family_id = $1 AND id = $2 FOR UPDATE"
);

const INSERT_SQL: &str = "\
    INSERT INTO recurring_payments ( \
        id, family_id, name, kind, amount_value, amount_currency, is_variable_amount, \
        frequency, frequency_config, payment_account_id, category_id, linked_loan_id, \
        next_due_date, is_active, notes, created_at, deleted_at \
    ) VALUES ( \
        $1, $2, $3, $4, $5, $6, $7, \
        $8, $9, $10, $11, $12, \
        $13, $14, $15, $16, $17 \
    )";

const UPDATE_SQL: &str = "\
    UPDATE recurring_payments \
    SET name = $3, kind = $4, amount_value = $5, amount_currency = $6, is_variable_amount = $7, \
        frequency = $8, frequency_config = $9, payment_account_id = $10, category_id = $11, \
        linked_loan_id = $12, next_due_date = $13, is_active = $14, notes = $15, deleted_at = $16 \
    WHERE family_id = $1 AND id = $2";

const LINKED_LOAN_SQL: &str = "\
    SELECT id, family_id, principal_currency, status, deleted_at \
    FROM debt_loans \
    WHERE family_id = $1 AND id = $2";

/// Aurora DSQL implementation of [`RecurringPaymentRepository`].
#[derive(Debug, Clone)]
pub struct DsqlRecurringPaymentRepository {
    pool: PgPool,
    occ_config: OCCRetryConfig,
}

/// Aurora DSQL implementation of [`LoanLinkReader`] over `debt_loans` (ADR-0023 amendment).
#[derive(Debug, Clone)]
pub struct DsqlLoanLinkReader {
    pool: PgPool,
}

#[derive(sqlx::FromRow)]
pub(super) struct RecurringPaymentRow {
    id: Uuid,
    family_id: Uuid,
    name: String,
    kind: String,
    amount_value: Decimal,
    amount_currency: String,
    is_variable_amount: bool,
    frequency: String,
    frequency_config: Value,
    payment_account_id: Uuid,
    category_id: Uuid,
    linked_loan_id: Option<Uuid>,
    next_due_date: Option<NaiveDate>,
    is_active: bool,
    notes: Option<String>,
    created_at: DateTime<Utc>,
    deleted_at: Option<DateTime<Utc>>,
}

#[derive(sqlx::FromRow)]
struct LinkedLoanRow {
    id: Uuid,
    family_id: Uuid,
    principal_currency: String,
    status: String,
    deleted_at: Option<DateTime<Utc>>,
}

impl DsqlRecurringPaymentRepository {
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

impl DsqlLoanLinkReader {
    /// Creates a reader over `debt_loans`.
    #[must_use]
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

impl RecurringPaymentRepository for DsqlRecurringPaymentRepository {
    async fn find_by_id(
        &self,
        family_id: FamilyId,
        id: RecurringPaymentId,
    ) -> Result<Option<RecurringPayment>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only recurring lookup tx", err))?;
        let row = sqlx::query_as::<_, RecurringPaymentRow>(FIND_BY_ID_SQL)
            .bind(family_id.into_inner())
            .bind(id.into_inner())
            .fetch_optional(&mut *tx)
            .await
            .map_err(|err| internal_err("Failed to query recurring_payments row", err))?;
        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit read-only recurring lookup tx", err))?;
        row.map(reconstitute_recurring_payment).transpose()
    }

    async fn list_for_family(
        &self,
        family_id: FamilyId,
        filter: RecurringListFilter,
    ) -> Result<Vec<RecurringPayment>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only recurring list tx", err))?;
        let rows = match filter.linked_loan_id {
            Some(loan_id) => {
                sqlx::query_as::<_, RecurringPaymentRow>(LIST_BY_LOAN_SQL)
                    .bind(family_id.into_inner())
                    .bind(filter.include_inactive)
                    .bind(loan_id.into_inner())
                    .fetch_all(&mut *tx)
                    .await
            }
            None => {
                sqlx::query_as::<_, RecurringPaymentRow>(LIST_SQL)
                    .bind(family_id.into_inner())
                    .bind(filter.include_inactive)
                    .fetch_all(&mut *tx)
                    .await
            }
        }
        .map_err(|err| internal_err("Failed to list recurring_payments rows", err))?;
        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit read-only recurring list tx", err))?;
        rows.into_iter()
            .map(reconstitute_recurring_payment)
            .collect()
    }

    async fn insert_new(&self, item: &RecurringPayment) -> Result<(), DomainError> {
        retry_on_occ(&self.occ_config, || attempt_insert(&self.pool, item))
            .await
            .map_err(|err| internal_err("Failed to insert RecurringPayment aggregate", err))?
    }

    async fn update<T, F>(
        &self,
        family_id: FamilyId,
        id: RecurringPaymentId,
        op: F,
    ) -> Result<Updated<T>, DomainError>
    where
        T: Send,
        F: Fn(&mut RecurringPayment) -> Result<(T, Vec<DomainEvent>), DomainError> + Send + Sync,
    {
        retry_on_occ(&self.occ_config, || {
            attempt_update(&self.pool, family_id, id, &op)
        })
        .await
        .map_err(|err| internal_err("Failed to update RecurringPayment aggregate", err))?
    }

    async fn record_payment<F>(
        &self,
        family_id: FamilyId,
        id: RecurringPaymentId,
        idempotency_key: Uuid,
        expected: &RecordIdempotencyPayload,
        op: F,
    ) -> Result<(RecordPaymentOutcome, Vec<DomainEvent>), DomainError>
    where
        F: Fn(
                &mut RecurringPayment,
                &AccountAccess,
                &Category,
            ) -> Result<(RecurringPaymentRecord, Vec<DomainEvent>), DomainError>
            + Send
            + Sync,
    {
        let attempt = RecordAttempt {
            family_id,
            recurring_payment_id: id,
            idempotency_key,
            expected,
        };
        retry_on_occ(&self.occ_config, || {
            attempt_record_payment(&self.pool, &attempt, &op)
        })
        .await
        .map_err(|err| internal_err("Failed to record RecurringPaymentRecord", err))?
    }

    async fn reverse_record<F>(
        &self,
        family_id: FamilyId,
        id: RecurringPaymentId,
        record_id: RecurringPaymentRecordId,
        op: F,
    ) -> Result<(RecurringPaymentRecord, Vec<DomainEvent>), DomainError>
    where
        F: Fn(
                &mut RecurringPayment,
                &mut RecurringPaymentRecord,
                Option<RecurringPaymentRecordId>,
                &AccountAccess,
            ) -> Result<Vec<DomainEvent>, DomainError>
            + Send
            + Sync,
    {
        retry_on_occ(&self.occ_config, || {
            attempt_reverse_record(&self.pool, family_id, id, record_id, &op)
        })
        .await
        .map_err(|err| internal_err("Failed to reverse RecurringPaymentRecord", err))?
    }

    async fn list_records_keyset(
        &self,
        family_id: FamilyId,
        id: RecurringPaymentId,
        filter: RecordListFilter,
    ) -> Result<Vec<RecurringPaymentRecord>, DomainError> {
        fetch_records_keyset(&self.pool, family_id, id, filter).await
    }

    async fn link_record_transaction(
        &self,
        family_id: FamilyId,
        record_id: RecurringPaymentRecordId,
        transaction_id: TransactionId,
    ) -> Result<(), DomainError> {
        retry_on_occ(&self.occ_config, || {
            attempt_link_record_transaction(&self.pool, family_id, record_id, transaction_id)
        })
        .await
        .map_err(|err| internal_err("Failed to link transaction to recurring record", err))
    }

    async fn link_record_reversal_transaction(
        &self,
        family_id: FamilyId,
        record_id: RecurringPaymentRecordId,
        reversal_transaction_id: TransactionId,
    ) -> Result<(), DomainError> {
        retry_on_occ(&self.occ_config, || {
            attempt_link_record_reversal_transaction(
                &self.pool,
                family_id,
                record_id,
                reversal_transaction_id,
            )
        })
        .await
        .map_err(|err| {
            internal_err(
                "Failed to link reversal transaction to recurring record",
                err,
            )
        })
    }

    async fn claim_pending_ledgerization(
        &self,
        now: DateTime<Utc>,
        older_than: DateTime<Utc>,
        limit: u32,
    ) -> Result<RecordSweepClaim, DomainError> {
        let scan = SweepScan {
            now,
            cutoff: older_than,
            limit,
        };
        retry_on_occ(&self.occ_config, || {
            attempt_claim_pending_ledgerization(&self.pool, scan)
        })
        .await
        .map_err(|err| internal_err("Failed to claim pending recurring ledgerizations", err))?
    }
}

impl LoanLinkReader for DsqlLoanLinkReader {
    async fn linked_loan(
        &self,
        family_id: FamilyId,
        loan_id: LoanId,
    ) -> Result<Option<LinkedLoanView>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only linked loan tx", err))?;
        let row = sqlx::query_as::<_, LinkedLoanRow>(LINKED_LOAN_SQL)
            .bind(family_id.into_inner())
            .bind(loan_id.into_inner())
            .fetch_optional(&mut *tx)
            .await
            .map_err(|err| internal_err("Failed to query linked debt_loans row", err))?;
        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit read-only linked loan tx", err))?;
        row.map(reconstitute_linked_loan).transpose()
    }
}

fn reconstitute_linked_loan(row: LinkedLoanRow) -> Result<LinkedLoanView, DomainError> {
    let status = match row.status.as_str() {
        "active" => LinkedLoanStatus::Active,
        "paused" => LinkedLoanStatus::Paused,
        "paid_off" => LinkedLoanStatus::PaidOff,
        other => return Err(internal_err("Invalid persisted loan status", other)),
    };
    Ok(LinkedLoanView {
        loan_id: LoanId::try_from_uuid(row.id)
            .map_err(|err| internal_err("Invalid persisted loan id", err))?,
        family_id: FamilyId::try_from_uuid(row.family_id)
            .map_err(|err| internal_err("Invalid persisted loan family_id", err))?,
        currency: parse_currency(&row.principal_currency)?,
        status,
        is_deleted: row.deleted_at.is_some(),
    })
}

async fn attempt_insert(
    pool: &PgPool,
    item: &RecurringPayment,
) -> Result<Result<(), DomainError>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let result = insert_recurring_row(&mut tx, item).await;
    finish_tx(tx, result).await
}

async fn insert_recurring_row(
    conn: &mut PgConnection,
    item: &RecurringPayment,
) -> Result<(), TxFailure> {
    sqlx::query(INSERT_SQL)
        .bind(item.id().into_inner())
        .bind(item.family_id().into_inner())
        .bind(item.name().as_ref())
        .bind(item.kind().as_str())
        .bind(item.amount().amount())
        .bind(item.amount().currency().as_str())
        .bind(item.is_variable_amount())
        .bind(item.schedule().frequency().as_str())
        .bind(frequency_config_json(item.schedule())?)
        .bind(item.payment_account_id().into_inner())
        .bind(item.category_id().into_inner())
        .bind(item.linked_loan_id().map(LoanId::into_inner))
        .bind(item.next_due_date())
        .bind(item.is_active())
        .bind(item.notes().map(AsRef::<str>::as_ref))
        .bind(item.created_at())
        .bind(item.deleted_at())
        .execute(conn)
        .await?;
    Ok(())
}

async fn attempt_update<T, F>(
    pool: &PgPool,
    family_id: FamilyId,
    id: RecurringPaymentId,
    op: &F,
) -> Result<Result<Updated<T>, DomainError>, sqlx::Error>
where
    F: Fn(&mut RecurringPayment) -> Result<(T, Vec<DomainEvent>), DomainError>,
{
    let mut tx = pool.begin().await?;
    let result = run_update(&mut tx, family_id, id, op).await;
    finish_tx(tx, result).await
}

async fn run_update<T, F>(
    conn: &mut PgConnection,
    family_id: FamilyId,
    id: RecurringPaymentId,
    op: &F,
) -> Result<Updated<T>, TxFailure>
where
    F: Fn(&mut RecurringPayment) -> Result<(T, Vec<DomainEvent>), DomainError>,
{
    let mut item = lock_recurring_payment(conn, family_id, id).await?;
    let (value, events) = op(&mut item)?;
    update_recurring_row(conn, &item).await?;
    Ok(Updated { value, events })
}

/// Loads the item `FOR UPDATE` (soft-deleted included); `RecurringPaymentNotFound` otherwise.
pub(super) async fn lock_recurring_payment(
    conn: &mut PgConnection,
    family_id: FamilyId,
    id: RecurringPaymentId,
) -> Result<RecurringPayment, TxFailure> {
    let row = sqlx::query_as::<_, RecurringPaymentRow>(SELECT_FOR_UPDATE_SQL)
        .bind(family_id.into_inner())
        .bind(id.into_inner())
        .fetch_optional(conn)
        .await?
        .ok_or_else(|| not_found(id))?;
    Ok(reconstitute_recurring_payment(row)?)
}

pub(super) fn not_found(recurring_payment_id: RecurringPaymentId) -> DomainError {
    RecurringError::RecurringPaymentNotFound {
        recurring_payment_id,
    }
    .into()
}

pub(super) async fn update_recurring_row(
    conn: &mut PgConnection,
    item: &RecurringPayment,
) -> Result<(), TxFailure> {
    let result = sqlx::query(UPDATE_SQL)
        .bind(item.family_id().into_inner())
        .bind(item.id().into_inner())
        .bind(item.name().as_ref())
        .bind(item.kind().as_str())
        .bind(item.amount().amount())
        .bind(item.amount().currency().as_str())
        .bind(item.is_variable_amount())
        .bind(item.schedule().frequency().as_str())
        .bind(frequency_config_json(item.schedule())?)
        .bind(item.payment_account_id().into_inner())
        .bind(item.category_id().into_inner())
        .bind(item.linked_loan_id().map(LoanId::into_inner))
        .bind(item.next_due_date())
        .bind(item.is_active())
        .bind(item.notes().map(AsRef::<str>::as_ref))
        .bind(item.deleted_at())
        .execute(conn)
        .await?;
    if result.rows_affected() == 0 {
        return Err(TxFailure::Domain(DomainError::Internal {
            message: "Recurring payment row to update was not found in its family".to_owned(),
        }));
    }
    Ok(())
}

/// The stored `frequency_config`: the schedule's raw config, `'{}'` when it has none.
fn frequency_config_json(schedule: &Schedule) -> Result<Value, DomainError> {
    let raw = schedule
        .config()
        .map(|config| config.to_raw())
        .unwrap_or_default();
    if raw == RawFrequencyConfig::default() {
        return Ok(Value::Object(serde_json::Map::new()));
    }
    serde_json::to_value(raw).map_err(|err| internal_err("Cannot serialize frequency_config", err))
}

pub(super) fn reconstitute_recurring_payment(
    row: RecurringPaymentRow,
) -> Result<RecurringPayment, DomainError> {
    let frequency = PaymentFrequency::parse(&row.frequency)
        .map_err(|err| internal_err("Invalid persisted recurring frequency", err))?;
    let raw: RawFrequencyConfig = serde_json::from_value(row.frequency_config)
        .map_err(|err| internal_err("Invalid persisted frequency_config", err))?;
    let schedule = Schedule::from_stored(frequency, raw)
        .map_err(|err| internal_err("Invalid persisted recurring schedule", err))?;
    let kind = RecurringKind::parse(&row.kind)
        .ok_or_else(|| internal_err("Invalid persisted recurring kind", &row.kind))?;
    Ok(RecurringPayment::reconstitute(RecurringPaymentParams {
        id: RecurringPaymentId::try_from_uuid(row.id)
            .map_err(|err| internal_err("Invalid persisted recurring payment id", err))?,
        family_id: FamilyId::try_from_uuid(row.family_id)
            .map_err(|err| internal_err("Invalid persisted recurring family_id", err))?,
        name: RecurringName::try_new(row.name)
            .map_err(|err| internal_err("Invalid persisted recurring name", err))?,
        kind,
        amount: parse_positive(row.amount_value, &row.amount_currency, "amount")?,
        is_variable_amount: row.is_variable_amount,
        schedule,
        payment_account_id: AccountId::try_from_uuid(row.payment_account_id)
            .map_err(|err| internal_err("Invalid persisted recurring payment_account_id", err))?,
        category_id: CategoryId::try_from_uuid(row.category_id)
            .map_err(|err| internal_err("Invalid persisted recurring category_id", err))?,
        linked_loan_id: row
            .linked_loan_id
            .map(LoanId::try_from_uuid)
            .transpose()
            .map_err(|err| internal_err("Invalid persisted recurring linked_loan_id", err))?,
        next_due_date: row.next_due_date,
        is_active: row.is_active,
        notes: row
            .notes
            .map(RecurringNotes::try_new)
            .transpose()
            .map_err(|err| internal_err("Invalid persisted recurring notes", err))?,
        created_at: row.created_at,
        deleted_at: row.deleted_at,
    }))
}

pub(super) fn parse_currency(raw: &str) -> Result<CurrencyCode, DomainError> {
    CurrencyCode::try_new(raw.trim())
        .map_err(|err| internal_err("Invalid persisted recurring currency", err))
}

pub(super) fn parse_positive(
    amount: Decimal,
    raw_currency: &str,
    field: &'static str,
) -> Result<PositiveMoney, DomainError> {
    PositiveMoney::new(amount, parse_currency(raw_currency)?).map_err(|err| {
        internal_err(
            "Invalid persisted positive recurring amount",
            format!("{field}: {err}"),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_row() -> RecurringPaymentRow {
        RecurringPaymentRow {
            id: Uuid::new_v4(),
            family_id: Uuid::new_v4(),
            name: "Water".to_owned(),
            kind: "utility".to_owned(),
            amount_value: Decimal::new(4_500, 2),
            amount_currency: "EUR".to_owned(),
            is_variable_amount: false,
            frequency: "annual".to_owned(),
            frequency_config: serde_json::json!({"due_day": "last", "anchor_month": 2}),
            payment_account_id: Uuid::new_v4(),
            category_id: Uuid::new_v4(),
            linked_loan_id: None,
            next_due_date: NaiveDate::from_ymd_opt(2027, 2, 28),
            is_active: true,
            notes: None,
            created_at: Utc::now(),
            deleted_at: None,
        }
    }

    #[test]
    fn reconstitute_maps_schedule_and_writes_the_same_config_back() {
        let item = reconstitute_recurring_payment(valid_row()).expect("valid row");
        assert_eq!(item.schedule().frequency(), PaymentFrequency::Annual);
        assert_eq!(
            frequency_config_json(item.schedule()).expect("json"),
            serde_json::json!({"due_day": "last", "anchor_month": 2})
        );

        let mut irregular = valid_row();
        irregular.frequency = "irregular".to_owned();
        irregular.frequency_config = serde_json::json!({});
        irregular.next_due_date = None;
        let item = reconstitute_recurring_payment(irregular).expect("irregular row");
        assert!(item.schedule().config().is_none());
        assert_eq!(
            frequency_config_json(item.schedule()).expect("json"),
            serde_json::json!({})
        );
    }

    #[test]
    fn reconstitute_maps_corrupt_values_to_internal_error() {
        let mut bad_kind = valid_row();
        bad_kind.kind = "loan".to_owned();
        let mut bad_config = valid_row();
        bad_config.frequency_config = serde_json::json!({"due_day": 31});
        let mut bad_id = valid_row();
        bad_id.id = Uuid::now_v7();
        let mut bad_amount = valid_row();
        bad_amount.amount_value = Decimal::ZERO;
        for row in [bad_kind, bad_config, bad_id, bad_amount] {
            assert!(matches!(
                reconstitute_recurring_payment(row),
                Err(DomainError::Internal { .. })
            ));
        }
    }
}
