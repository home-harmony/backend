//! Aurora DSQL persistence adapter for [`PaymentAccountRepository`].

use aurora_dsql_sqlx_connector::{OCCRetryConfig, retry_on_occ};
use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool, Postgres, Transaction, types::Decimal};
use uuid::Uuid;

use domain::{
    accounts::{
        AccountKind, AccountName, BankName, LastFour, PaymentAccount, PaymentAccountParams,
        PaymentAccountRepository,
    },
    errors::DomainError,
    events::DomainEvent,
    family::FamilyError,
    shared_kernel::{
        AccountId, CurrencyCode, FamilyId, HexColor, MemberId, PositiveMoney, SignedMoney, Updated,
    },
};

/// Aurora DSQL implementation of [`PaymentAccountRepository`].
#[derive(Debug, Clone)]
pub struct DsqlPaymentAccountRepository {
    pool: PgPool,
    occ_config: OCCRetryConfig,
}

#[derive(sqlx::FromRow)]
struct PaymentAccountRow {
    id: Uuid,
    family_id: Uuid,
    owner_member_id: Uuid,
    name: String,
    kind: String,
    currency: String,
    opening_balance: Decimal,
    credit_limit: Option<Decimal>,
    last_four: Option<String>,
    bank_name: Option<String>,
    color: Option<String>,
    included_in_budget: bool,
    created_at: DateTime<Utc>,
    deleted_at: Option<DateTime<Utc>>,
}

enum TxFailure {
    Db(sqlx::Error),
    Domain(DomainError),
}

impl DsqlPaymentAccountRepository {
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

impl PaymentAccountRepository for DsqlPaymentAccountRepository {
    async fn find_by_id(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
    ) -> Result<Option<PaymentAccount>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only payment account tx", err))?;

        let row = sqlx::query_as::<_, PaymentAccountRow>(
            "SELECT id, family_id, owner_member_id, name, kind, currency, opening_balance, \
                    credit_limit, last_four, bank_name, color, included_in_budget, \
                    created_at, deleted_at \
             FROM payment_accounts \
             WHERE family_id = $1 AND id = $2",
        )
        .bind(family_id.into_inner())
        .bind(account_id.into_inner())
        .fetch_optional(&mut *tx)
        .await
        .map_err(|err| internal_err("Failed to query payment_accounts row", err))?;

        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit read-only payment account tx", err))?;

        row.map(reconstitute_account).transpose()
    }

    async fn list_for_family(
        &self,
        family_id: FamilyId,
        include_deleted: bool,
    ) -> Result<Vec<PaymentAccount>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only accounts list tx", err))?;

        let rows = fetch_family_account_rows(&mut tx, family_id, include_deleted)
            .await
            .map_err(|err| internal_err("Failed to list payment_accounts rows", err))?;

        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit read-only accounts list tx", err))?;

        rows.into_iter().map(reconstitute_account).collect()
    }

    async fn insert_new(&self, account: &PaymentAccount) -> Result<(), DomainError> {
        retry_on_occ(&self.occ_config, || attempt_insert(&self.pool, account))
            .await
            .map_err(|err| internal_err("Failed to insert PaymentAccount aggregate", err))?
    }

    async fn update<T, F>(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
        op: F,
    ) -> Result<Updated<T>, DomainError>
    where
        T: Send,
        F: Fn(&mut PaymentAccount) -> Result<(T, Vec<DomainEvent>), DomainError> + Send + Sync,
    {
        retry_on_occ(&self.occ_config, || {
            attempt_update(&self.pool, family_id, account_id, &op)
        })
        .await
        .map_err(|err| internal_err("Failed to update PaymentAccount aggregate", err))?
    }
}

