//! `Role`, `GuestPermission`, `FamilyMemberCapability`, and `FamilyActor` authorization model.
//!
//! # Conceptual Separation
//! - [`GuestPermission`]: The 10 configurable capability flags an `Owner` may delegate to a
//!   `Role::Guest` at invite or role-change time (persisted as JSONB in `family_members.permissions`).
//! - [`FamilyMemberCapability`]: Flat enum of every atomic authorization right held by a family
//!   member — both the 10 Guest-delegatable rights and role-locked rights (`ViewFamilyWorkspace`,
//!   `ManageFamily`, `ManageAnyAccount`, `ManageLoans`, `ManageRecurring`, `ManageBudget`,
//!   `ManageGoals`, `ContributeToGoal`).
//! - [`FamilyActor`]: Immutable, `Copy` value object representing a verified active member acting
//!   in a Family Workspace, with Invariant 10 enforced once at construction.
//!
//! Composite HTTP route gates (`AnyOf` / `AllOf`) live in `api::auth::RouteAccessPolicy`, not here.
//!
//! # Baseline Capability Matrix (4 Roles × 18 Capabilities)
//!
//! | Capability               | `Owner` | `Member` | `Child` | `Guest` (base) |
//! | :----------------------- | :-----: | :------: | :-----: | :------------: |
//! | `RecordOwnTransactions`  | Allow   | Allow    | Allow   | Guest grant*   |
//! | `ManageOwnAccounts`      | Allow   | Allow    | Allow   | Guest grant*   |
//! | `RecordAnyTransaction`   | Allow   | Allow    | Deny    | Guest grant*   |
//! | `ViewAllTransactions`    | Allow   | Allow    | Deny    | Guest grant*   |
//! | `ViewAllAccounts`        | Allow   | Allow    | Deny    | Guest grant*   |
//! | `ViewLoans`              | Allow   | Allow    | Deny    | Guest grant*   |
//! | `ViewBudget`             | Allow   | Allow    | Deny    | Guest grant*   |
//! | `ViewReports`            | Allow   | Allow    | Deny    | Guest grant*   |
//! | `ViewRecurring`          | Allow   | Allow    | Deny    | Guest grant*   |
//! | `ViewGoals`              | Allow   | Allow    | Allow   | Guest grant*   |
//! | `ViewFamilyWorkspace`    | Allow   | Allow    | Allow   | Allow          |
//! | `ManageFamily`           | Allow   | Deny     | Deny    | Deny           |
//! | `ManageAnyAccount`       | Allow   | Deny     | Deny    | Deny           |
//! | `ManageLoans`            | Allow   | Allow    | Deny    | Deny           |
//! | `ManageRecurring`        | Allow   | Allow    | Deny    | Deny           |
//! | `ManageBudget`           | Allow   | Deny     | Deny    | Deny           |
//! | `ManageGoals`            | Allow   | Allow    | Deny    | Deny           |
//! | `ContributeToGoal`       | Allow   | Allow    | Allow   | Deny           |
//!
//! \* **Guest grant**: granted to `Role::Guest` only when the matching [`GuestPermission`] flag is
//! present in `family_members.permissions`. Predefined roles (`Owner`, `Member`, `Child`) ignore
//! custom flags (Invariant 10).

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::{errors::DomainError, shared_kernel::ids::MemberId};

/// Capability flags an `Owner` may delegate to a [`Role::Guest`] member.
///
/// Stored as JSONB in `family_members.permissions` and `invite_tokens.permissions`.
/// Role-locked capabilities (`ManageFamily`, `ManageAnyAccount`, etc.) are intentionally absent
/// so invalid Guest grants are unrepresentable at the type and wire levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestPermission {
    RecordOwnTransactions,
    RecordAnyTransaction,
    ViewAllTransactions,
    ViewAllAccounts,
    ManageOwnAccounts,
    ViewLoans,
    ViewBudget,
    ViewReports,
    /// Sprint 6 (`FM-35`, `FM-41`).
    ViewRecurring,
    /// Sprint 6 (`FM-38`, `FM-41`).
    ViewGoals,
}

