//! Blind static-table conformance tests for `backend/specs/domain/family-rbac.md` (`FM-01`..`FM-43`).

use chrono::{DateTime, Duration, Utc};

use domain::errors::DomainError;
use domain::events::DomainEvent;
use domain::family::{
    Family, FamilyError, FamilyEvent, FamilyMember, FamilyName, FamilyParams, InviteToken,
    InviteTtl, MemberDisplayName, Relationship,
};
use domain::shared_kernel::{
    CurrencyCode, FamilyActor, FamilyMemberCapability, GuestPermission, InviteTokenId, MemberId,
    Role, UserId,
};

#[derive(Clone, Copy)]
enum RolePolicyAction {
    HasPermission(GuestPermission),
    AllEightPermissions,
    AllEightNoManageFamily,
    AssertDebtAccess,
    AssertFamilyManagement,
}

#[derive(Clone, Copy)]
enum RolePolicyExpected {
    Bool(bool),
    Ok,
    InsufficientRole(Role),
}

struct RolePolicyCase {
    id: &'static str,
    role: Role,
    permissions: &'static [GuestPermission],
    action: RolePolicyAction,
    expected: RolePolicyExpected,
}

#[derive(Clone, Copy)]
enum FamilyGivenState {
    ActiveWithMember(Role),
    SoftDeletedMember,
    SoftDeletedFamily,
    ExpiredInviteAtBoundary,
    ExpiredInviteAfterBoundary,
    UnknownInvite,
    UsedInvite,
    CallerNotInFamily,
    UnknownTargetMember,
    SoftDeletedTargetMember,
    ActiveWithGuestMember,
}

#[derive(Clone, Copy)]
enum FamilyRuleAction {
    AcceptInviteAsExistingActive,
    AcceptInviteReactivate,
    CreateInviteOnDeletedFamily,
    AcceptInviteOnDeletedFamily,
    ChangeRoleOnDeletedFamily,
    RemoveMemberOnDeletedFamily,
    UpdateProfileOnDeletedFamily,
    AcceptExpiredOrMissingOrUsedInvite,
    CreateInviteOwnerRole,
    CreateInviteCustomPerms(Role),
    ChangeRoleToGuestDuplicatePerms,
    ChangeRoleSameRoleSamePerms,
    DemoteSelf,
    RemoveSelf,
    PromoteMemberToOwner,
    CallerCreateInvite,
    CallerChangeRole,
    CallerRemoveMember,
    CallerUpdateProfile,
    ChangeRoleMissingTarget,
    RemoveMemberMissingTarget,
    UpdateProfileAsOwner,
    UpdateProfileAsNonOwner,
}

#[derive(Debug, Clone, Copy)]
enum FamilyRuleExpected {
    MemberAlreadyExistsTokenUnused,
    ReactivatedPreservingMemberId,
    ErrFamilyDeleted,
    ErrTokenExpired,
    ErrInviteTokenNotFound,
    ErrTokenAlreadyUsed,
    DeduplicatedOtherPermissionsEvent,
    NoOpZeroEvents,
    ErrCannotRemoveOwner,
    ErrDuplicateOwner,
    ErrUserNotInFamily,
    ErrMemberNotFound,
    ErrInsufficientRole(Role),
    ErrInvariantViolation,
    ProfileUpdated,
}

struct FamilyRuleCase {
    id: &'static str,
    given: FamilyGivenState,
    permissions: &'static [GuestPermission],
    action: FamilyRuleAction,
    expected: FamilyRuleExpected,
}

struct FamilyFixture {
    family: Family,
    owner_user_id: UserId,
    owner_member_id: MemberId,
    member_user_id: UserId,
    member_id: MemberId,
    invite: Option<InviteToken>,
}

const ALL_EIGHT_PERMS: &[GuestPermission] = &[
    GuestPermission::RecordOwnTransactions,
    GuestPermission::RecordAnyTransaction,
    GuestPermission::ViewAllTransactions,
    GuestPermission::ViewAllAccounts,
    GuestPermission::ManageOwnAccounts,
    GuestPermission::ViewLoans,
    GuestPermission::ViewBudget,
    GuestPermission::ViewReports,
];

const ROLE_POLICY_TABLE: &[RolePolicyCase] = &[
    RolePolicyCase {
        id: "FM-01",
        role: Role::Owner,
        permissions: &[],
        action: RolePolicyAction::AllEightPermissions,
        expected: RolePolicyExpected::Bool(true),
    },
    RolePolicyCase {
        id: "FM-02",
        role: Role::Member,
        permissions: &[],
        action: RolePolicyAction::AllEightNoManageFamily,
        expected: RolePolicyExpected::Bool(true),
    },
    RolePolicyCase {
        id: "FM-03",
        role: Role::Child,
        permissions: &[GuestPermission::ViewLoans],
        action: RolePolicyAction::HasPermission(GuestPermission::ViewLoans),
        expected: RolePolicyExpected::Bool(false),
    },
    RolePolicyCase {
        id: "FM-04",
        role: Role::Child,
        permissions: &[],
        action: RolePolicyAction::HasPermission(GuestPermission::RecordOwnTransactions),
        expected: RolePolicyExpected::Bool(true),
    },
    RolePolicyCase {
        id: "FM-05",
        role: Role::Guest,
        permissions: &[GuestPermission::ViewLoans],
        action: RolePolicyAction::HasPermission(GuestPermission::ViewLoans),
        expected: RolePolicyExpected::Bool(true),
    },
    RolePolicyCase {
        id: "FM-06",
        role: Role::Child,
        permissions: &[GuestPermission::ViewLoans],
        action: RolePolicyAction::AssertDebtAccess,
        expected: RolePolicyExpected::InsufficientRole(Role::Child),
    },
    RolePolicyCase {
        id: "FM-07",
        role: Role::Guest,
        permissions: &[GuestPermission::ViewLoans],
        action: RolePolicyAction::AssertDebtAccess,
        expected: RolePolicyExpected::Ok,
    },
    RolePolicyCase {
        id: "FM-08",
        role: Role::Owner,
        permissions: &[],
        action: RolePolicyAction::AssertFamilyManagement,
        expected: RolePolicyExpected::Ok,
    },
    RolePolicyCase {
        id: "FM-09",
        role: Role::Guest,
        permissions: &[],
        action: RolePolicyAction::AssertDebtAccess,
        expected: RolePolicyExpected::InsufficientRole(Role::Guest),
    },
    RolePolicyCase {
        id: "FM-10",
        role: Role::Guest,
        permissions: &[GuestPermission::ViewLoans],
        action: RolePolicyAction::HasPermission(GuestPermission::ViewBudget),
        expected: RolePolicyExpected::Bool(false),
    },
    RolePolicyCase {
        id: "FM-11",
        role: Role::Owner,
        permissions: &[],
        action: RolePolicyAction::AssertDebtAccess,
        expected: RolePolicyExpected::Ok,
    },
    RolePolicyCase {
        id: "FM-12",
        role: Role::Member,
        permissions: &[],
        action: RolePolicyAction::AssertDebtAccess,
        expected: RolePolicyExpected::Ok,
    },
    RolePolicyCase {
        id: "FM-13",
        role: Role::Member,
        permissions: ALL_EIGHT_PERMS,
        action: RolePolicyAction::AssertFamilyManagement,
        expected: RolePolicyExpected::InsufficientRole(Role::Member),
    },
    RolePolicyCase {
        id: "FM-13",
        role: Role::Child,
        permissions: ALL_EIGHT_PERMS,
        action: RolePolicyAction::AssertFamilyManagement,
        expected: RolePolicyExpected::InsufficientRole(Role::Child),
    },
    RolePolicyCase {
        id: "FM-13",
        role: Role::Guest,
        permissions: ALL_EIGHT_PERMS,
        action: RolePolicyAction::AssertFamilyManagement,
        expected: RolePolicyExpected::InsufficientRole(Role::Guest),
    },
    RolePolicyCase {
        id: "FM-14",
        role: Role::Child,
        permissions: &[],
        action: RolePolicyAction::HasPermission(GuestPermission::ManageOwnAccounts),
        expected: RolePolicyExpected::Bool(true),
    },
];

