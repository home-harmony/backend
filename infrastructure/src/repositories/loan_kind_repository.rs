//! Aurora DSQL persistence adapter for [`LoanKindRepository`].

use aurora_dsql_sqlx_connector::{OCCRetryConfig, retry_on_occ};
use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

use domain::{
    debt::{DebtError, LoanKind, LoanKindName, LoanKindParams, LoanKindRepository},
    errors::DomainError,
    events::DomainEvent,
    shared_kernel::{FamilyId, LoanKindId, Updated},
};

const LIST_ALL_SQL: &str = "\
    SELECT id, family_id, code, name, is_system, sort_order, deleted_at \
    FROM debt_loan_kinds \
    WHERE (family_id = $1 OR family_id IS NULL) \
    ORDER BY is_system DESC, sort_order ASC, name ASC, id ASC";

const LIST_ACTIVE_SQL: &str = "\
    SELECT id, family_id, code, name, is_system, sort_order, deleted_at \
    FROM debt_loan_kinds \
    WHERE (family_id = $1 OR family_id IS NULL) AND deleted_at IS NULL \
    ORDER BY is_system DESC, sort_order ASC, name ASC, id ASC";

/// Aurora DSQL implementation of [`LoanKindRepository`].
#[derive(Debug, Clone)]
pub struct DsqlLoanKindRepository {
    pool: PgPool,
    occ_config: OCCRetryConfig,
}

#[derive(sqlx::FromRow)]
pub(super) struct LoanKindRow {
    pub(super) id: Uuid,
    pub(super) family_id: Option<Uuid>,
    pub(super) code: String,
    pub(super) name: String,
    pub(super) is_system: bool,
    pub(super) sort_order: i16,
    pub(super) deleted_at: Option<DateTime<Utc>>,
}

enum TxFailure {
    Db(sqlx::Error),
    Domain(DomainError),
}

impl DsqlLoanKindRepository {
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

impl LoanKindRepository for DsqlLoanKindRepository {
    async fn find_visible_by_id(
        &self,
        family_id: FamilyId,
        loan_kind_id: LoanKindId,
    ) -> Result<Option<LoanKind>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only loan kind lookup tx", err))?;

        let row = sqlx::query_as::<_, LoanKindRow>(
            "SELECT id, family_id, code, name, is_system, sort_order, deleted_at \
             FROM debt_loan_kinds \
             WHERE id = $1 AND (family_id = $2 OR family_id IS NULL)",
        )
        .bind(loan_kind_id.into_inner())
        .bind(family_id.into_inner())
        .fetch_optional(&mut *tx)
        .await
        .map_err(|err| internal_err("Failed to query debt_loan_kinds row", err))?;

        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit read-only loan kind lookup tx", err))?;

        row.map(reconstitute_loan_kind).transpose()
    }

    async fn list_for_family(
        &self,
        family_id: FamilyId,
        include_deleted: bool,
    ) -> Result<Vec<LoanKind>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only loan kinds list tx", err))?;

        let sql = if include_deleted {
            LIST_ALL_SQL
        } else {
            LIST_ACTIVE_SQL
        };
        let rows = sqlx::query_as::<_, LoanKindRow>(sql)
            .bind(family_id.into_inner())
            .fetch_all(&mut *tx)
            .await
            .map_err(|err| internal_err("Failed to list debt_loan_kinds rows", err))?;

        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit read-only loan kinds list tx", err))?;