/// Family workspace role assigned to each family member.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Creator/administrator: all 10 ledger/view capabilities plus exclusive `ManageFamily`,
    /// `ManageAnyAccount` and `ManageBudget`.
    Owner,
    /// Adult household member: all 10 ledger/view capabilities, no `ManageFamily`, `ManageAnyAccount`
    /// or `ManageBudget`.
    Member,
    /// Restricted member: own transactions and own accounts, view goals and contribute to them;
    /// blocked from loans, recurring payments, budgets and reports.
    Child,
    /// Guest or extended household participant: workspace read plus Owner-assigned [`GuestPermission`] flags.
    Guest,
}

/// Atomic authorization right held by a family member within a Family Workspace.
///
/// Covers both the 10 Guest-delegatable capabilities (1:1 with [`GuestPermission`]) and
/// role-locked capabilities that can never be delegated to a `Guest`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum FamilyMemberCapability {
    // ── Delegatable to Role::Guest (1:1 with GuestPermission) ─────────────────
    RecordOwnTransactions = 1 << 0,
    RecordAnyTransaction = 1 << 1,
    ViewAllTransactions = 1 << 2,
    ViewAllAccounts = 1 << 3,
    ManageOwnAccounts = 1 << 4,
    ViewLoans = 1 << 5,
    ViewBudget = 1 << 6,
    ViewReports = 1 << 7,

    // ── Role-fixed (never delegatable to Role::Guest) ─────────────────────────
    /// Reading family workspace profile and active member roster (any active member).
    ViewFamilyWorkspace = 1 << 8,
    /// Family membership governance: updating profile, inviting members, changing roles, removing members (`Owner` only).
    ManageFamily = 1 << 9,
    /// Registering, updating, or soft-deleting any family member's payment account (`Owner` only).
    ManageAnyAccount = 1 << 10,
    /// Creating, updating, or soft-deleting loans and custom loan kinds (`Owner` / `Member`). Recording/reversing payments uses `ViewLoans` plus account recording rights.
    ManageLoans = 1 << 11,

    // ── Sprint 6 (`S6-P0-12`, `FM-35..43`) ─────────────────────────────────────
    /// Delegatable: reading recurring payments and their records.
    ViewRecurring = 1 << 12,
    /// Delegatable: reading savings goals and their contributions.
    ViewGoals = 1 << 13,
    /// Creating, editing, deleting recurring payments and recording / reversing their payments (`Owner` / `Member`).
    ManageRecurring = 1 << 14,
    /// Creating the monthly budget draft, editing its envelopes and approving it (`Owner` only, ADR-0013).
    ManageBudget = 1 << 15,
    /// Creating, editing, deleting savings goals (`Owner` / `Member`).
    ManageGoals = 1 << 16,
    /// Recording and reversing goal contributions (`Owner` / `Member` / `Child`); account rights apply on top.
    ContributeToGoal = 1 << 17,
}

/// Compact `Copy` bitset storing resolved [`FamilyMemberCapability`] flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct CapabilitySet(u32);

/// Verified active family member acting within a Family Workspace.
///
/// Resolves effective [`FamilyMemberCapability`] flags once at construction, enforcing
/// Invariant 10: `guest_permissions` apply strictly when `role == Role::Guest` and are
/// ignored for predefined roles (`Owner`, `Member`, `Child`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FamilyActor {
    member_id: MemberId,
    role: Role,
    capabilities: CapabilitySet,
}

impl GuestPermission {
    /// Returns all 10 Guest-delegatable ledger/view permission flags.
    #[must_use]
    pub const fn all() -> [Self; 10] {
        [
            Self::RecordOwnTransactions,
            Self::RecordAnyTransaction,
            Self::ViewAllTransactions,
            Self::ViewAllAccounts,
            Self::ManageOwnAccounts,
            Self::ViewLoans,
            Self::ViewBudget,
            Self::ViewReports,
            Self::ViewRecurring,
            Self::ViewGoals,
        ]
    }