async fn fetch_family_account_rows(
    conn: &mut PgConnection,
    family_id: FamilyId,
    include_deleted: bool,
) -> Result<Vec<PaymentAccountRow>, sqlx::Error> {
    let query = if include_deleted {
        "SELECT id, family_id, owner_member_id, name, kind, currency, opening_balance, \
                credit_limit, last_four, bank_name, color, included_in_budget, \
                created_at, deleted_at \
         FROM payment_accounts \
         WHERE family_id = $1 \
         ORDER BY created_at ASC, id ASC"
    } else {
        "SELECT id, family_id, owner_member_id, name, kind, currency, opening_balance, \
                credit_limit, last_four, bank_name, color, included_in_budget, \
                created_at, deleted_at \
         FROM payment_accounts \
         WHERE family_id = $1 AND deleted_at IS NULL \
         ORDER BY created_at ASC, id ASC"
    };

    sqlx::query_as::<_, PaymentAccountRow>(query)
        .bind(family_id.into_inner())
        .fetch_all(conn)
        .await
}

/// One `insert_new` attempt; a domain verdict is `Ok(Err(..))` so OCC retry never replays it.
async fn attempt_insert(
    pool: &PgPool,
    account: &PaymentAccount,
) -> Result<Result<(), DomainError>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let result = run_insert(&mut tx, account).await;
    finish_tx(tx, result).await
}

async fn run_insert(conn: &mut PgConnection, account: &PaymentAccount) -> Result<(), TxFailure> {
    verify_active_owner(conn, account.family_id(), account.owner_member_id()).await?;
    insert_account_row(conn, account).await?;
    Ok(())
}

async fn verify_active_owner(
    conn: &mut PgConnection,
    family_id: FamilyId,
    owner_member_id: MemberId,
) -> Result<(), TxFailure> {
    let active = sqlx::query_scalar::<_, i32>(
        "SELECT 1 FROM family_members \
         WHERE family_id = $1 AND id = $2 AND deleted_at IS NULL \
         FOR KEY SHARE",
    )
    .bind(family_id.into_inner())
    .bind(owner_member_id.into_inner())
    .fetch_optional(conn)
    .await?;

    if active.is_none() {
        return Err(TxFailure::Domain(DomainError::Family(
            FamilyError::MemberNotFound {
                member_id: owner_member_id,
            },
        )));
    }
    Ok(())
}

async fn insert_account_row(
    conn: &mut PgConnection,
    account: &PaymentAccount,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO payment_accounts \
             (id, family_id, owner_member_id, name, kind, currency, opening_balance, \
              credit_limit, last_four, bank_name, color, included_in_budget, \
              created_at, deleted_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)",
    )
    .bind(account.id().into_inner())
    .bind(account.family_id().into_inner())
    .bind(account.owner_member_id().into_inner())
    .bind(account.name().as_str())
    .bind(account.kind().as_str())
    .bind(account.currency().as_str())
    .bind(account.opening_balance().amount())
    .bind(account.credit_limit().map(PositiveMoney::amount))
    .bind(account.last_four().map(LastFour::as_str))
    .bind(account.bank_name().map(BankName::as_str))
    .bind(account.color().map(HexColor::as_str))
    .bind(account.included_in_budget())
    .bind(account.created_at())
    .bind(account.deleted_at())
    .execute(conn)
    .await
    .map(|_| ())
}

/// One `update` attempt: lock -> load -> `op` -> write -> commit, all in one transaction.
async fn attempt_update<T, F>(
    pool: &PgPool,
    family_id: FamilyId,
    account_id: AccountId,
    op: &F,
) -> Result<Result<Updated<T>, DomainError>, sqlx::Error>
where
    F: Fn(&mut PaymentAccount) -> Result<(T, Vec<DomainEvent>), DomainError>,
{
    let mut tx = pool.begin().await?;
    let result = run_update(&mut tx, family_id, account_id, op).await;
    finish_tx(tx, result).await
}

async fn run_update<T, F>(
    conn: &mut PgConnection,
    family_id: FamilyId,
    account_id: AccountId,
    op: &F,
) -> Result<Updated<T>, TxFailure>
where
    F: Fn(&mut PaymentAccount) -> Result<(T, Vec<DomainEvent>), DomainError>,
{
    let row = fetch_account_row_for_update(conn, family_id, account_id)
        .await?
        .ok_or(DomainError::AccountNotFound { account_id })?;
    let mut account = reconstitute_account(row)?;
    let (value, events) = op(&mut account)?;
    update_account_row(conn, &account).await?;
    Ok(Updated { value, events })
}

