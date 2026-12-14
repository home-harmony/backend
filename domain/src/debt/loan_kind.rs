//! `LoanKind` entity — manages global read-only system loan kinds and
//! family-defined custom loan kinds (`ADR-0007`).
//!
//! # Invariants enforced:
//! - System loan kinds (`is_system == true`, `family_id == None`) cannot be renamed or soft-deleted.
//! - Creating, renaming, or soft-deleting custom loan kinds requires `FamilyMemberCapability::ManageLoans`.
//! - Soft-deleted custom loan kinds reject subsequent renames, repeated deletes, and new loan references.
//! - Family-defined kind `code` is server-generated (`custom_<12 hex chars>`).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{errors::DebtError, value_objects::LoanKindName};
use crate::{
    errors::DomainError,
    events::DomainEvent,
    shared_kernel::{
        authz::{FamilyActor, FamilyMemberCapability},
        ids::{FamilyId, LoanKindId},
    },
};

/// Parameters for reconstituting a persisted [`LoanKind`] entity.
#[derive(Debug, Clone)]
pub struct LoanKindParams {
    pub id: LoanKindId,
    pub family_id: Option<FamilyId>,
    pub code: String,
    pub name: LoanKindName,
    pub is_system: bool,
    pub sort_order: i16,
    pub deleted_at: Option<DateTime<Utc>>,
}

/// System or family-defined loan classification (`debt_loan_kinds`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoanKind {
    /// UUID v4 primary key (deterministic RFC 9562 v4 for seeded system kinds).
    id: LoanKindId,
    family_id: Option<FamilyId>,
    code: String,
    name: LoanKindName,
    is_system: bool,
    sort_order: i16,
    /// Soft-delete timestamp. `None` means the loan kind is active.
    deleted_at: Option<DateTime<Utc>>,
}

impl LoanKind {
    /// Reconstitutes a [`LoanKind`] from persisted storage.
    #[must_use]
    pub fn reconstitute(params: LoanKindParams) -> Self {
        Self {
            id: params.id,
            family_id: params.family_id,
            code: params.code,
            name: params.name,
            is_system: params.is_system,
            sort_order: params.sort_order,
            deleted_at: params.deleted_at,
        }
    }

    /// Creates a new family-scoped custom loan kind and emits
    /// [`DebtEvent::LoanKindCreated`](super::DebtEvent::LoanKindCreated).
    pub fn create_custom(
        family_id: FamilyId,
        actor: FamilyActor,
        name: LoanKindName,
    ) -> Result<(Self, Vec<DomainEvent>), DomainError> {
        Self::create_custom_at(family_id, actor, name, Utc::now())
    }

    /// Creates a new family-scoped custom loan kind at an explicit timestamp `now`.
    pub fn create_custom_at(
        family_id: FamilyId,
        actor: FamilyActor,
        name: LoanKindName,
        now: DateTime<Utc>,
    ) -> Result<(Self, Vec<DomainEvent>), DomainError> {
        actor.require(FamilyMemberCapability::ManageLoans)?;
        let id = LoanKindId::new_v4();
        let code = generate_custom_code();
        let kind = Self {
            id,
            family_id: Some(family_id),
            code: code.clone(),
            name: name.clone(),
            is_system: false,
            sort_order: 0,
            deleted_at: None,
        };
        let event = DomainEvent::Debt(super::DebtEvent::LoanKindCreated {
            family_id,
            loan_kind_id: id,
            code,
            name,
            occurred_at: now,
        });
        Ok((kind, vec![event]))
    }

    /// Renames this custom loan kind using `Utc::now()` as clock reference.
    pub fn rename(
        &mut self,
        actor: FamilyActor,
        new_name: LoanKindName,
    ) -> Result<Vec<DomainEvent>, DomainError> {
        self.rename_at(actor, new_name, Utc::now())
    }