    /// Maps this delegatable permission flag into its corresponding [`FamilyMemberCapability`].
    #[must_use]
    pub const fn into_capability(self) -> FamilyMemberCapability {
        match self {
            Self::RecordOwnTransactions => FamilyMemberCapability::RecordOwnTransactions,
            Self::RecordAnyTransaction => FamilyMemberCapability::RecordAnyTransaction,
            Self::ViewAllTransactions => FamilyMemberCapability::ViewAllTransactions,
            Self::ViewAllAccounts => FamilyMemberCapability::ViewAllAccounts,
            Self::ManageOwnAccounts => FamilyMemberCapability::ManageOwnAccounts,
            Self::ViewLoans => FamilyMemberCapability::ViewLoans,
            Self::ViewBudget => FamilyMemberCapability::ViewBudget,
            Self::ViewReports => FamilyMemberCapability::ViewReports,
            Self::ViewRecurring => FamilyMemberCapability::ViewRecurring,
            Self::ViewGoals => FamilyMemberCapability::ViewGoals,
        }
    }
}

impl FamilyMemberCapability {
    /// Returns all 18 defined atomic family member capabilities.
    #[must_use]
    pub const fn all() -> [Self; 18] {
        [
            Self::RecordOwnTransactions,
            Self::RecordAnyTransaction,
            Self::ViewAllTransactions,
            Self::ViewAllAccounts,
            Self::ManageOwnAccounts,
            Self::ViewLoans,
            Self::ViewBudget,
            Self::ViewReports,
            Self::ViewFamilyWorkspace,
            Self::ManageFamily,
            Self::ManageAnyAccount,
            Self::ManageLoans,
            Self::ViewRecurring,
            Self::ViewGoals,
            Self::ManageRecurring,
            Self::ManageBudget,
            Self::ManageGoals,
            Self::ContributeToGoal,
        ]
    }
}

impl CapabilitySet {
    const fn from_role(role: Role) -> Self {
        let all = FamilyMemberCapability::all();
        let mut bits = 0u32;
        let mut i = 0;
        while i < all.len() {
            if role_grants_capability(all[i], role) {
                bits |= all[i] as u32;
            }
            i += 1;
        }
        Self(bits)
    }

    fn resolve(role: Role, guest_permissions: &[GuestPermission]) -> Self {
        let mut set = Self::from_role(role);
        if role == Role::Guest {
            for &perm in guest_permissions {
                set.0 |= perm.into_capability() as u32;
            }
        }
        set
    }

    const fn contains(self, cap: FamilyMemberCapability) -> bool {
        (self.0 & (cap as u32)) != 0
    }

    fn contains_any(self, caps: &[FamilyMemberCapability]) -> bool {
        caps.iter().any(|&cap| self.contains(cap))
    }

    fn contains_all(self, caps: &[FamilyMemberCapability]) -> bool {
        caps.iter().all(|&cap| self.contains(cap))
    }
}

impl FamilyActor {
    /// Builds a resolved actor for an active family member, applying `guest_permissions`
    /// only when `role == Role::Guest` (Invariant 10).
    #[must_use]
    pub fn new(member_id: MemberId, role: Role, guest_permissions: &[GuestPermission]) -> Self {
        Self {
            member_id,
            role,
            capabilities: CapabilitySet::resolve(role, guest_permissions),
        }
    }

    #[must_use]
    pub const fn member_id(&self) -> MemberId {
        self.member_id
    }

    #[must_use]
    pub const fn role(&self) -> Role {
        self.role
    }

    /// Returns `true` when this actor is the member identified by `member_id`.
    #[must_use]
    pub const fn is_member(&self, member_id: MemberId) -> bool {
        self.member_id.as_uuid().as_u128() == member_id.as_uuid().as_u128()
    }