/// Loads one [`PaymentAccount`] of `family_id` (soft-deleted included) inside the caller's
/// transaction, for the linked-card balance read (`LN-25`).
pub(super) async fn fetch_account_in_tx(
    conn: &mut PgConnection,
    family_id: FamilyId,
    account_id: AccountId,
) -> Result<Option<Result<PaymentAccount, DomainError>>, sqlx::Error> {
    let row = sqlx::query_as::<_, PaymentAccountRow>(
        "SELECT id, family_id, owner_member_id, name, kind, currency, opening_balance, \
                credit_limit, last_four, bank_name, color, included_in_budget, \
                created_at, deleted_at \
         FROM payment_accounts \
         WHERE family_id = $1 AND id = $2",
    )
    .bind(family_id.into_inner())
    .bind(account_id.into_inner())
    .fetch_optional(conn)
    .await?;
    Ok(row.map(reconstitute_account))
}

async fn fetch_account_row_for_update(
    conn: &mut PgConnection,
    family_id: FamilyId,
    account_id: AccountId,
) -> Result<Option<PaymentAccountRow>, sqlx::Error> {
    sqlx::query_as::<_, PaymentAccountRow>(
        "SELECT id, family_id, owner_member_id, name, kind, currency, opening_balance, \
                credit_limit, last_four, bank_name, color, included_in_budget, \
                created_at, deleted_at \
         FROM payment_accounts \
         WHERE family_id = $1 AND id = $2 \
         FOR UPDATE",
    )
    .bind(family_id.into_inner())
    .bind(account_id.into_inner())
    .fetch_optional(conn)
    .await
}