const FAMILY_RULE_TABLE: &[FamilyRuleCase] = &[
    FamilyRuleCase {
        id: "FM-15",
        given: FamilyGivenState::ActiveWithMember(Role::Member),
        permissions: &[],
        action: FamilyRuleAction::AcceptInviteAsExistingActive,
        expected: FamilyRuleExpected::MemberAlreadyExistsTokenUnused,
    },
    FamilyRuleCase {
        id: "FM-16",
        given: FamilyGivenState::SoftDeletedMember,
        permissions: &[GuestPermission::ViewBudget],
        action: FamilyRuleAction::AcceptInviteReactivate,
        expected: FamilyRuleExpected::ReactivatedPreservingMemberId,
    },
    FamilyRuleCase {
        id: "FM-17",
        given: FamilyGivenState::SoftDeletedFamily,
        permissions: &[],
        action: FamilyRuleAction::CreateInviteOnDeletedFamily,
        expected: FamilyRuleExpected::ErrFamilyDeleted,
    },
    FamilyRuleCase {
        id: "FM-17",
        given: FamilyGivenState::SoftDeletedFamily,
        permissions: &[],
        action: FamilyRuleAction::AcceptInviteOnDeletedFamily,
        expected: FamilyRuleExpected::ErrFamilyDeleted,
    },
    FamilyRuleCase {
        id: "FM-17",
        given: FamilyGivenState::SoftDeletedFamily,
        permissions: &[],
        action: FamilyRuleAction::ChangeRoleOnDeletedFamily,
        expected: FamilyRuleExpected::ErrFamilyDeleted,
    },
    FamilyRuleCase {
        id: "FM-17",
        given: FamilyGivenState::SoftDeletedFamily,
        permissions: &[],
        action: FamilyRuleAction::RemoveMemberOnDeletedFamily,
        expected: FamilyRuleExpected::ErrFamilyDeleted,
    },
    FamilyRuleCase {
        id: "FM-18",
        given: FamilyGivenState::ExpiredInviteAtBoundary,
        permissions: &[],
        action: FamilyRuleAction::AcceptExpiredOrMissingOrUsedInvite,
        expected: FamilyRuleExpected::ErrTokenExpired,
    },
    FamilyRuleCase {
        id: "FM-18",
        given: FamilyGivenState::ExpiredInviteAfterBoundary,
        permissions: &[],
        action: FamilyRuleAction::AcceptExpiredOrMissingOrUsedInvite,
        expected: FamilyRuleExpected::ErrTokenExpired,
    },
    FamilyRuleCase {
        id: "FM-19",
        given: FamilyGivenState::UnknownInvite,
        permissions: &[],
        action: FamilyRuleAction::AcceptExpiredOrMissingOrUsedInvite,
        expected: FamilyRuleExpected::ErrInviteTokenNotFound,
    },
    FamilyRuleCase {
        id: "FM-20",
        given: FamilyGivenState::ActiveWithMember(Role::Member),
        permissions: &[GuestPermission::ViewBudget, GuestPermission::ViewBudget],
        action: FamilyRuleAction::ChangeRoleToGuestDuplicatePerms,
        expected: FamilyRuleExpected::DeduplicatedOtherPermissionsEvent,
    },
    FamilyRuleCase {
        id: "FM-21",
        given: FamilyGivenState::ActiveWithGuestMember,
        permissions: &[GuestPermission::ViewBudget],
        action: FamilyRuleAction::ChangeRoleSameRoleSamePerms,
        expected: FamilyRuleExpected::NoOpZeroEvents,
    },
    FamilyRuleCase {
        id: "FM-22",
        given: FamilyGivenState::ActiveWithMember(Role::Member),
        permissions: &[],
        action: FamilyRuleAction::DemoteSelf,
        expected: FamilyRuleExpected::ErrCannotRemoveOwner,
    },
    FamilyRuleCase {
        id: "FM-22",
        given: FamilyGivenState::ActiveWithMember(Role::Member),
        permissions: &[],
        action: FamilyRuleAction::RemoveSelf,
        expected: FamilyRuleExpected::ErrCannotRemoveOwner,
    },
    FamilyRuleCase {
        id: "FM-22",
        given: FamilyGivenState::ActiveWithMember(Role::Member),
        permissions: &[],
        action: FamilyRuleAction::PromoteMemberToOwner,
        expected: FamilyRuleExpected::ErrDuplicateOwner,
    },
    FamilyRuleCase {
        id: "FM-23",
        given: FamilyGivenState::UsedInvite,
        permissions: &[],
        action: FamilyRuleAction::AcceptExpiredOrMissingOrUsedInvite,
        expected: FamilyRuleExpected::ErrTokenAlreadyUsed,
    },
    FamilyRuleCase {
        id: "FM-24",
        given: FamilyGivenState::CallerNotInFamily,
        permissions: &[],
        action: FamilyRuleAction::CallerCreateInvite,
        expected: FamilyRuleExpected::ErrUserNotInFamily,
    },
    FamilyRuleCase {
        id: "FM-24",
        given: FamilyGivenState::CallerNotInFamily,
        permissions: &[],
        action: FamilyRuleAction::CallerChangeRole,
        expected: FamilyRuleExpected::ErrUserNotInFamily,
    },
    FamilyRuleCase {
        id: "FM-24",
        given: FamilyGivenState::CallerNotInFamily,
        permissions: &[],
        action: FamilyRuleAction::CallerRemoveMember,
        expected: FamilyRuleExpected::ErrUserNotInFamily,
    },
    FamilyRuleCase {
        id: "FM-24",
        given: FamilyGivenState::CallerNotInFamily,
        permissions: &[],
        action: FamilyRuleAction::CallerUpdateProfile,
        expected: FamilyRuleExpected::ErrUserNotInFamily,
    },
    FamilyRuleCase {
        id: "FM-24",
        given: FamilyGivenState::SoftDeletedMember,
        permissions: &[],
        action: FamilyRuleAction::CallerCreateInvite,
        expected: FamilyRuleExpected::ErrUserNotInFamily,
    },
    FamilyRuleCase {
        id: "FM-24",
        given: FamilyGivenState::SoftDeletedMember,
        permissions: &[],
        action: FamilyRuleAction::CallerChangeRole,
        expected: FamilyRuleExpected::ErrUserNotInFamily,
    },
    FamilyRuleCase {
        id: "FM-24",
        given: FamilyGivenState::SoftDeletedMember,
        permissions: &[],
        action: FamilyRuleAction::CallerRemoveMember,
        expected: FamilyRuleExpected::ErrUserNotInFamily,
    },
    FamilyRuleCase {
        id: "FM-24",
        given: FamilyGivenState::SoftDeletedMember,
        permissions: &[],
        action: FamilyRuleAction::CallerUpdateProfile,
        expected: FamilyRuleExpected::ErrUserNotInFamily,
    },
    FamilyRuleCase {
        id: "FM-25",
        given: FamilyGivenState::UnknownTargetMember,
        permissions: &[],
        action: FamilyRuleAction::ChangeRoleMissingTarget,
        expected: FamilyRuleExpected::ErrMemberNotFound,
    },
    FamilyRuleCase {
        id: "FM-25",
        given: FamilyGivenState::SoftDeletedTargetMember,
        permissions: &[],
        action: FamilyRuleAction::ChangeRoleMissingTarget,
        expected: FamilyRuleExpected::ErrMemberNotFound,
    },
    FamilyRuleCase {
        id: "FM-25",
        given: FamilyGivenState::UnknownTargetMember,
        permissions: &[],
        action: FamilyRuleAction::RemoveMemberMissingTarget,
        expected: FamilyRuleExpected::ErrMemberNotFound,
    },
    FamilyRuleCase {
        id: "FM-25",
        given: FamilyGivenState::SoftDeletedTargetMember,
        permissions: &[],
        action: FamilyRuleAction::RemoveMemberMissingTarget,
        expected: FamilyRuleExpected::ErrMemberNotFound,
    },
    FamilyRuleCase {
        id: "FM-26",
        given: FamilyGivenState::ActiveWithMember(Role::Member),
        permissions: &[],
        action: FamilyRuleAction::CreateInviteOwnerRole,
        expected: FamilyRuleExpected::ErrDuplicateOwner,
    },
    FamilyRuleCase {
        id: "FM-26",
        given: FamilyGivenState::ActiveWithMember(Role::Member),
        permissions: &[GuestPermission::ViewBudget],
        action: FamilyRuleAction::CreateInviteCustomPerms(Role::Member),
        expected: FamilyRuleExpected::ErrInvariantViolation,
    },
    FamilyRuleCase {
        id: "FM-26",
        given: FamilyGivenState::ActiveWithMember(Role::Member),
        permissions: &[GuestPermission::ViewBudget],
        action: FamilyRuleAction::CreateInviteCustomPerms(Role::Child),
        expected: FamilyRuleExpected::ErrInvariantViolation,
    },
    FamilyRuleCase {
        id: "FM-27",
        given: FamilyGivenState::ActiveWithMember(Role::Member),
        permissions: &[],
        action: FamilyRuleAction::UpdateProfileAsOwner,
        expected: FamilyRuleExpected::ProfileUpdated,
    },
    FamilyRuleCase {
        id: "FM-27",
        given: FamilyGivenState::ActiveWithMember(Role::Member),
        permissions: &[],
        action: FamilyRuleAction::UpdateProfileAsNonOwner,
        expected: FamilyRuleExpected::ErrInsufficientRole(Role::Member),
    },
    FamilyRuleCase {
        id: "FM-27",
        given: FamilyGivenState::ActiveWithMember(Role::Child),
        permissions: &[],
        action: FamilyRuleAction::UpdateProfileAsNonOwner,
        expected: FamilyRuleExpected::ErrInsufficientRole(Role::Child),
    },
    FamilyRuleCase {
        id: "FM-27",
        given: FamilyGivenState::ActiveWithMember(Role::Guest),
        permissions: &[],
        action: FamilyRuleAction::UpdateProfileAsNonOwner,
        expected: FamilyRuleExpected::ErrInsufficientRole(Role::Guest),
    },
    FamilyRuleCase {
        id: "FM-27",
        given: FamilyGivenState::SoftDeletedFamily,
        permissions: &[],
        action: FamilyRuleAction::UpdateProfileOnDeletedFamily,
        expected: FamilyRuleExpected::ErrFamilyDeleted,
    },
];