    /// Returns `true` if this actor holds `capability`.
    #[must_use]
    pub const fn can(&self, capability: FamilyMemberCapability) -> bool {
        self.capabilities.contains(capability)
    }

    /// Returns `true` if this actor holds at least one capability in `capabilities`.
    #[must_use]
    pub fn can_any(&self, capabilities: &[FamilyMemberCapability]) -> bool {
        self.capabilities.contains_any(capabilities)
    }

    /// Returns `true` if this actor holds every capability in `capabilities`.
    #[must_use]
    pub fn can_all(&self, capabilities: &[FamilyMemberCapability]) -> bool {
        self.capabilities.contains_all(capabilities)
    }

    /// Asserts that this actor holds `capability`, returning [`DomainError::InsufficientRole`] if not.
    pub fn require(&self, capability: FamilyMemberCapability) -> Result<(), DomainError> {
        if self.can(capability) {
            return Ok(());
        }
        Err(DomainError::InsufficientRole { role: self.role })
    }

    /// Asserts that this actor holds at least one capability in `capabilities`.
    pub fn require_any(&self, capabilities: &[FamilyMemberCapability]) -> Result<(), DomainError> {
        if self.can_any(capabilities) {
            return Ok(());
        }
        Err(DomainError::InsufficientRole { role: self.role })
    }

    /// Asserts that this actor holds every capability in `capabilities`.
    pub fn require_all(&self, capabilities: &[FamilyMemberCapability]) -> Result<(), DomainError> {
        if self.can_all(capabilities) {
            return Ok(());
        }
        Err(DomainError::InsufficientRole { role: self.role })
    }
}

impl Role {
    /// Returns the fixed [`GuestPermission`] set granted to predefined roles (`Owner`, `Member`, `Child`),
    /// or an empty `Vec` for `Role::Guest` (which relies on per-member `guest_permissions`).
    #[must_use]
    pub fn default_permissions(&self) -> Vec<GuestPermission> {
        GuestPermission::all()
            .into_iter()
            .filter(|&perm| role_grants_capability(perm.into_capability(), *self))
            .collect()
    }

    /// Evaluates whether this role and `guest_permissions` grant `perm`.
    ///
    /// For `Owner`, `Member`, and `Child`, `guest_permissions` is ignored and fixed matrix rules
    /// apply. For `Guest`, `guest_permissions` must contain `perm`.
    #[must_use]
    pub fn has_permission(
        &self,
        guest_permissions: &[GuestPermission],
        perm: GuestPermission,
    ) -> bool {
        self.can(guest_permissions, perm.into_capability())
    }

    /// Evaluates whether this role and `guest_permissions` grant `capability`.
    #[must_use]
    pub fn can(
        &self,
        guest_permissions: &[GuestPermission],
        capability: FamilyMemberCapability,
    ) -> bool {
        CapabilitySet::resolve(*self, guest_permissions).contains(capability)
    }

    /// Asserts that this role and `guest_permissions` hold `capability`, returning
    /// [`DomainError::InsufficientRole`] if denied.
    pub fn assert_can(
        &self,
        guest_permissions: &[GuestPermission],
        capability: FamilyMemberCapability,
    ) -> Result<(), DomainError> {
        if self.can(guest_permissions, capability) {
            return Ok(());
        }
        Err(DomainError::InsufficientRole { role: *self })
    }

    /// Returns `true` if this role and `guest_permissions` grant read access to debt/loan features.
    #[must_use]
    pub fn can_access_debt_features(&self, guest_permissions: &[GuestPermission]) -> bool {
        self.can(guest_permissions, FamilyMemberCapability::ViewLoans)
    }

    /// Asserts read access to debt/loan features, checking [`GuestPermission::ViewLoans`] for `Role::Guest`.
    pub fn assert_debt_access(
        &self,
        guest_permissions: &[GuestPermission],
    ) -> Result<(), DomainError> {
        self.assert_can(guest_permissions, FamilyMemberCapability::ViewLoans)
    }