async fn update_account_row(
    conn: &mut PgConnection,
    account: &PaymentAccount,
) -> Result<(), TxFailure> {
    let result = sqlx::query(
        "UPDATE payment_accounts \
         SET name = $3, credit_limit = $4, last_four = $5, bank_name = $6, \
             color = $7, included_in_budget = $8, deleted_at = $9 \
         WHERE family_id = $1 AND id = $2",
    )
    .bind(account.family_id().into_inner())
    .bind(account.id().into_inner())
    .bind(account.name().as_str())
    .bind(account.credit_limit().map(PositiveMoney::amount))
    .bind(account.last_four().map(LastFour::as_str))
    .bind(account.bank_name().map(BankName::as_str))
    .bind(account.color().map(HexColor::as_str))
    .bind(account.included_in_budget())
    .bind(account.deleted_at())
    .execute(conn)
    .await?;

    if result.rows_affected() == 0 {
        return Err(TxFailure::Domain(DomainError::Internal {
            message: "PaymentAccount row to update was not found in its family".to_owned(),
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

fn reconstitute_account(row: PaymentAccountRow) -> Result<PaymentAccount, DomainError> {
    let name = AccountName::try_new(row.name)
        .map_err(|err| internal_err("Invalid persisted account name", err))?;
    let kind = AccountKind::try_from(row.kind.as_str())
        .map_err(|err| internal_err("Invalid persisted account kind", err))?;
    let currency = CurrencyCode::try_new(row.currency.trim())
        .map_err(|err| internal_err("Invalid persisted account currency", err))?;
    let opening_balance = SignedMoney::new(row.opening_balance, currency.clone());
    let credit_limit = parse_optional_credit_limit(row.credit_limit, &currency)?;
    let last_four = parse_optional_last_four(row.last_four)?;
    let bank_name = parse_optional_bank_name(row.bank_name)?;
    let color = parse_optional_color(row.color)?;

    Ok(PaymentAccount::reconstitute(PaymentAccountParams {
        id: AccountId::from_uuid_unchecked(row.id),
        family_id: FamilyId::from_uuid_unchecked(row.family_id),
        owner_member_id: MemberId::from_uuid_unchecked(row.owner_member_id),
        name,
        kind,
        currency,
        opening_balance,
        credit_limit,
        last_four,
        bank_name,
        color,
        included_in_budget: row.included_in_budget,
        created_at: row.created_at,
        deleted_at: row.deleted_at,
    }))
}

fn parse_optional_credit_limit(
    raw: Option<Decimal>,
    currency: &CurrencyCode,
) -> Result<Option<PositiveMoney>, DomainError> {
    raw.map(|amount| PositiveMoney::new(amount, currency.clone()))
        .transpose()
        .map_err(|err| internal_err("Invalid persisted credit limit", err))
}

fn parse_optional_last_four(raw: Option<String>) -> Result<Option<LastFour>, DomainError> {
    raw.map(LastFour::try_new)
        .transpose()
        .map_err(|err| internal_err("Invalid persisted last_four", err))
}

fn parse_optional_bank_name(raw: Option<String>) -> Result<Option<BankName>, DomainError> {
    raw.map(BankName::try_new)
        .transpose()
        .map_err(|err| internal_err("Invalid persisted bank_name", err))
}

fn parse_optional_color(raw: Option<String>) -> Result<Option<HexColor>, DomainError> {
    raw.map(HexColor::try_new)
        .transpose()
        .map_err(|err| internal_err("Invalid persisted color", err))
}

fn internal_err(context: &'static str, err: impl std::fmt::Display) -> DomainError {
    DomainError::Internal {
        message: format!("{context}: {err}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_row() -> PaymentAccountRow {
        PaymentAccountRow {
            id: Uuid::new_v4(),
            family_id: Uuid::new_v4(),
            owner_member_id: Uuid::new_v4(),
            name: "Sapphire Preferred".to_owned(),
            kind: "credit_card".to_owned(),
            currency: "USD   ".to_owned(),
            opening_balance: Decimal::new(-45025, 2),
            credit_limit: Some(Decimal::new(1000000, 2)),
            last_four: Some("4242".to_owned()),
            bank_name: Some("Chase".to_owned()),
            color: Some("#1a2b3c".to_owned()),
            included_in_budget: true,
            created_at: Utc::now(),
            deleted_at: None,
        }
    }

    #[test]
    fn reconstitute_account_trims_currency_and_maps_all_fields() {
        let row = valid_row();
        let expected_id = AccountId::from_uuid_unchecked(row.id);
        let account = reconstitute_account(row).expect("valid row should reconstitute");

        assert_eq!(account.id(), expected_id);
        assert_eq!(account.kind(), AccountKind::CreditCard);
        assert_eq!(account.currency().as_str(), "USD");
        assert_eq!(account.opening_balance().amount(), Decimal::new(-45025, 2));
        assert_eq!(
            account.credit_limit().map(PositiveMoney::amount),
            Some(Decimal::new(1000000, 2))
        );
        assert_eq!(account.last_four().map(LastFour::as_str), Some("4242"));
        assert_eq!(account.bank_name().map(BankName::as_str), Some("Chase"));
        assert_eq!(account.color().map(HexColor::as_str), Some("#1A2B3C"));
        assert!(account.included_in_budget());
        assert!(!account.is_deleted());
    }

    #[test]
    fn reconstitute_account_maps_corrupt_persisted_values_to_internal_error() {
        let mut bad_kind = valid_row();
        bad_kind.kind = "crypto".to_owned();
        assert!(matches!(
            reconstitute_account(bad_kind),
            Err(DomainError::Internal { .. })
        ));

        let mut bad_limit = valid_row();
        bad_limit.credit_limit = Some(Decimal::new(-100, 2));
        assert!(matches!(
            reconstitute_account(bad_limit),
            Err(DomainError::Internal { .. })
        ));

        let mut zero_limit = valid_row();
        zero_limit.credit_limit = Some(Decimal::ZERO);
        assert!(matches!(
            reconstitute_account(zero_limit),
            Err(DomainError::Internal { .. })
        ));
    }
}