    /// Renames this active custom loan kind at an explicit timestamp `_now` (emits zero events).
    pub fn rename_at(
        &mut self,
        actor: FamilyActor,
        new_name: LoanKindName,
        _now: DateTime<Utc>,
    ) -> Result<Vec<DomainEvent>, DomainError> {
        actor.require(FamilyMemberCapability::ManageLoans)?;
        self.ensure_custom()?;
        self.ensure_active()?;
        self.name = new_name;
        Ok(Vec::new())
    }

    /// Soft-deletes this custom loan kind using `Utc::now()` as deletion timestamp.
    pub fn soft_delete(&mut self, actor: FamilyActor) -> Result<Vec<DomainEvent>, DomainError> {
        self.soft_delete_at(actor, Utc::now())
    }

    /// Soft-deletes this active custom loan kind at an explicit timestamp `now` (emits zero events).
    pub fn soft_delete_at(
        &mut self,
        actor: FamilyActor,
        now: DateTime<Utc>,
    ) -> Result<Vec<DomainEvent>, DomainError> {
        actor.require(FamilyMemberCapability::ManageLoans)?;
        self.ensure_custom()?;
        self.ensure_active()?;
        self.deleted_at = Some(now);
        Ok(Vec::new())
    }

    /// Ensures this loan kind has not been soft-deleted before linking a loan to it.
    pub fn ensure_active(&self) -> Result<(), DomainError> {
        if self.is_deleted() {
            return Err(DomainError::Debt(DebtError::LoanKindDeleted {
                loan_kind_id: self.id,
            }));
        }
        Ok(())
    }

    #[must_use]
    pub const fn id(&self) -> LoanKindId {
        self.id
    }

    #[must_use]
    pub const fn family_id(&self) -> Option<FamilyId> {
        self.family_id
    }

    #[must_use]
    pub fn code(&self) -> &str {
        &self.code
    }

    #[must_use]
    pub const fn name(&self) -> &LoanKindName {
        &self.name
    }

    #[must_use]
    pub const fn is_system(&self) -> bool {
        self.is_system
    }

    #[must_use]
    pub const fn sort_order(&self) -> i16 {
        self.sort_order
    }

    #[must_use]
    pub const fn deleted_at(&self) -> Option<DateTime<Utc>> {
        self.deleted_at
    }

    #[must_use]
    pub const fn is_deleted(&self) -> bool {
        self.deleted_at.is_some()
    }

    fn ensure_custom(&self) -> Result<(), DomainError> {
        if self.is_system {
            return Err(DomainError::Debt(DebtError::CannotModifySystemLoanKind {
                loan_kind_id: self.id,
            }));
        }
        Ok(())
    }
}

fn generate_custom_code() -> String {
    let b = *Uuid::new_v4().as_bytes();
    format!(
        "custom_{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5]
    )
}