#[test]
fn fm_role_policy_table_conforms() {
    for case in ROLE_POLICY_TABLE {
        assert_role_policy_case(case);
    }
}

#[test]
fn fm_family_aggregate_rule_table_conforms() {
    for case in FAMILY_RULE_TABLE {
        run_family_rule_case(case).unwrap();
    }
}

fn assert_role_policy_case(case: &RolePolicyCase) {
    match (case.action, case.expected) {
        (RolePolicyAction::HasPermission(perm), RolePolicyExpected::Bool(exp)) => {
            assert_eq!(
                case.role.has_permission(case.permissions, perm),
                exp,
                "{}",
                case.id
            );
        }
        (RolePolicyAction::AllEightPermissions, RolePolicyExpected::Bool(exp)) => {
            assert_all_permissions(case.id, case.role, case.permissions, exp);
        }
        (RolePolicyAction::AllEightNoManageFamily, RolePolicyExpected::Bool(exp)) => {
            assert_all_permissions(case.id, case.role, case.permissions, exp);
            assert!(!case.role.can_manage_family(), "{}", case.id);
        }
        (RolePolicyAction::AssertDebtAccess, expected) => {
            assert_role_result(
                case.id,
                case.role.assert_debt_access(case.permissions),
                expected,
            );
        }
        (RolePolicyAction::AssertFamilyManagement, expected) => {
            assert_role_result(case.id, case.role.assert_family_management(), expected);
        }
        _ => panic!("invalid ROLE_POLICY_TABLE combination for {}", case.id),
    }
}