    /// Returns `true` if this role can manage family membership (`Role::Owner` only).
    #[must_use]
    pub fn can_manage_family(&self) -> bool {
        self.can(&[], FamilyMemberCapability::ManageFamily)
    }

    /// Asserts that this role can manage family membership (`Role::Owner` only).
    pub fn assert_family_management(&self) -> Result<(), DomainError> {
        self.assert_can(&[], FamilyMemberCapability::ManageFamily)
    }

    /// Returns `true` if this role can read the family workspace and active member roster.
    #[must_use]
    pub fn can_view_family_workspace(&self) -> bool {
        self.can(&[], FamilyMemberCapability::ViewFamilyWorkspace)
    }

    /// Asserts that this role can read the family workspace and active member roster.
    pub fn assert_view_family_workspace(&self) -> Result<(), DomainError> {
        self.assert_can(&[], FamilyMemberCapability::ViewFamilyWorkspace)
    }

    /// Returns `true` if this role and `guest_permissions` allow viewing family reports.
    #[must_use]
    pub fn can_view_family_reports(&self, guest_permissions: &[GuestPermission]) -> bool {
        self.can(guest_permissions, FamilyMemberCapability::ViewReports)
    }

    /// Returns `true` if this role and `guest_permissions` allow managing own payment accounts.
    #[must_use]
    pub fn can_manage_accounts(&self, guest_permissions: &[GuestPermission]) -> bool {
        self.can(guest_permissions, FamilyMemberCapability::ManageOwnAccounts)
    }
}

impl From<GuestPermission> for FamilyMemberCapability {
    fn from(perm: GuestPermission) -> Self {
        perm.into_capability()
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Role::Owner => write!(f, "owner"),
            Role::Member => write!(f, "member"),
            Role::Child => write!(f, "child"),
            Role::Guest => write!(f, "guest"),
        }
    }
}

impl TryFrom<&str> for Role {
    type Error = DomainError;

    fn try_from(value: &str) -> Result<Self, Self::Error> {
        match value {
            "owner" => Ok(Role::Owner),
            "member" => Ok(Role::Member),
            "child" => Ok(Role::Child),
            "guest" => Ok(Role::Guest),
            _ => Err(DomainError::InvariantViolation {
                message: "Unknown role value".to_string(),
            }),
        }
    }
}

impl TryFrom<String> for Role {
    type Error = DomainError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Role::try_from(value.as_str())
    }
}