        rows.into_iter().map(reconstitute_loan_kind).collect()
    }

    async fn insert_new(&self, loan_kind: &LoanKind) -> Result<(), DomainError> {
        if loan_kind.is_system() {
            return Err(DomainError::Debt(DebtError::CannotModifySystemLoanKind {
                loan_kind_id: loan_kind.id(),
            }));
        }

        retry_on_occ(&self.occ_config, || attempt_insert(&self.pool, loan_kind))
            .await
            .map_err(|err| internal_err("Failed to insert LoanKind entity", err))?
    }

    async fn update<T, F>(
        &self,
        family_id: FamilyId,
        loan_kind_id: LoanKindId,
        op: F,
    ) -> Result<Updated<T>, DomainError>
    where
        T: Send,
        F: Fn(&mut LoanKind) -> Result<(T, Vec<DomainEvent>), DomainError> + Send + Sync,
    {
        retry_on_occ(&self.occ_config, || {
            attempt_update(&self.pool, family_id, loan_kind_id, &op)
        })
        .await
        .map_err(|err| internal_err("Failed to update LoanKind entity", err))?
    }
}

pub(super) fn reconstitute_loan_kind(row: LoanKindRow) -> Result<LoanKind, DomainError> {
    let id = LoanKindId::try_from_uuid(row.id)
        .map_err(|err| internal_err("Invalid persisted loan kind id", err))?;
    let family_id = row
        .family_id
        .map(FamilyId::try_from_uuid)
        .transpose()
        .map_err(|err| internal_err("Invalid persisted loan kind family_id", err))?;
    if row.is_system != family_id.is_none() {
        return Err(DomainError::Internal {
            message: format!("Inconsistent loan kind system flag on row {id}"),
        });
    }
    let code = row.code.trim().to_owned();
    if code.is_empty() {
        return Err(DomainError::Internal {
            message: format!("Empty loan kind code on row {id}"),
        });
    }
    let name = LoanKindName::try_new(row.name)
        .map_err(|err| internal_err("Invalid persisted loan kind name", err))?;

    Ok(LoanKind::reconstitute(LoanKindParams {
        id,
        family_id,
        code,
        name,
        is_system: row.is_system,
        sort_order: row.sort_order,
        deleted_at: row.deleted_at,
    }))
}

async fn attempt_insert(
    pool: &PgPool,
    loan_kind: &LoanKind,
) -> Result<Result<(), DomainError>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let result = insert_loan_kind_row(&mut tx, loan_kind).await;
    finish_tx(tx, result).await
}