fn assert_all_permissions(id: &str, role: Role, permissions: &[GuestPermission], expected: bool) {
    for perm in GuestPermission::all() {
        assert_eq!(role.has_permission(permissions, perm), expected, "{id}");
    }
}

fn assert_role_result(id: &str, res: Result<(), DomainError>, expected: RolePolicyExpected) {
    match expected {
        RolePolicyExpected::Ok => assert!(res.is_ok(), "{id}: expected Ok, got {res:?}"),
        RolePolicyExpected::InsufficientRole(role) => {
            assert_eq!(res, Err(DomainError::InsufficientRole { role }), "{id}");
        }
        RolePolicyExpected::Bool(_) => panic!("unexpected Bool expectation for {id}"),
    }
}

fn base_time() -> DateTime<Utc> {
    DateTime::UNIX_EPOCH + Duration::days(20_000)
}

fn build_fixture(given: FamilyGivenState) -> Result<FamilyFixture, DomainError> {
    let owner_user_id = UserId::new_v4();
    let (mut family, owner_member_id) = create_test_family(owner_user_id)?;
    let (member_role, member_perms) = match given {
        FamilyGivenState::ActiveWithGuestMember => (Role::Guest, vec![GuestPermission::ViewBudget]),
        FamilyGivenState::ActiveWithMember(role) => (role, Vec::new()),
        _ => (Role::Member, Vec::new()),
    };
    let member_user_id = UserId::new_v4();
    let (member_id, token) = add_fixture_member(
        &mut family,
        owner_user_id,
        member_user_id,
        member_role,
        member_perms,
    )?;
    let invite = prepare_given_state(&mut family, owner_user_id, member_id, given, token)?;
    Ok(FamilyFixture {
        family,
        owner_user_id,
        owner_member_id,
        member_user_id,
        member_id,
        invite,
    })
}

fn create_test_family(owner_user_id: UserId) -> Result<(Family, MemberId), DomainError> {
    let (family, _) = Family::create_at(
        FamilyName::try_new("Test Family")?,
        CurrencyCode::try_new("USD")?,
        owner_user_id,
        MemberDisplayName::try_new("Alice")?,
        base_time(),
    )?;
    let owner_member_id =
        family
            .members()
            .first()
            .map(FamilyMember::id)
            .ok_or(DomainError::InvariantViolation {
                message: "missing owner".to_owned(),
            })?;
    Ok((family, owner_member_id))
}

/// The raw bearer secret of an invite created in this test (never absent for a fresh invite).
fn raw_token(invite: &InviteToken) -> Result<InviteTokenId, DomainError> {
    invite
        .token()
        .ok_or(DomainError::Family(FamilyError::InviteTokenNotFound))
}

fn add_fixture_member(
    family: &mut Family,
    owner_user_id: UserId,
    member_user_id: UserId,
    role: Role,
    permissions: Vec<GuestPermission>,
) -> Result<(MemberId, InviteToken), DomainError> {
    let ttl = InviteTtl::from_days(7)?;
    let (token, _) =
        family.create_invite_at(owner_user_id, role, permissions, None, ttl, base_time())?;
    let (member, _) = family.accept_invite_at(
        raw_token(&token)?,
        member_user_id,
        MemberDisplayName::try_new("Bob")?,
        base_time() + Duration::hours(1),
    )?;
    Ok((member.id(), token))
}

fn prepare_given_state(
    family: &mut Family,
    owner_user_id: UserId,
    member_id: MemberId,
    given: FamilyGivenState,
    used_token: InviteToken,
) -> Result<Option<InviteToken>, DomainError> {
    let t2 = base_time() + Duration::hours(2);
    match given {
        FamilyGivenState::SoftDeletedMember | FamilyGivenState::SoftDeletedTargetMember => {
            family.remove_member_at(owner_user_id, member_id, t2)?;
            Ok(None)
        }
        FamilyGivenState::SoftDeletedFamily => {
            *family = mark_family_deleted(family, t2);
            Ok(None)
        }
        FamilyGivenState::ExpiredInviteAtBoundary
        | FamilyGivenState::ExpiredInviteAfterBoundary => {
            let ttl = InviteTtl::try_new(60)?;
            let (inv, _) =
                family.create_invite_at(owner_user_id, Role::Member, vec![], None, ttl, t2)?;
            Ok(Some(inv))
        }
        FamilyGivenState::UsedInvite => Ok(Some(used_token)),
        _ => Ok(None),
    }
}

fn mark_family_deleted(family: &Family, deleted_at: DateTime<Utc>) -> Family {
    Family::reconstitute(FamilyParams {
        id: family.id(),
        name: family.name().clone(),
        home_currency: family.home_currency().clone(),
        members: family.members().to_vec(),
        invite_tokens: family.invite_tokens().to_vec(),
        created_at: family.created_at(),
        deleted_at: Some(deleted_at),
    })
}

fn run_family_rule_case(case: &FamilyRuleCase) -> Result<(), DomainError> {
    let mut fx = build_fixture(case.given)?;
    let now = base_time() + Duration::hours(3);

    match (case.action, case.expected) {
        (
            FamilyRuleAction::AcceptInviteAsExistingActive,
            FamilyRuleExpected::MemberAlreadyExistsTokenUnused,
        ) => assert_existing_active_rejected(case.id, &mut fx, now),
        (
            FamilyRuleAction::AcceptInviteReactivate,
            FamilyRuleExpected::ReactivatedPreservingMemberId,
        ) => assert_reactivated(case.id, &mut fx, case.permissions, now),
        (
            FamilyRuleAction::ChangeRoleToGuestDuplicatePerms,
            FamilyRuleExpected::DeduplicatedOtherPermissionsEvent,
        ) => assert_dedup_role_change(case.id, &mut fx, case.permissions, now),
        (FamilyRuleAction::ChangeRoleSameRoleSamePerms, FamilyRuleExpected::NoOpZeroEvents) => {
            let events = fx.family.change_member_role_at(
                fx.owner_user_id,
                fx.member_id,
                Role::Guest,
                case.permissions.to_vec(),
                now,
            )?;
            assert!(events.is_empty(), "{}", case.id);
            Ok(())
        }
        (FamilyRuleAction::UpdateProfileAsOwner, FamilyRuleExpected::ProfileUpdated) => {
            assert_profile_updated(case.id, &mut fx)
        }
        _ => assert_error_rule_case(case, &mut fx, now),
    }
}

