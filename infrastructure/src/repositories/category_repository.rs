//! Aurora DSQL persistence adapter for [`CategoryRepository`].

use aurora_dsql_sqlx_connector::{OCCRetryConfig, retry_on_occ};
use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool, Postgres, Transaction};
use uuid::Uuid;

use domain::{
    errors::DomainError,
    events::DomainEvent,
    ledger::{
        Category, CategoryIcon, CategoryKind, CategoryName, CategoryParams, CategoryRepository,
        LedgerError,
    },
    shared_kernel::{CategoryId, FamilyId, HexColor, Updated},
};

const LIST_BY_KIND_ALL_SQL: &str = "\
    SELECT id, family_id, name, kind, icon, color, deleted_at \
    FROM ledger_categories \
    WHERE (family_id = $1 OR family_id IS NULL) AND kind = $2 \
    ORDER BY (family_id IS NULL) DESC, name ASC, id ASC";

const LIST_BY_KIND_ACTIVE_SQL: &str = "\
    SELECT id, family_id, name, kind, icon, color, deleted_at \
    FROM ledger_categories \
    WHERE (family_id = $1 OR family_id IS NULL) AND kind = $2 AND deleted_at IS NULL \
    ORDER BY (family_id IS NULL) DESC, name ASC, id ASC";

const LIST_ALL_SQL: &str = "\
    SELECT id, family_id, name, kind, icon, color, deleted_at \
    FROM ledger_categories \
    WHERE (family_id = $1 OR family_id IS NULL) \
    ORDER BY (family_id IS NULL) DESC, name ASC, id ASC";

const LIST_ACTIVE_SQL: &str = "\
    SELECT id, family_id, name, kind, icon, color, deleted_at \
    FROM ledger_categories \
    WHERE (family_id = $1 OR family_id IS NULL) AND deleted_at IS NULL \
    ORDER BY (family_id IS NULL) DESC, name ASC, id ASC";

/// Aurora DSQL implementation of [`CategoryRepository`].
#[derive(Debug, Clone)]
pub struct DsqlCategoryRepository {
    pool: PgPool,
    occ_config: OCCRetryConfig,
}

#[derive(sqlx::FromRow)]
pub(super) struct CategoryRow {
    pub(super) id: Uuid,
    pub(super) family_id: Option<Uuid>,
    pub(super) name: String,
    pub(super) kind: String,
    pub(super) icon: Option<String>,
    pub(super) color: Option<String>,
    pub(super) deleted_at: Option<DateTime<Utc>>,
}

enum TxFailure {
    Db(sqlx::Error),
    Domain(DomainError),
}

impl DsqlCategoryRepository {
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

impl CategoryRepository for DsqlCategoryRepository {
    async fn find_visible_by_id(
        &self,
        family_id: FamilyId,
        category_id: CategoryId,
    ) -> Result<Option<Category>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only category lookup tx", err))?;

        let row = sqlx::query_as::<_, CategoryRow>(
            "SELECT id, family_id, name, kind, icon, color, deleted_at \
             FROM ledger_categories \
             WHERE id = $1 AND (family_id = $2 OR family_id IS NULL)",
        )
        .bind(category_id.into_inner())
        .bind(family_id.into_inner())
        .fetch_optional(&mut *tx)
        .await
        .map_err(|err| internal_err("Failed to query ledger_categories row", err))?;

        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit read-only category lookup tx", err))?;

        row.map(reconstitute_category).transpose()
    }

    async fn list_for_family(
        &self,
        family_id: FamilyId,
        kind: Option<CategoryKind>,
        include_deleted: bool,
    ) -> Result<Vec<Category>, DomainError> {
        let mut tx = self
            .pool
            .begin_with("BEGIN READ ONLY")
            .await
            .map_err(|err| internal_err("Failed to begin read-only categories list tx", err))?;

        let rows = fetch_family_category_rows(&mut tx, family_id, kind, include_deleted)
            .await
            .map_err(|err| internal_err("Failed to list ledger_categories rows", err))?;

        tx.commit()
            .await
            .map_err(|err| internal_err("Failed to commit read-only categories list tx", err))?;

        rows.into_iter().map(reconstitute_category).collect()
    }