// ─── Tests ────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod tests {
    use chrono::Duration;

    use super::*;
    use crate::shared_kernel::{
        authz::{GuestPermission, Role},
        ids::MemberId,
    };

    fn actor(role: Role, perms: &[GuestPermission]) -> FamilyActor {
        FamilyActor::new(MemberId::new_v4(), role, perms)
    }

    fn t0() -> DateTime<Utc> {
        DateTime::UNIX_EPOCH + Duration::days(20_000)
    }

    fn system_kind() -> LoanKind {
        LoanKind::reconstitute(LoanKindParams {
            id: LoanKindId::new_v4(),
            family_id: None,
            code: "mortgage".to_owned(),
            name: LoanKindName::try_new("Mortgage").unwrap(),
            is_system: true,
            sort_order: 1,
            deleted_at: None,
        })
    }

    #[test]
    fn custom_loan_kind_creation_generates_code_and_emits_event() {
        let family_id = FamilyId::new_v4();
        let name = LoanKindName::try_new("Credit Prima Casa").unwrap();
        let (kind, events) =
            LoanKind::create_custom_at(family_id, actor(Role::Member, &[]), name.clone(), t0())
                .unwrap();

        assert_eq!(kind.family_id(), Some(family_id));
        assert!(!kind.is_system());
        assert!(!kind.is_deleted());
        assert_eq!(kind.name(), &name);
        assert!(kind.code().starts_with("custom_"));
        assert_eq!(kind.code().len(), 19);
        assert!(
            kind.code()[7..]
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        );
        assert!(matches!(
            events.as_slice(),
            [DomainEvent::Debt(crate::debt::DebtEvent::LoanKindCreated { family_id: f, loan_kind_id, code, name: n, occurred_at })]
                if *f == family_id && *loan_kind_id == kind.id() && code == kind.code() && n == &name && *occurred_at == t0()
        ));
    }

    #[test]
    fn custom_loan_kind_creation_enforces_manage_loans_rbac() {
        let family_id = FamilyId::new_v4();
        let name = LoanKindName::try_new("Auto Lease").unwrap();
        for (role, perms) in [
            (Role::Child, &[] as &[GuestPermission]),
            (Role::Guest, &[GuestPermission::ViewLoans]),
        ] {
            assert_eq!(
                LoanKind::create_custom_at(family_id, actor(role, perms), name.clone(), t0()),
                Err(DomainError::InsufficientRole { role })
            );
        }
    }

    #[test]
    fn system_loan_kind_rejects_rename_and_soft_delete() {
        let mut kind = system_kind();
        let new_name = LoanKindName::try_new("Renamed").unwrap();
        let owner = actor(Role::Owner, &[]);

        assert_eq!(
            kind.rename_at(owner, new_name, t0()),
            Err(DomainError::Debt(DebtError::CannotModifySystemLoanKind {
                loan_kind_id: kind.id(),
            }))
        );
        assert_eq!(
            kind.soft_delete_at(owner, t0()),
            Err(DomainError::Debt(DebtError::CannotModifySystemLoanKind {
                loan_kind_id: kind.id(),
            }))
        );
        assert_eq!(kind.name().as_str(), "Mortgage");
        assert!(!kind.is_deleted());
    }

    #[test]
    fn custom_loan_kind_rename_and_soft_delete_enforce_active_invariant() {
        let family_id = FamilyId::new_v4();
        let owner = actor(Role::Owner, &[]);
        let (mut kind, _) = LoanKind::create_custom_at(
            family_id,
            owner,
            LoanKindName::try_new("Prima Casa").unwrap(),
            t0(),
        )
        .unwrap();

        let renamed = LoanKindName::try_new("Housing Credit").unwrap();
        let events = kind
            .rename_at(owner, renamed.clone(), t0() + Duration::seconds(5))
            .unwrap();
        assert!(events.is_empty());
        assert_eq!(kind.name(), &renamed);

        let t_del = t0() + Duration::seconds(10);
        assert!(kind.soft_delete_at(owner, t_del).unwrap().is_empty());
        assert_eq!(kind.deleted_at(), Some(t_del));
        assert!(matches!(
            kind.ensure_active(),
            Err(DomainError::Debt(DebtError::LoanKindDeleted { .. }))
        ));
        assert!(matches!(
            kind.rename_at(owner, LoanKindName::try_new("Again").unwrap(), t_del),
            Err(DomainError::Debt(DebtError::LoanKindDeleted { .. }))
        ));
        assert!(matches!(
            kind.soft_delete_at(owner, t_del),
            Err(DomainError::Debt(DebtError::LoanKindDeleted { .. }))
        ));
    }

    #[test]
    fn rename_and_soft_delete_enforce_manage_loans_before_system_kind_check() {
        let mut kind = system_kind();
        let new_name = LoanKindName::try_new("Renamed").unwrap();
        for (role, perms) in [
            (Role::Child, &[] as &[GuestPermission]),
            (Role::Guest, &[GuestPermission::ViewLoans]),
        ] {
            let unauthorized = actor(role, perms);
            assert_eq!(
                kind.rename_at(unauthorized, new_name.clone(), t0()),
                Err(DomainError::InsufficientRole { role })
            );
            assert_eq!(
                kind.soft_delete_at(unauthorized, t0()),
                Err(DomainError::InsufficientRole { role })
            );
        }
    }
}