fn assert_existing_active_rejected(
    id: &str,
    fx: &mut FamilyFixture,
    now: DateTime<Utc>,
) -> Result<(), DomainError> {
    let ttl = InviteTtl::from_days(7)?;
    let (token, _) =
        fx.family
            .create_invite_at(fx.owner_user_id, Role::Member, vec![], None, ttl, now)?;
    let name = MemberDisplayName::try_new("Dup")?;
    let err = fx
        .family
        .accept_invite_at(raw_token(&token)?, fx.member_user_id, name, now)
        .err();
    let expected = Some(DomainError::Family(FamilyError::MemberAlreadyExists {
        user_id: fx.member_user_id,
    }));
    assert_eq!(err, expected, "{id}");
    let stored = fx
        .family
        .invite_tokens()
        .iter()
        .find(|t| t.token() == token.token());
    assert!(stored.is_some_and(|t| !t.is_used()), "{id}");
    Ok(())
}

fn assert_reactivated(
    id: &str,
    fx: &mut FamilyFixture,
    perms: &[GuestPermission],
    now: DateTime<Utc>,
) -> Result<(), DomainError> {
    let rel = Relationship::try_new("Grandma")?;
    let (token, _) = fx.family.create_invite_at(
        fx.owner_user_id,
        Role::Guest,
        perms.to_vec(),
        Some(rel.clone()),
        InviteTtl::from_days(7)?,
        now,
    )?;
    let (member, events) = fx.family.accept_invite_at(
        raw_token(&token)?,
        fx.member_user_id,
        MemberDisplayName::try_new("Grandma Alice")?,
        now + Duration::minutes(1),
    )?;
    assert_eq!(member.id(), fx.member_id, "{id}");
    assert!(member.is_active() && member.deleted_at().is_none(), "{id}");
    assert_eq!(member.relationship(), Some(&rel), "{id}");
    assert_eq!(member.permissions(), perms, "{id}");
    assert!(
        matches!(
            events.as_slice(),
            [DomainEvent::Family(FamilyEvent::MemberJoined { .. })]
        ),
        "{id}"
    );
    Ok(())
}

fn assert_dedup_role_change(
    id: &str,
    fx: &mut FamilyFixture,
    perms: &[GuestPermission],
    now: DateTime<Utc>,
) -> Result<(), DomainError> {
    let events = fx.family.change_member_role_at(
        fx.owner_user_id,
        fx.member_id,
        Role::Guest,
        perms.to_vec(),
        now,
    )?;
    let updated = fx.family.members().iter().find(|m| m.id() == fx.member_id);
    assert_eq!(
        updated.map(FamilyMember::permissions),
        Some([GuestPermission::ViewBudget].as_slice()),
        "{id}"
    );
    assert!(
        matches!(
            events.as_slice(),
            [DomainEvent::Family(FamilyEvent::MemberRoleChanged { new_role: Role::Guest, permissions, .. })]
                if permissions == &[GuestPermission::ViewBudget]
        ),
        "{id}"
    );
    Ok(())
}

fn assert_profile_updated(id: &str, fx: &mut FamilyFixture) -> Result<(), DomainError> {
    let new_name = FamilyName::try_new("Updated Family")?;
    let new_curr = CurrencyCode::try_new("EUR")?;
    fx.family
        .update_profile(fx.owner_user_id, new_name.clone(), new_curr.clone())?;
    assert_eq!(fx.family.name(), &new_name, "{id}");
    assert_eq!(fx.family.home_currency(), &new_curr, "{id}");
    Ok(())
}

fn assert_error_rule_case(
    case: &FamilyRuleCase,
    fx: &mut FamilyFixture,
    now: DateTime<Utc>,
) -> Result<(), DomainError> {
    let err = execute_error_action(case, fx, now)?;
    match (case.expected, err) {
        (
            FamilyRuleExpected::ErrFamilyDeleted,
            Some(DomainError::Family(FamilyError::FamilyDeleted)),
        )
        | (
            FamilyRuleExpected::ErrTokenExpired,
            Some(DomainError::Family(FamilyError::TokenExpired)),
        )
        | (
            FamilyRuleExpected::ErrInviteTokenNotFound,
            Some(DomainError::Family(FamilyError::InviteTokenNotFound)),
        )
        | (
            FamilyRuleExpected::ErrTokenAlreadyUsed,
            Some(DomainError::Family(FamilyError::TokenAlreadyUsed)),
        )
        | (
            FamilyRuleExpected::ErrCannotRemoveOwner,
            Some(DomainError::Family(FamilyError::CannotRemoveOwner)),
        )
        | (
            FamilyRuleExpected::ErrDuplicateOwner,
            Some(DomainError::Family(FamilyError::DuplicateOwner)),
        )
        | (
            FamilyRuleExpected::ErrUserNotInFamily,
            Some(DomainError::Family(FamilyError::UserNotInFamily { .. })),
        )
        | (
            FamilyRuleExpected::ErrMemberNotFound,
            Some(DomainError::Family(FamilyError::MemberNotFound { .. })),
        )
        | (
            FamilyRuleExpected::ErrInvariantViolation,
            Some(DomainError::InvariantViolation { .. }),
        ) => Ok(()),
        (
            FamilyRuleExpected::ErrInsufficientRole(r1),
            Some(DomainError::InsufficientRole { role: r2 }),
        ) if r1 == r2 => Ok(()),
        (expected, actual) => panic!(
            "{}: unexpected result {actual:?} for {expected:?}",
            case.id as &str
        ),
    }
}

fn execute_error_action(
    case: &FamilyRuleCase,
    fx: &mut FamilyFixture,
    now: DateTime<Utc>,
) -> Result<Option<DomainError>, DomainError> {
    use FamilyRuleAction::*;
    let res = match case.action {
        CreateInviteOnDeletedFamily
        | AcceptInviteOnDeletedFamily
        | ChangeRoleOnDeletedFamily
        | RemoveMemberOnDeletedFamily
        | UpdateProfileOnDeletedFamily => execute_deleted_family_action(case.action, fx, now)?,
        AcceptExpiredOrMissingOrUsedInvite | CreateInviteOwnerRole | CreateInviteCustomPerms(_) => {
            execute_invite_action(case, fx, now)?
        }
        CallerCreateInvite | CallerChangeRole | CallerRemoveMember | CallerUpdateProfile => {
            execute_unauthorized_caller_action(case.action, case.given, fx, now)?
        }
        DemoteSelf
        | RemoveSelf
        | PromoteMemberToOwner
        | ChangeRoleMissingTarget
        | RemoveMemberMissingTarget => execute_governance_action(case.action, case.given, fx, now)?,
        UpdateProfileAsNonOwner => execute_non_owner_profile(fx)?,
        AcceptInviteAsExistingActive
        | AcceptInviteReactivate
        | ChangeRoleToGuestDuplicatePerms
        | ChangeRoleSameRoleSamePerms
        | UpdateProfileAsOwner => panic!("{}: success action reached error executor", case.id),
    };
    Ok(res.err())
}