    async fn insert_new(&self, category: &Category) -> Result<(), DomainError> {
        if category.is_system() {
            return Err(DomainError::Ledger(
                LedgerError::CannotModifySystemCategory {
                    category_id: category.id(),
                },
            ));
        }

        retry_on_occ(&self.occ_config, || attempt_insert(&self.pool, category))
            .await
            .map_err(|err| internal_err("Failed to insert Category aggregate", err))?
    }

    async fn update<T, F>(
        &self,
        family_id: FamilyId,
        category_id: CategoryId,
        op: F,
    ) -> Result<Updated<T>, DomainError>
    where
        T: Send,
        F: Fn(&mut Category) -> Result<(T, Vec<DomainEvent>), DomainError> + Send + Sync,
    {
        retry_on_occ(&self.occ_config, || {
            attempt_update(&self.pool, family_id, category_id, &op)
        })
        .await
        .map_err(|err| internal_err("Failed to update Category aggregate", err))?
    }
}

pub(super) fn reconstitute_category(row: CategoryRow) -> Result<Category, DomainError> {
    let name = CategoryName::try_new(row.name)
        .map_err(|err| internal_err("Invalid persisted category name", err))?;
    let kind = CategoryKind::try_from(row.kind.as_str())
        .map_err(|err| internal_err("Invalid persisted category kind", err))?;
    let icon = parse_optional_icon(row.icon)?;
    let color = parse_optional_color(row.color)?;

    Ok(Category::reconstitute(CategoryParams {
        id: CategoryId::from_uuid_unchecked(row.id),
        family_id: row.family_id.map(FamilyId::from_uuid_unchecked),
        name,
        kind,
        icon,
        color,
        deleted_at: row.deleted_at,
    }))
}

async fn fetch_family_category_rows(
    conn: &mut PgConnection,
    family_id: FamilyId,
    kind: Option<CategoryKind>,
    include_deleted: bool,
) -> Result<Vec<CategoryRow>, sqlx::Error> {
    if let Some(kind) = kind {
        let sql = if include_deleted {
            LIST_BY_KIND_ALL_SQL
        } else {
            LIST_BY_KIND_ACTIVE_SQL
        };
        return sqlx::query_as::<_, CategoryRow>(sql)
            .bind(family_id.into_inner())
            .bind(kind.as_str())
            .fetch_all(conn)
            .await;
    }

    let sql = if include_deleted {
        LIST_ALL_SQL
    } else {
        LIST_ACTIVE_SQL
    };
    sqlx::query_as::<_, CategoryRow>(sql)
        .bind(family_id.into_inner())
        .fetch_all(conn)
        .await
}

async fn attempt_insert(
    pool: &PgPool,
    category: &Category,
) -> Result<Result<(), DomainError>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    let result = insert_category_row(&mut tx, category).await;
    finish_tx(tx, result).await
}