/// Central compile-time capability table mapping every `(FamilyMemberCapability, Role)` pair.
///
/// Exhaustive `match` ensures adding a new `FamilyMemberCapability` or `Role` triggers a
/// compiler error until its baseline policy for all four roles is explicitly specified here.
const fn role_grants_capability(capability: FamilyMemberCapability, role: Role) -> bool {
    use FamilyMemberCapability::*;

    //                               Owner  Member Child  Guest (base)
    let (owner, member, child, guest) = match capability {
        RecordOwnTransactions => (true, true, true, false),
        ManageOwnAccounts => (true, true, true, false),
        RecordAnyTransaction => (true, true, false, false),
        ViewAllTransactions => (true, true, false, false),
        ViewAllAccounts => (true, true, false, false),
        ViewLoans => (true, true, false, false),
        ViewBudget => (true, true, false, false),
        ViewReports => (true, true, false, false),
        ViewFamilyWorkspace => (true, true, true, true),
        ManageFamily => (true, false, false, false),
        ManageAnyAccount => (true, false, false, false),
        ManageLoans => (true, true, false, false),
        ViewRecurring => (true, true, false, false),
        ViewGoals => (true, true, true, false),
        ManageRecurring => (true, true, false, false),
        ManageBudget => (true, false, false, false),
        ManageGoals => (true, true, false, false),
        ContributeToGoal => (true, true, true, false),
    };

    match role {
        Role::Owner => owner,
        Role::Member => member,
        Role::Child => child,
        Role::Guest => guest,
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_bits_are_unique_powers_of_two() {
        let mut seen = 0u32;
        for cap in FamilyMemberCapability::all() {
            let bit = cap as u32;
            assert!(bit.is_power_of_two());
            assert_eq!(seen & bit, 0, "duplicate bit for {cap:?}");
            seen |= bit;
        }
    }

    #[test]
    fn child_cannot_access_debt_features() {
        assert!(!Role::Child.can_access_debt_features(&[GuestPermission::ViewLoans]));
        assert!(matches!(
            Role::Child.assert_debt_access(&[GuestPermission::ViewLoans]),
            Err(DomainError::InsufficientRole { role: Role::Child })
        ));
    }

    #[test]
    fn debt_access_enforces_view_loans_for_guest_role() {
        assert!(Role::Owner.can_access_debt_features(&[]));
        assert!(Role::Member.can_access_debt_features(&[]));
        assert!(Role::Guest.can_access_debt_features(&[GuestPermission::ViewLoans]));
        assert!(
            Role::Guest
                .assert_debt_access(&[GuestPermission::ViewLoans])
                .is_ok()
        );

        assert!(!Role::Guest.can_access_debt_features(&[GuestPermission::ViewBudget]));
        assert!(matches!(
            Role::Guest.assert_debt_access(&[]),
            Err(DomainError::InsufficientRole { role: Role::Guest })
        ));
    }

    #[test]
    fn only_owner_manages_family_and_any_account() {
        assert!(Role::Owner.can_manage_family());
        assert!(Role::Owner.assert_family_management().is_ok());
        assert!(Role::Owner.can(&[], FamilyMemberCapability::ManageAnyAccount));

        let all = GuestPermission::all();
        for role in [Role::Member, Role::Child, Role::Guest] {
            assert!(!role.can_manage_family());
            assert!(!role.can(&all, FamilyMemberCapability::ManageFamily));
            assert!(!role.can(&all, FamilyMemberCapability::ManageAnyAccount));
        }
    }

    #[test]
    fn reports_and_accounts_follow_policy_table() {
        assert!(Role::Member.can_view_family_reports(&[]));
        assert!(!Role::Child.can_view_family_reports(&[]));
        assert!(!Role::Guest.can_view_family_reports(&[]));
        assert!(Role::Guest.can_view_family_reports(&[GuestPermission::ViewReports]));

        assert!(Role::Child.can_manage_accounts(&[]));
        assert!(!Role::Guest.can_manage_accounts(&[]));
        assert!(Role::Guest.can_manage_accounts(&[GuestPermission::ManageOwnAccounts]));
    }

    #[test]
    fn family_actor_resolves_capabilities_and_enforces_invariant_10() {
        let member_id = MemberId::new_v4();
        let child = FamilyActor::new(member_id, Role::Child, &GuestPermission::all());
        assert!(child.is_member(member_id));
        assert!(child.can(FamilyMemberCapability::RecordOwnTransactions));
        assert!(child.can(FamilyMemberCapability::ManageOwnAccounts));
        assert!(child.can(FamilyMemberCapability::ViewFamilyWorkspace));
        assert!(!child.can(FamilyMemberCapability::ViewLoans));
        assert!(!child.can(FamilyMemberCapability::ManageAnyAccount));

        let guest = FamilyActor::new(
            member_id,
            Role::Guest,
            &[
                GuestPermission::ViewAllAccounts,
                GuestPermission::ViewBudget,
            ],
        );
        assert!(guest.can(FamilyMemberCapability::ViewFamilyWorkspace));
        assert!(guest.can(FamilyMemberCapability::ViewAllAccounts));
        assert!(guest.can_any(&[
            FamilyMemberCapability::ViewAllAccounts,
            FamilyMemberCapability::ManageOwnAccounts,
        ]));
        assert!(guest.can_all(&[
            FamilyMemberCapability::ViewAllAccounts,
            FamilyMemberCapability::ViewBudget,
        ]));
        assert!(!guest.can(FamilyMemberCapability::ManageOwnAccounts));
        assert!(matches!(
            guest.require(FamilyMemberCapability::ManageFamily),
            Err(DomainError::InsufficientRole { role: Role::Guest })
        ));
    }

    #[test]
    fn default_permissions_match_role_contract() {
        assert_eq!(Role::Owner.default_permissions().len(), 10);
        assert_eq!(Role::Member.default_permissions().len(), 10);
        assert_eq!(
            Role::Child.default_permissions(),
            vec![
                GuestPermission::RecordOwnTransactions,
                GuestPermission::ManageOwnAccounts,
                GuestPermission::ViewGoals,
            ]
        );
        assert!(Role::Guest.default_permissions().is_empty());
    }

    #[test]
    fn has_permission_enforces_role_and_custom_flags() {
        assert!(Role::Owner.has_permission(&[], GuestPermission::ViewLoans));
        assert!(Role::Member.has_permission(&[], GuestPermission::ViewReports));
        assert!(Role::Child.has_permission(&[], GuestPermission::RecordOwnTransactions));
        assert!(
            !Role::Child.has_permission(&[GuestPermission::ViewLoans], GuestPermission::ViewLoans)
        );

        let custom = [
            GuestPermission::ViewBudget,
            GuestPermission::ViewAllTransactions,
        ];
        assert!(Role::Guest.has_permission(&custom, GuestPermission::ViewBudget));
        assert!(!Role::Guest.has_permission(&custom, GuestPermission::ViewLoans));
    }

    #[test]
    fn guest_permission_serializes_snake_case() {
        let json = serde_json::to_string(&GuestPermission::RecordOwnTransactions).unwrap();
        assert_eq!(json, "\"record_own_transactions\"");
    }

    #[test]
    fn manage_loans_is_owner_and_member_only_and_implies_view_loans() {
        let member_id = MemberId::new_v4();
        for role in [Role::Owner, Role::Member] {
            let actor = FamilyActor::new(member_id, role, &[]);
            assert!(actor.can(FamilyMemberCapability::ManageLoans));
            assert!(actor.can(FamilyMemberCapability::ViewLoans));
            assert!(actor.require(FamilyMemberCapability::ManageLoans).is_ok());
        }

        let child = FamilyActor::new(member_id, Role::Child, &GuestPermission::all());
        assert!(!child.can(FamilyMemberCapability::ManageLoans));
        assert!(!child.can(FamilyMemberCapability::ViewLoans));
        assert!(matches!(
            child.require(FamilyMemberCapability::ManageLoans),
            Err(DomainError::InsufficientRole { role: Role::Child })
        ));

        let guest = FamilyActor::new(member_id, Role::Guest, &GuestPermission::all());
        assert!(guest.can(FamilyMemberCapability::ViewLoans));
        assert!(!guest.can(FamilyMemberCapability::ManageLoans));
        assert!(matches!(
            guest.require(FamilyMemberCapability::ManageLoans),
            Err(DomainError::InsufficientRole { role: Role::Guest })
        ));
    }

    #[test]
    fn round_trip_from_str() {
        assert_eq!(Role::try_from("owner").unwrap(), Role::Owner);
        assert_eq!(Role::try_from("member").unwrap(), Role::Member);
        assert_eq!(Role::try_from("child").unwrap(), Role::Child);
        assert_eq!(Role::try_from("guest").unwrap(), Role::Guest);
    }

    #[test]
    fn unknown_role_errors() {
        assert!(Role::try_from("admin").is_err());
        assert!(Role::try_from("other").is_err());
    }

    #[test]
    fn display_is_lowercase() {
        assert_eq!(Role::Owner.to_string(), "owner");
        assert_eq!(Role::Child.to_string(), "child");
    }
}