fn execute_deleted_family_action(
    action: FamilyRuleAction,
    fx: &mut FamilyFixture,
    now: DateTime<Utc>,
) -> Result<Result<(), DomainError>, DomainError> {
    let ttl = InviteTtl::from_days(1)?;
    let bob = MemberDisplayName::try_new("Bob")?;
    Ok(match action {
        FamilyRuleAction::CreateInviteOnDeletedFamily => fx
            .family
            .create_invite_at(fx.owner_user_id, Role::Member, vec![], None, ttl, now)
            .map(|_| ()),
        FamilyRuleAction::AcceptInviteOnDeletedFamily => fx
            .family
            .accept_invite_at(InviteTokenId::new_v4(), UserId::new_v4(), bob, now)
            .map(|_| ()),
        FamilyRuleAction::ChangeRoleOnDeletedFamily => fx
            .family
            .change_member_role_at(
                fx.owner_user_id,
                fx.owner_member_id,
                Role::Member,
                vec![],
                now,
            )
            .map(|_| ()),
        FamilyRuleAction::RemoveMemberOnDeletedFamily => fx
            .family
            .remove_member_at(fx.owner_user_id, fx.owner_member_id, now)
            .map(|_| ()),
        FamilyRuleAction::UpdateProfileOnDeletedFamily => fx.family.update_profile(
            fx.owner_user_id,
            FamilyName::try_new("Renamed")?,
            CurrencyCode::try_new("EUR")?,
        ),
        _ => unreachable!("non-deleted-family action"),
    })
}

fn execute_invite_action(
    case: &FamilyRuleCase,
    fx: &mut FamilyFixture,
    now: DateTime<Utc>,
) -> Result<Result<(), DomainError>, DomainError> {
    let ttl = InviteTtl::from_days(1)?;
    let bob = MemberDisplayName::try_new("Bob")?;
    Ok(match case.action {
        FamilyRuleAction::AcceptExpiredOrMissingOrUsedInvite => {
            accept_special_invite(case.given, fx, bob, now)
        }
        FamilyRuleAction::CreateInviteOwnerRole => fx
            .family
            .create_invite_at(fx.owner_user_id, Role::Owner, vec![], None, ttl, now)
            .map(|_| ()),
        FamilyRuleAction::CreateInviteCustomPerms(role) => {
            let perms = case.permissions.to_vec();
            fx.family
                .create_invite_at(fx.owner_user_id, role, perms, None, ttl, now)
                .map(|_| ())
        }
        _ => unreachable!("non-invite action"),
    })
}

fn execute_unauthorized_caller_action(
    action: FamilyRuleAction,
    given: FamilyGivenState,
    fx: &mut FamilyFixture,
    now: DateTime<Utc>,
) -> Result<Result<(), DomainError>, DomainError> {
    let caller = match given {
        FamilyGivenState::SoftDeletedMember => fx.member_user_id,
        _ => UserId::new_v4(),
    };
    let ttl = InviteTtl::from_days(1)?;
    Ok(match action {
        FamilyRuleAction::CallerCreateInvite => fx
            .family
            .create_invite_at(caller, Role::Member, vec![], None, ttl, now)
            .map(|_| ()),
        FamilyRuleAction::CallerChangeRole => fx
            .family
            .change_member_role_at(caller, fx.owner_member_id, Role::Child, vec![], now)
            .map(|_| ()),
        FamilyRuleAction::CallerRemoveMember => fx
            .family
            .remove_member_at(caller, fx.owner_member_id, now)
            .map(|_| ()),
        FamilyRuleAction::CallerUpdateProfile => fx.family.update_profile(
            caller,
            FamilyName::try_new("Renamed")?,
            CurrencyCode::try_new("EUR")?,
        ),
        _ => unreachable!("non-caller action"),
    })
}

fn execute_governance_action(
    action: FamilyRuleAction,
    given: FamilyGivenState,
    fx: &mut FamilyFixture,
    now: DateTime<Utc>,
) -> Result<Result<(), DomainError>, DomainError> {
    let target = match given {
        FamilyGivenState::SoftDeletedTargetMember => fx.member_id,
        _ => MemberId::new_v4(),
    };
    Ok(match action {
        FamilyRuleAction::DemoteSelf => fx
            .family
            .change_member_role_at(
                fx.owner_user_id,
                fx.owner_member_id,
                Role::Member,
                vec![],
                now,
            )
            .map(|_| ()),
        FamilyRuleAction::RemoveSelf => fx
            .family
            .remove_member_at(fx.owner_user_id, fx.owner_member_id, now)
            .map(|_| ()),
        FamilyRuleAction::PromoteMemberToOwner => fx
            .family
            .change_member_role_at(fx.owner_user_id, fx.member_id, Role::Owner, vec![], now)
            .map(|_| ()),
        FamilyRuleAction::ChangeRoleMissingTarget => fx
            .family
            .change_member_role_at(fx.owner_user_id, target, Role::Child, vec![], now)
            .map(|_| ()),
        FamilyRuleAction::RemoveMemberMissingTarget => fx
            .family
            .remove_member_at(fx.owner_user_id, target, now)
            .map(|_| ()),
        _ => unreachable!("non-governance action"),
    })
}

fn execute_non_owner_profile(
    fx: &mut FamilyFixture,
) -> Result<Result<(), DomainError>, DomainError> {
    let name = FamilyName::try_new("Renamed")?;
    let currency = CurrencyCode::try_new("EUR")?;
    Ok(fx.family.update_profile(fx.member_user_id, name, currency))
}

fn accept_special_invite(
    given: FamilyGivenState,
    fx: &mut FamilyFixture,
    bob: MemberDisplayName,
    now: DateTime<Utc>,
) -> Result<(), DomainError> {
    let (token_id, accept_at) = match (given, fx.invite.as_ref()) {
        (FamilyGivenState::ExpiredInviteAtBoundary, Some(inv)) => {
            (raw_token(inv)?, inv.expires_at())
        }
        (FamilyGivenState::ExpiredInviteAfterBoundary, Some(inv)) => {
            (raw_token(inv)?, inv.expires_at() + Duration::seconds(1))
        }
        (FamilyGivenState::UsedInvite, Some(inv)) => (raw_token(inv)?, now),
        _ => (InviteTokenId::new_v4(), now),
    };
    fx.family
        .accept_invite_at(token_id, UserId::new_v4(), bob, accept_at)
        .map(|_| ())
}

