//! `Category` aggregate root — manages read-only global system categories and
//! family-scoped custom ledger categories.
//!
//! # Invariants enforced:
//! - Global system categories (`family_id == None`) cannot be updated or soft-deleted by any role (`LD-01`).
//! - Creating, updating, or soft-deleting custom categories requires `Permission::RecordAnyTransaction` (`LD-02`).
//! - Soft-deleted custom categories (`deleted_at.is_some()`) cannot be updated or deleted again.
//! - `kind` and `family_id` are immutable after creation; mutations emit zero domain events.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::value_objects::{CategoryIcon, CategoryKind, CategoryName};
use crate::{
    errors::DomainError,
    events::DomainEvent,
    shared_kernel::{
        authz::{DomainAction, Permission, Role},
        hex_color::HexColor,
        ids::{CategoryId, FamilyId},
    },
};

/// Parameters for creating a new family-scoped custom [`Category`].
#[derive(Debug, Clone)]
pub struct CreateCategoryParams {
    pub family_id: FamilyId,
    pub caller_role: Role,
    pub caller_permissions: Vec<Permission>,
    pub name: CategoryName,
    pub kind: CategoryKind,
    pub icon: Option<CategoryIcon>,
    pub color: Option<HexColor>,
}

/// Parameters for updating mutable display fields on an active custom [`Category`].
#[derive(Debug, Clone)]
pub struct UpdateCategoryParams {
    pub caller_role: Role,
    pub caller_permissions: Vec<Permission>,
    pub name: CategoryName,
    pub icon: Option<CategoryIcon>,
    pub color: Option<HexColor>,
}

/// Parameters for reconstituting a persisted [`Category`] aggregate.
#[derive(Debug, Clone)]
pub struct CategoryParams {
    pub id: CategoryId,
    pub family_id: Option<FamilyId>,
    pub name: CategoryName,
    pub kind: CategoryKind,
    pub icon: Option<CategoryIcon>,
    pub color: Option<HexColor>,
    pub deleted_at: Option<DateTime<Utc>>,
}

/// The `Category` aggregate root.
///
/// When `family_id` is `None`, the category is a read-only global system category
/// seeded across all families. When `family_id` is `Some(id)`, it belongs strictly
/// to that family workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Category {
    /// UUID v4 — random PK, avoids write hotspots on Aurora DSQL.
    id: CategoryId,
    family_id: Option<FamilyId>,
    name: CategoryName,
    kind: CategoryKind,
    icon: Option<CategoryIcon>,
    color: Option<HexColor>,
    /// Soft-delete timestamp. `None` means the category is active.
    deleted_at: Option<DateTime<Utc>>,
}

impl Category {
    /// Reconstitutes a `Category` aggregate from persisted state.
    #[must_use]
    pub fn reconstitute(params: CategoryParams) -> Self {
        Self {
            id: params.id,
            family_id: params.family_id,
            name: params.name,
            kind: params.kind,
            icon: params.icon,
            color: params.color,
            deleted_at: params.deleted_at,
        }
    }

    /// Creates a new family-scoped custom category (`family_id = Some(...)`).
    pub fn create_custom(params: CreateCategoryParams) -> Result<Self, DomainError> {
        authorize_category_mutation(params.caller_role, &params.caller_permissions)?;
        Ok(Self {
            id: CategoryId::new_v4(),
            family_id: Some(params.family_id),
            name: params.name,
            kind: params.kind,
            icon: params.icon,
            color: params.color,
            deleted_at: None,
        })
    }

    /// Updates mutable metadata (`name`, `icon`, `color`) on an active custom category.
    pub fn update(
        &mut self,
        params: UpdateCategoryParams,
    ) -> Result<Vec<DomainEvent>, DomainError> {
        self.ensure_custom()?;
        authorize_category_mutation(params.caller_role, &params.caller_permissions)?;
        self.ensure_active()?;

        self.name = params.name;
        self.icon = params.icon;
        self.color = params.color;
        Ok(Vec::new())
    }

    /// Soft-deletes this custom category using `Utc::now()` as its deletion timestamp.
    pub fn soft_delete(
        &mut self,
        caller_role: Role,
        caller_permissions: &[Permission],
    ) -> Result<Vec<DomainEvent>, DomainError> {
        self.soft_delete_at(caller_role, caller_permissions, Utc::now())
    }

    /// Soft-deletes this custom category at an explicit timestamp `now`.
    pub fn soft_delete_at(
        &mut self,
        caller_role: Role,
        caller_permissions: &[Permission],
        now: DateTime<Utc>,
    ) -> Result<Vec<DomainEvent>, DomainError> {
        self.ensure_custom()?;
        authorize_category_mutation(caller_role, caller_permissions)?;
        self.ensure_active()?;

        self.deleted_at = Some(now);
        Ok(Vec::new())
    }

    #[must_use]
    pub fn id(&self) -> CategoryId {
        self.id
    }

    #[must_use]
    pub fn family_id(&self) -> Option<FamilyId> {
        self.family_id
    }

    #[must_use]
    pub fn is_system(&self) -> bool {
        self.family_id.is_none()
    }

    #[must_use]
    pub fn name(&self) -> &CategoryName {
        &self.name
    }

    #[must_use]
    pub fn kind(&self) -> CategoryKind {
        self.kind
    }

    #[must_use]
    pub fn icon(&self) -> Option<&CategoryIcon> {
        self.icon.as_ref()
    }

    #[must_use]
    pub fn color(&self) -> Option<&HexColor> {
        self.color.as_ref()
    }

    #[must_use]
    pub fn deleted_at(&self) -> Option<DateTime<Utc>> {
        self.deleted_at
    }

    #[must_use]
    pub fn is_deleted(&self) -> bool {
        self.deleted_at.is_some()
    }

    fn ensure_custom(&self) -> Result<(), DomainError> {
        if self.is_system() {
            return Err(DomainError::CannotModifySystemCategory {
                category_id: self.id,
            });
        }
        Ok(())
    }

    fn ensure_active(&self) -> Result<(), DomainError> {
        if self.is_deleted() {
            return Err(DomainError::CategoryDeleted {
                category_id: self.id,
            });
        }
        Ok(())
    }
}

fn authorize_category_mutation(
    caller_role: Role,
    caller_permissions: &[Permission],
) -> Result<(), DomainError> {
    caller_role.assert_can_perform(
        caller_permissions,
        DomainAction::Permission(Permission::RecordAnyTransaction),
    )
}