async fn insert_loan_kind_row(
    conn: &mut PgConnection,
    loan_kind: &LoanKind,
) -> Result<(), TxFailure> {
    let Some(family_id) = loan_kind.family_id() else {
        return Err(TxFailure::Domain(DomainError::Debt(
            DebtError::CannotModifySystemLoanKind {
                loan_kind_id: loan_kind.id(),
            },
        )));
    };

    sqlx::query(
        "INSERT INTO debt_loan_kinds (id, family_id, code, name, is_system, sort_order, deleted_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(loan_kind.id().into_inner())
    .bind(family_id.into_inner())
    .bind(loan_kind.code())
    .bind(loan_kind.name().as_str())
    .bind(loan_kind.is_system())
    .bind(loan_kind.sort_order())
    .bind(loan_kind.deleted_at())
    .execute(conn)
    .await?;

    Ok(())
}

async fn attempt_update<T, F>(
    pool: &PgPool,
    family_id: FamilyId,
    loan_kind_id: LoanKindId,
    op: &F,
) -> Result<Result<Updated<T>, DomainError>, sqlx::Error>
where
    F: Fn(&mut LoanKind) -> Result<(T, Vec<DomainEvent>), DomainError>,
{
    let mut tx = pool.begin().await?;
    let result = run_update(&mut tx, family_id, loan_kind_id, op).await;
    finish_tx(tx, result).await
}

async fn run_update<T, F>(
    conn: &mut PgConnection,
    family_id: FamilyId,
    loan_kind_id: LoanKindId,
    op: &F,
) -> Result<Updated<T>, TxFailure>
where
    F: Fn(&mut LoanKind) -> Result<(T, Vec<DomainEvent>), DomainError>,
{
    let row = fetch_loan_kind_row_for_update(conn, family_id, loan_kind_id)
        .await?
        .ok_or(DomainError::Debt(DebtError::LoanKindNotFound {
            loan_kind_id,
        }))?;
    let mut loan_kind = reconstitute_loan_kind(row)?;
    let (value, events) = op(&mut loan_kind)?;
    if loan_kind.is_system() {
        return Err(TxFailure::Domain(DomainError::Debt(
            DebtError::CannotModifySystemLoanKind {
                loan_kind_id: loan_kind.id(),
            },
        )));
    }
    update_loan_kind_row(conn, family_id, &loan_kind).await?;
    Ok(Updated { value, events })
}

async fn fetch_loan_kind_row_for_update(
    conn: &mut PgConnection,
    family_id: FamilyId,
    loan_kind_id: LoanKindId,
) -> Result<Option<LoanKindRow>, sqlx::Error> {
    sqlx::query_as::<_, LoanKindRow>(
        "SELECT id, family_id, code, name, is_system, sort_order, deleted_at \
         FROM debt_loan_kinds \
         WHERE id = $1 AND (family_id = $2 OR family_id IS NULL) \
         FOR UPDATE",
    )
    .bind(loan_kind_id.into_inner())
    .bind(family_id.into_inner())
    .fetch_optional(conn)
    .await
}

async fn update_loan_kind_row(
    conn: &mut PgConnection,
    family_id: FamilyId,
    loan_kind: &LoanKind,
) -> Result<(), TxFailure> {
    let result = sqlx::query(
        "UPDATE debt_loan_kinds \
         SET name = $3, deleted_at = $4 \
         WHERE id = $1 AND family_id = $2",
    )
    .bind(loan_kind.id().into_inner())
    .bind(family_id.into_inner())
    .bind(loan_kind.name().as_str())
    .bind(loan_kind.deleted_at())
    .execute(conn)
    .await?;

    if result.rows_affected() == 0 {
        return Err(TxFailure::Domain(DomainError::Internal {
            message: "LoanKind row to update was not found in its family".to_owned(),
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

    fn valid_custom_row() -> LoanKindRow {
        LoanKindRow {
            id: Uuid::new_v4(),
            family_id: Some(Uuid::new_v4()),
            code: "custom_abcdef012345".to_owned(),
            name: "Credit Prima Casa".to_owned(),
            is_system: false,
            sort_order: 0,
            deleted_at: None,
        }
    }

    #[test]
    fn reconstitute_loan_kind_maps_custom_and_system_rows() {
        let custom = reconstitute_loan_kind(valid_custom_row()).expect("valid custom row");
        assert!(!custom.is_system());
        assert_eq!(custom.code(), "custom_abcdef012345");
        assert_eq!(custom.name().as_str(), "Credit Prima Casa");

        let mut system_row = valid_custom_row();
        system_row.family_id = None;
        system_row.is_system = true;
        system_row.code = "mortgage".to_owned();
        system_row.name = "Mortgage".to_owned();
        system_row.sort_order = 1;
        let system = reconstitute_loan_kind(system_row).expect("valid system row");
        assert!(system.is_system());
        assert_eq!(system.sort_order(), 1);
    }

    #[test]
    fn reconstitute_loan_kind_maps_corrupt_values_to_internal_error() {
        let mut wrong_uuid = valid_custom_row();
        wrong_uuid.id = Uuid::now_v7();
        assert!(matches!(
            reconstitute_loan_kind(wrong_uuid),
            Err(DomainError::Internal { .. })
        ));

        let mut inconsistent_flag = valid_custom_row();
        inconsistent_flag.is_system = true;
        assert!(matches!(
            reconstitute_loan_kind(inconsistent_flag),
            Err(DomainError::Internal { .. })
        ));

        let mut empty_name = valid_custom_row();
        empty_name.name = "   ".to_owned();
        assert!(matches!(
            reconstitute_loan_kind(empty_name),
            Err(DomainError::Internal { .. })
        ));
    }
}