#[test]
fn fm_30_create_invite_populates_hash_and_emits_hashed_event() {
    let mut fx = build_fixture(FamilyGivenState::ActiveWithMember(Role::Member)).unwrap();
    let now = base_time() + Duration::hours(1);
    let ttl = InviteTtl::from_days(7).unwrap();
    let perms = vec![GuestPermission::ViewLoans];

    let (invite, events) = fx
        .family
        .create_invite_at(fx.owner_user_id, Role::Guest, perms.clone(), None, ttl, now)
        .unwrap();

    let expected_hash = domain::family::InviteTokenHash::from_token_id(invite.token().unwrap());
    assert_eq!(invite.token_hash(), &expected_hash);
    assert_eq!(events.len(), 1);
    match &events[0] {
        DomainEvent::Family(FamilyEvent::MemberInvited {
            invite_id,
            invite_token_hash,
            role,
            permissions,
            ..
        }) => {
            assert_eq!(*invite_id, invite.id());
            assert_eq!(invite_token_hash, &expected_hash);
            assert_eq!(*role, Role::Guest);
            assert_eq!(permissions, &perms);
        }
        other => panic!("FM-30: expected MemberInvited, got {other:?}"),
    }
    let event_json = serde_json::to_string(&events[0]).unwrap();
    assert!(!event_json.contains(&invite.token().unwrap().to_string()));
}

#[test]
fn fm_31_reconstituted_hashed_invite_verifies_presented_token() {
    let fx = build_fixture(FamilyGivenState::ActiveWithMember(Role::Member)).unwrap();
    let now = base_time() + Duration::hours(2);
    let presented = InviteTokenId::new_v4();
    let invite = InviteToken::reconstitute_hashed(domain::family::HashedInviteTokenParams {
        id: domain::shared_kernel::InviteId::new_v4(),
        token_hash: domain::family::InviteTokenHash::from_token_id(presented),
        family_id: fx.family.id(),
        role: Role::Guest,
        permissions: vec![GuestPermission::ViewLoans],
        relationship: None,
        created_by: fx.owner_member_id,
        created_at: base_time(),
        expires_at: now + Duration::days(7),
        used: false,
    });
    let mut fam = Family::reconstitute(domain::family::FamilyParams {
        id: fx.family.id(),
        name: fx.family.name().clone(),
        home_currency: fx.family.home_currency().clone(),
        members: fx.family.members().to_vec(),
        invite_tokens: vec![invite],
        created_at: fx.family.created_at(),
        deleted_at: None,
    });
    let bob = MemberDisplayName::try_new("Bob").unwrap();
    let err = fam
        .accept_invite_at(InviteTokenId::new_v4(), UserId::new_v4(), bob.clone(), now)
        .unwrap_err();
    assert_eq!(err, DomainError::Family(FamilyError::InviteTokenNotFound));

    let (member, events) = fam
        .accept_invite_at(presented, UserId::new_v4(), bob, now)
        .unwrap();
    assert_eq!(member.role(), Role::Guest);
    assert!(fam.invite_tokens().iter().all(InviteToken::is_used));
    assert!(matches!(
        events.as_slice(),
        [DomainEvent::Family(FamilyEvent::MemberJoined { .. })]
    ));
}

#[test]
fn fm_32_guest_role_rename_and_guest_only_custom_permissions() {
    assert_eq!(Role::try_from("guest").unwrap(), Role::Guest);
    assert!(Role::try_from("other").is_err());
    let serialized = serde_json::to_string(&Role::Guest).unwrap();
    assert_eq!(serialized, "\"guest\"");
    assert_eq!(
        serde_json::from_str::<Role>(&serialized).unwrap(),
        Role::Guest
    );
    assert!(serde_json::from_str::<Role>("\"other\"").is_err());

    let loans_only = [GuestPermission::ViewLoans];
    assert!(Role::Guest.has_permission(&loans_only, GuestPermission::ViewLoans));
    assert!(!Role::Guest.has_permission(&loans_only, GuestPermission::ViewBudget));

    let mut fx = build_fixture(FamilyGivenState::ActiveWithMember(Role::Member)).unwrap();
    let now = base_time() + Duration::hours(1);
    let ttl = InviteTtl::from_days(1).unwrap();
    let res = fx.family.create_invite_at(
        fx.owner_user_id,
        Role::Member,
        vec![GuestPermission::ViewBudget],
        None,
        ttl,
        now,
    );
    assert!(matches!(res, Err(DomainError::InvariantViolation { .. })));

    let ok = fx.family.change_member_role_at(
        fx.owner_user_id,
        fx.member_id,
        Role::Guest,
        vec![GuestPermission::ViewBudget],
        now,
    );
    assert!(ok.is_ok());
}

#[test]
fn fm_33_manage_loans_is_owner_and_member_only() {
    for role in [Role::Owner, Role::Member] {
        assert!(role.can(&[], FamilyMemberCapability::ManageLoans));
        let actor = FamilyActor::new(MemberId::new_v4(), role, &[]);
        assert_eq!(actor.require(FamilyMemberCapability::ManageLoans), Ok(()));
    }
    for (role, perms) in [
        (Role::Child, &[] as &[GuestPermission]),
        (Role::Guest, ALL_EIGHT_PERMS),
    ] {
        assert!(!role.can(perms, FamilyMemberCapability::ManageLoans));
        let actor = FamilyActor::new(MemberId::new_v4(), role, perms);
        assert_eq!(
            actor.require(FamilyMemberCapability::ManageLoans),
            Err(DomainError::InsufficientRole { role })
        );
    }
}

#[test]
fn fm_34_manage_loans_implies_debt_read_access_and_guest_view_loans_is_read_only() {
    let view_only: &[GuestPermission] = &[GuestPermission::ViewLoans];
    for role in [Role::Owner, Role::Member, Role::Child, Role::Guest] {
        for perms in [&[] as &[GuestPermission], view_only, ALL_EIGHT_PERMS] {
            if role.can(perms, FamilyMemberCapability::ManageLoans) {
                assert!(role.can_access_debt_features(perms), "{role:?} {perms:?}");
            }
        }
    }
    assert!(Role::Guest.can_access_debt_features(view_only));
    assert!(!Role::Guest.can(view_only, FamilyMemberCapability::ManageLoans));
}

// ─── Sprint 6 capabilities (`FM-35`..`FM-43`, `S6-P0-12`) ─────────────────────

const ALL_TEN_PERMS: &[GuestPermission] = &[
    GuestPermission::RecordOwnTransactions,
    GuestPermission::RecordAnyTransaction,
    GuestPermission::ViewAllTransactions,
    GuestPermission::ViewAllAccounts,
    GuestPermission::ManageOwnAccounts,
    GuestPermission::ViewLoans,
    GuestPermission::ViewBudget,
    GuestPermission::ViewReports,
    GuestPermission::ViewRecurring,
    GuestPermission::ViewGoals,
];