async fn insert_category_row(
    conn: &mut PgConnection,
    category: &Category,
) -> Result<(), TxFailure> {
    let Some(family_id) = category.family_id() else {
        return Err(TxFailure::Domain(DomainError::Ledger(
            LedgerError::CannotModifySystemCategory {
                category_id: category.id(),
            },
        )));
    };

    sqlx::query(
        "INSERT INTO ledger_categories (id, family_id, name, kind, icon, color, deleted_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(category.id().into_inner())
    .bind(family_id.into_inner())
    .bind(category.name().as_str())
    .bind(category.kind().as_str())
    .bind(category.icon().map(CategoryIcon::as_str))
    .bind(category.color().map(HexColor::as_str))
    .bind(category.deleted_at())
    .execute(conn)
    .await?;

    Ok(())
}

async fn attempt_update<T, F>(
    pool: &PgPool,
    family_id: FamilyId,
    category_id: CategoryId,
    op: &F,
) -> Result<Result<Updated<T>, DomainError>, sqlx::Error>
where
    F: Fn(&mut Category) -> Result<(T, Vec<DomainEvent>), DomainError>,
{
    let mut tx = pool.begin().await?;
    let result = run_update(&mut tx, family_id, category_id, op).await;
    finish_tx(tx, result).await
}

async fn run_update<T, F>(
    conn: &mut PgConnection,
    family_id: FamilyId,
    category_id: CategoryId,
    op: &F,
) -> Result<Updated<T>, TxFailure>
where
    F: Fn(&mut Category) -> Result<(T, Vec<DomainEvent>), DomainError>,
{
    let row = fetch_category_row_for_update(conn, family_id, category_id)
        .await?
        .ok_or(DomainError::CategoryNotFound { category_id })?;
    let mut category = reconstitute_category(row)?;
    let (value, events) = op(&mut category)?;
    if category.is_system() {
        return Err(TxFailure::Domain(DomainError::Ledger(
            LedgerError::CannotModifySystemCategory {
                category_id: category.id(),
            },
        )));
    }
    update_category_row(conn, family_id, &category).await?;
    Ok(Updated { value, events })
}

async fn fetch_category_row_for_update(
    conn: &mut PgConnection,
    family_id: FamilyId,
    category_id: CategoryId,
) -> Result<Option<CategoryRow>, sqlx::Error> {
    sqlx::query_as::<_, CategoryRow>(
        "SELECT id, family_id, name, kind, icon, color, deleted_at \
         FROM ledger_categories \
         WHERE id = $1 AND (family_id = $2 OR family_id IS NULL) \
         FOR UPDATE",
    )
    .bind(category_id.into_inner())
    .bind(family_id.into_inner())
    .fetch_optional(conn)
    .await
}

async fn update_category_row(
    conn: &mut PgConnection,
    family_id: FamilyId,
    category: &Category,
) -> Result<(), TxFailure> {
    let result = sqlx::query(
        "UPDATE ledger_categories \
         SET name = $3, icon = $4, color = $5, deleted_at = $6 \
         WHERE id = $1 AND family_id = $2",
    )
    .bind(category.id().into_inner())
    .bind(family_id.into_inner())
    .bind(category.name().as_str())
    .bind(category.icon().map(CategoryIcon::as_str))
    .bind(category.color().map(HexColor::as_str))
    .bind(category.deleted_at())
    .execute(conn)
    .await?;

    if result.rows_affected() == 0 {
        return Err(TxFailure::Domain(DomainError::Internal {
            message: "Category row to update was not found in its family".to_owned(),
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

fn parse_optional_icon(raw: Option<String>) -> Result<Option<CategoryIcon>, DomainError> {
    raw.map(CategoryIcon::try_new)
        .transpose()
        .map_err(|err| internal_err("Invalid persisted category icon", err))
}

fn parse_optional_color(raw: Option<String>) -> Result<Option<HexColor>, DomainError> {
    raw.map(HexColor::try_new)
        .transpose()
        .map_err(|err| internal_err("Invalid persisted category color", err))
}

fn internal_err(context: &'static str, err: impl std::fmt::Display) -> DomainError {
    DomainError::Internal {
        message: format!("{context}: {err}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_custom_row() -> CategoryRow {
        CategoryRow {
            id: Uuid::new_v4(),
            family_id: Some(Uuid::new_v4()),
            name: "Coffee Shops".to_owned(),
            kind: "expense".to_owned(),
            icon: Some("coffee".to_owned()),
            color: Some("#aa5500".to_owned()),
            deleted_at: None,
        }
    }

    #[test]
    fn reconstitute_category_maps_custom_and_system_rows() {
        let custom = reconstitute_category(valid_custom_row()).expect("valid custom row");
        assert!(!custom.is_system());
        assert_eq!(custom.name().as_str(), "Coffee Shops");
        assert_eq!(custom.kind(), CategoryKind::Expense);
        assert_eq!(custom.icon().map(CategoryIcon::as_str), Some("coffee"));
        assert_eq!(custom.color().map(HexColor::as_str), Some("#AA5500"));

        let mut system_row = valid_custom_row();
        system_row.family_id = None;
        system_row.kind = "income".to_owned();
        let system = reconstitute_category(system_row).expect("valid system row");
        assert!(system.is_system());
        assert_eq!(system.kind(), CategoryKind::Income);
    }

    #[test]
    fn reconstitute_category_maps_corrupt_values_to_internal_error() {
        let mut bad_kind = valid_custom_row();
        bad_kind.kind = "unknown".to_owned();
        assert!(matches!(
            reconstitute_category(bad_kind),
            Err(DomainError::Internal { .. })
        ));

        let mut bad_color = valid_custom_row();
        bad_color.color = Some("not-a-hex".to_owned());
        assert!(matches!(
            reconstitute_category(bad_color),
            Err(DomainError::Internal { .. })
        ));
    }
}