/// Asserts `Role::can` and `FamilyActor::require` agree with `expected` for one case.
fn assert_capability(
    id: &str,
    role: Role,
    custom: &[GuestPermission],
    cap: FamilyMemberCapability,
    expected: bool,
) {
    assert_eq!(
        role.can(custom, cap),
        expected,
        "{id}: can {role:?} {custom:?} {cap:?}"
    );
    let expected_result = if expected {
        Ok(())
    } else {
        Err(DomainError::InsufficientRole { role })
    };
    assert_eq!(
        FamilyActor::new(MemberId::new_v4(), role, custom).require(cap),
        expected_result,
        "{id}: require {role:?} {custom:?} {cap:?}"
    );
}

#[test]
fn fm_35_view_recurring_owner_member_and_granted_guest() {
    let cap = FamilyMemberCapability::ViewRecurring;
    let view: &[GuestPermission] = &[GuestPermission::ViewRecurring];
    assert_capability("FM-35 (a)", Role::Owner, &[], cap, true);
    assert_capability("FM-35 (b)", Role::Member, &[], cap, true);
    assert_capability("FM-35 (c)", Role::Child, view, cap, false);
    assert_capability("FM-35 (d)", Role::Guest, &[], cap, false);
    assert_capability("FM-35 (e)", Role::Guest, view, cap, true);
}

#[test]
fn fm_36_manage_recurring_is_owner_and_member_only() {
    let cap = FamilyMemberCapability::ManageRecurring;
    assert_capability("FM-36 (a)", Role::Owner, &[], cap, true);
    assert_capability("FM-36 (b)", Role::Member, &[], cap, true);
    assert_capability("FM-36 (c)", Role::Child, &[], cap, false);
    assert_capability("FM-36 (d)", Role::Guest, ALL_TEN_PERMS, cap, false);
}

#[test]
fn fm_37_manage_budget_is_owner_only() {
    let cap = FamilyMemberCapability::ManageBudget;
    assert_capability("FM-37 (a)", Role::Owner, &[], cap, true);
    assert_capability("FM-37 (b)", Role::Member, &[], cap, false);
    assert_capability("FM-37 (c)", Role::Child, &[], cap, false);
    assert_capability("FM-37 (d)", Role::Guest, ALL_TEN_PERMS, cap, false);
}

#[test]
fn fm_38_view_goals_owner_member_child_and_granted_guest() {
    let cap = FamilyMemberCapability::ViewGoals;
    assert_capability("FM-38 (a)", Role::Owner, &[], cap, true);
    assert_capability("FM-38 (b)", Role::Member, &[], cap, true);
    assert_capability("FM-38 (c)", Role::Child, &[], cap, true);
    assert_capability("FM-38 (d)", Role::Guest, &[], cap, false);
    assert_capability(
        "FM-38 (e)",
        Role::Guest,
        &[GuestPermission::ViewGoals],
        cap,
        true,
    );
}

#[test]
fn fm_39_manage_goals_is_owner_and_member_only() {
    let cap = FamilyMemberCapability::ManageGoals;
    assert_capability("FM-39 (a)", Role::Owner, &[], cap, true);
    assert_capability("FM-39 (b)", Role::Member, &[], cap, true);
    assert_capability("FM-39 (c)", Role::Child, &[], cap, false);
    assert_capability("FM-39 (d)", Role::Guest, ALL_TEN_PERMS, cap, false);
}

#[test]
fn fm_40_contribute_to_goal_owner_member_child_not_guest() {
    let cap = FamilyMemberCapability::ContributeToGoal;
    assert_capability("FM-40 (a)", Role::Owner, &[], cap, true);
    assert_capability("FM-40 (b)", Role::Member, &[], cap, true);
    assert_capability("FM-40 (c)", Role::Child, &[], cap, true);
    assert_capability("FM-40 (d)", Role::Guest, ALL_TEN_PERMS, cap, false);
}

#[test]
fn fm_41_guest_permission_set_has_ten_flags_with_new_view_flags() {
    let all = GuestPermission::all();
    assert_eq!(all.len(), 10);
    for flag in ALL_TEN_PERMS {
        assert!(all.contains(flag), "{flag:?} missing from all()");
    }
    for (flag, wire, cap) in [
        (
            GuestPermission::ViewRecurring,
            "\"view_recurring\"",
            FamilyMemberCapability::ViewRecurring,
        ),
        (
            GuestPermission::ViewGoals,
            "\"view_goals\"",
            FamilyMemberCapability::ViewGoals,
        ),
    ] {
        assert_eq!(serde_json::to_string(&flag).ok().as_deref(), Some(wire));
        assert_eq!(
            serde_json::from_str::<GuestPermission>(wire).ok(),
            Some(flag)
        );
        assert_eq!(flag.into_capability(), cap);
    }
}

#[test]
fn fm_42_role_locked_sprint_6_capabilities_are_not_guest_permissions() {
    for wire in [
        "\"manage_recurring\"",
        "\"manage_budget\"",
        "\"manage_goals\"",
        "\"contribute_to_goal\"",
    ] {
        assert!(
            serde_json::from_str::<GuestPermission>(wire).is_err(),
            "{wire} must not deserialize as a GuestPermission"
        );
    }
}

#[test]
fn fm_43_view_budget_unchanged_and_new_view_flags_independent() {
    use FamilyMemberCapability::{ViewBudget, ViewGoals, ViewRecurring};
    let budget_only: &[GuestPermission] = &[GuestPermission::ViewBudget];
    let new_flags: &[GuestPermission] =
        &[GuestPermission::ViewRecurring, GuestPermission::ViewGoals];
    for (id, role, custom, expected) in [
        ("FM-43 (a)", Role::Owner, &[] as &[GuestPermission], true),
        ("FM-43 (b)", Role::Member, &[], true),
        ("FM-43 (c)", Role::Child, &[], false),
        ("FM-43 (d)", Role::Guest, budget_only, true),
        ("FM-43 (e)", Role::Guest, new_flags, false),
    ] {
        assert_eq!(role.can(custom, ViewBudget), expected, "{id}: ViewBudget");
    }
    assert!(
        !Role::Guest.can(budget_only, ViewRecurring),
        "FM-43 (d): ViewRecurring"
    );
    assert!(
        !Role::Guest.can(budget_only, ViewGoals),
        "FM-43 (d): ViewGoals"
    );
    assert!(
        Role::Guest.can(new_flags, ViewRecurring),
        "FM-43 (e): ViewRecurring"
    );
    assert!(
        Role::Guest.can(new_flags, ViewGoals),
        "FM-43 (e): ViewGoals"
    );
}
