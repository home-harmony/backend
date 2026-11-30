//! Blind spec-backed conformance tests for `backend/specs/domain/payment-accounts.md` (`AC-01`..`AC-08`).

use chrono::{DateTime, Duration, Utc};
use rust_decimal::Decimal;

use domain::entities::{
    PaymentAccount, PaymentAccountParams, RegisterAccountParams, UpdateAccountParams,
};
use domain::errors::DomainError;
use domain::events::DomainEvent;
use domain::value_objects::{
    AccountId, AccountKind, AccountName, BankName, CurrencyCode, FamilyId, HexColor, LastFour,
    MemberId, Money, Permission, Role, SignedMoney,
};

struct CallerSpec {
    is_owner: bool,
    role: Role,
    permissions: &'static [Permission],
}

struct ViewCase {
    id: &'static str,
    caller: CallerSpec,
    expected_allowed: bool,
}

const AC_01_REGISTER_CALLERS: &[(Role, &[Permission])] = &[
    (Role::Owner, &[]),
    (Role::Member, &[]),
    (Role::Child, &[]),
    (Role::Guest, &[Permission::ManageOwnAccounts]),
];

const AC_01_UNAUTHORIZED_REGISTER_CALLERS: &[(Role, &[Permission])] = &[
    (Role::Guest, &[]),
    (Role::Guest, &[Permission::ViewAllAccounts]),
    (Role::Guest, &[Permission::ViewBudget]),
];

const AC_02_NON_CREDIT_KINDS: &[AccountKind] = &[
    AccountKind::DebitCard,
    AccountKind::Cash,
    AccountKind::BankAccount,
];

const AC_04_NON_OWNER_CALLERS: &[(Role, &[Permission])] = &[
    (Role::Member, &[]),
    (Role::Child, &[]),
    (Role::Guest, &[Permission::ManageOwnAccounts]),
    (
        Role::Guest,
        &[Permission::ManageOwnAccounts, Permission::ViewAllAccounts],
    ),
];

const AC_05_AUTHORIZED_MUTATORS: &[CallerSpec] = &[
    CallerSpec {
        is_owner: true,
        role: Role::Owner,
        permissions: &[],
    },
    CallerSpec {
        is_owner: true,
        role: Role::Member,
        permissions: &[],
    },
    CallerSpec {
        is_owner: true,
        role: Role::Child,
        permissions: &[],
    },
    CallerSpec {
        is_owner: true,
        role: Role::Guest,
        permissions: &[Permission::ManageOwnAccounts],
    },
    CallerSpec {
        is_owner: false,
        role: Role::Owner,
        permissions: &[],
    },
];

const AC_06_UNAUTHORIZED_MUTATORS: &[CallerSpec] = &[
    CallerSpec {
        is_owner: false,
        role: Role::Member,
        permissions: &[],
    },
    CallerSpec {
        is_owner: false,
        role: Role::Child,
        permissions: &[],
    },
    CallerSpec {
        is_owner: false,
        role: Role::Guest,
        permissions: &[Permission::ViewAllAccounts, Permission::ManageOwnAccounts],
    },
    CallerSpec {
        is_owner: false,
        role: Role::Guest,
        permissions: &[Permission::ViewAllAccounts],
    },
    CallerSpec {
        is_owner: false,
        role: Role::Guest,
        permissions: &[],
    },
    CallerSpec {
        is_owner: true,
        role: Role::Guest,
        permissions: &[],
    },
    CallerSpec {
        is_owner: true,
        role: Role::Guest,
        permissions: &[Permission::ViewAllAccounts],
    },
];

const AC_08_VIEW_MATRIX: &[ViewCase] = &[
    ViewCase {
        id: "AC-08",
        caller: CallerSpec {
            is_owner: false,
            role: Role::Child,
            permissions: &[],
        },
        expected_allowed: false,
    },
    ViewCase {
        id: "AC-08",
        caller: CallerSpec {
            is_owner: false,
            role: Role::Child,
            permissions: &[Permission::ViewAllAccounts],
        },
        expected_allowed: false,
    },
    ViewCase {
        id: "AC-08",
        caller: CallerSpec {
            is_owner: false,
            role: Role::Guest,
            permissions: &[Permission::ManageOwnAccounts],
        },
        expected_allowed: false,
    },
    ViewCase {
        id: "AC-08",
        caller: CallerSpec {
            is_owner: false,
            role: Role::Guest,
            permissions: &[],
        },
        expected_allowed: false,
    },
    ViewCase {
        id: "AC-08",
        caller: CallerSpec {
            is_owner: false,
            role: Role::Guest,
            permissions: &[Permission::ViewBudget, Permission::RecordOwnTransactions],
        },
        expected_allowed: false,
    },
    ViewCase {
        id: "AC-08",
        caller: CallerSpec {
            is_owner: true,
            role: Role::Guest,
            permissions: &[],
        },
        expected_allowed: false,
    },
    ViewCase {
        id: "AC-08",
        caller: CallerSpec {
            is_owner: true,
            role: Role::Guest,
            permissions: &[Permission::ViewBudget],
        },
        expected_allowed: false,
    },
    ViewCase {
        id: "AC-08",
        caller: CallerSpec {
            is_owner: true,
            role: Role::Owner,
            permissions: &[],
        },
        expected_allowed: true,
    },
    ViewCase {
        id: "AC-08",
        caller: CallerSpec {
            is_owner: true,
            role: Role::Member,
            permissions: &[],
        },
        expected_allowed: true,
    },
    ViewCase {
        id: "AC-08",
        caller: CallerSpec {
            is_owner: true,
            role: Role::Child,
            permissions: &[],
        },
        expected_allowed: true,
    },
    ViewCase {
        id: "AC-08",
        caller: CallerSpec {
            is_owner: true,
            role: Role::Guest,
            permissions: &[Permission::ManageOwnAccounts],
        },
        expected_allowed: true,
    },
    ViewCase {
        id: "AC-08",
        caller: CallerSpec {
            is_owner: true,
            role: Role::Guest,
            permissions: &[Permission::ViewAllAccounts],
        },
        expected_allowed: true,
    },
    ViewCase {
        id: "AC-08",
        caller: CallerSpec {
            is_owner: true,
            role: Role::Guest,
            permissions: &[Permission::ViewAllAccounts, Permission::ManageOwnAccounts],
        },
        expected_allowed: true,
    },
    ViewCase {
        id: "AC-08",
        caller: CallerSpec {
            is_owner: false,
            role: Role::Owner,
            permissions: &[],
        },
        expected_allowed: true,
    },
    ViewCase {
        id: "AC-08",
        caller: CallerSpec {
            is_owner: false,
            role: Role::Member,
            permissions: &[],
        },
        expected_allowed: true,
    },
    ViewCase {
        id: "AC-08",
        caller: CallerSpec {
            is_owner: false,
            role: Role::Guest,
            permissions: &[Permission::ViewAllAccounts],
        },
        expected_allowed: true,
    },
    ViewCase {
        id: "AC-08",
        caller: CallerSpec {
            is_owner: false,
            role: Role::Guest,
            permissions: &[Permission::ViewAllAccounts, Permission::ManageOwnAccounts],
        },
        expected_allowed: true,
    },
];

#[test]
fn ac_01_register_credit_card_succeeds_for_callers_with_manage_own_accounts() {
    for &(role, perms) in AC_01_REGISTER_CALLERS {
        assert_ac_01_credit_card_registration(role, perms).unwrap();
    }
}

#[test]
fn ac_01_register_all_account_kinds_and_reject_guest_without_manage_own() {
    assert_register_all_kinds_succeeds().unwrap();
    for &(role, perms) in AC_01_UNAUTHORIZED_REGISTER_CALLERS {
        let member_id = MemberId::new_v4();
        let params = base_credit_card_params(member_id, member_id, role, perms).unwrap();
        let err = PaymentAccount::register(params).err();
        assert_eq!(
            err,
            Some(DomainError::InsufficientRole { role }),
            "AC-01: unauthorized caller ({role:?}, {perms:?}) must fail"
        );
    }
}

#[test]
fn ac_02_credit_limit_rejected_on_non_credit_card_register_and_update() {
    for &kind in AC_02_NON_CREDIT_KINDS {
        assert_ac_02_rejects_kind(kind).unwrap();
    }
}

#[test]
fn ac_03_currency_mismatch_rejected_for_opening_balance_and_credit_limit() {
    assert_ac_03_opening_balance_mismatch().unwrap();
    assert_ac_03_credit_limit_mismatch_on_register().unwrap();
    assert_ac_03_credit_limit_mismatch_on_update().unwrap();
}

#[test]
fn ac_04_register_for_another_owner_restricted_to_family_owner() {
    for &(role, perms) in AC_04_NON_OWNER_CALLERS {
        let caller = MemberId::new_v4();
        let other_owner = MemberId::new_v4();
        let params = base_credit_card_params(caller, other_owner, role, perms).unwrap();
        let err = PaymentAccount::register(params).err();
        assert_eq!(
            err,
            Some(DomainError::InsufficientRole { role }),
            "AC-04: non-owner {role:?} must not register account for another member"
        );
    }
    assert_ac_04_owner_can_register_for_other_member().unwrap();
}

#[test]
fn ac_05_update_details_updates_mutable_fields_preserves_immutable_and_emits_zero_events() {
    for spec in AC_05_AUTHORIZED_MUTATORS {
        assert_ac_05_update_succeeds(spec).unwrap();
    }
    assert_ac_05_clearing_optional_fields_succeeds().unwrap();
}

#[test]
fn ac_06_update_and_soft_delete_enforce_owner_or_family_owner_rbac() {
    for spec in AC_06_UNAUTHORIZED_MUTATORS {
        assert_ac_06_unauthorized_update_and_delete(spec).unwrap();
    }
    for spec in AC_05_AUTHORIZED_MUTATORS {
        assert_ac_06_authorized_soft_delete(spec).unwrap();
    }
}

#[test]
fn ac_07_soft_deleted_account_rejects_update_and_soft_delete() {
    assert_ac_07_rejects_mutations_after_soft_delete().unwrap();
    assert_ac_07_rejects_mutations_on_reconstituted_deleted().unwrap();
}

#[test]
fn ac_08_can_view_and_assert_can_view_enforce_visibility_matrix() {
    let owner_id = MemberId::new_v4();
    let other_id = MemberId::new_v4();
    let account = active_credit_card(owner_id).unwrap();

    for case in AC_08_VIEW_MATRIX {
        let caller_id = if case.caller.is_owner {
            owner_id
        } else {
            other_id
        };
        let can = account.can_view(caller_id, case.caller.role, case.caller.permissions);
        let asserted =
            account.assert_can_view(caller_id, case.caller.role, case.caller.permissions);
        assert_eq!(
            can, case.expected_allowed,
            "{}: can_view mismatch for is_owner={}, role={:?}, perms={:?}",
            case.id, case.caller.is_owner, case.caller.role, case.caller.permissions
        );
        assert_view_result(case, asserted);
    }
}

fn assert_view_result(case: &ViewCase, result: Result<(), DomainError>) {
    if case.expected_allowed {
        assert_eq!(
            result,
            Ok(()),
            "{}: assert_can_view should succeed",
            case.id
        );
    } else {
        assert_eq!(
            result,
            Err(DomainError::InsufficientRole {
                role: case.caller.role
            }),
            "{}: assert_can_view should fail with InsufficientRole",
            case.id
        );
    }
}

fn base_time() -> DateTime<Utc> {
    DateTime::UNIX_EPOCH + Duration::days(20_000)
}

fn usd() -> Result<CurrencyCode, DomainError> {
    Ok(CurrencyCode::try_new("USD")?)
}

fn eur() -> Result<CurrencyCode, DomainError> {
    Ok(CurrencyCode::try_new("EUR")?)
}

fn signed_money(cents: i64, currency: CurrencyCode) -> Result<SignedMoney, DomainError> {
    Ok(SignedMoney::new(Decimal::new(cents, 2), currency))
}

fn money(cents: i64, currency: CurrencyCode) -> Result<Money, DomainError> {
    Money::new(Decimal::new(cents, 2), currency)
}

fn base_credit_card_params(
    caller_member_id: MemberId,
    owner_member_id: MemberId,
    caller_role: Role,
    caller_permissions: &[Permission],
) -> Result<RegisterAccountParams, DomainError> {
    Ok(RegisterAccountParams {
        family_id: FamilyId::new_v4(),
        caller_member_id,
        caller_role,
        caller_permissions: caller_permissions.to_vec(),
        owner_member_id,
        name: AccountName::try_new("Sapphire Reserve")?,
        kind: AccountKind::CreditCard,
        currency: usd()?,
        opening_balance: signed_money(-25_000, usd()?)?,
        credit_limit: Some(money(500_000, usd()?)?),
        last_four: Some(LastFour::try_new("4242")?),
        bank_name: Some(BankName::try_new("Chase")?),
        color: Some(HexColor::try_new("#1A2B3C")?),
        included_in_budget: true,
    })
}

fn active_credit_card(owner_member_id: MemberId) -> Result<PaymentAccount, DomainError> {
    let params = base_credit_card_params(owner_member_id, owner_member_id, Role::Member, &[])?;
    let (account, _) = PaymentAccount::register_at(params, base_time())?;
    Ok(account)
}

fn assert_ac_01_credit_card_registration(
    role: Role,
    perms: &[Permission],
) -> Result<(), DomainError> {
    let member_id = MemberId::new_v4();
    let params = base_credit_card_params(member_id, member_id, role, perms)?;
    let family_id = params.family_id;
    let now = base_time();
    let (account, events) = PaymentAccount::register_at(params, now)?;

    assert_eq!(
        account.id().as_uuid().get_version_num(),
        4,
        "AC-01: UUID v4"
    );
    assert_eq!(account.family_id(), family_id, "AC-01");
    assert_eq!(account.owner_member_id(), member_id, "AC-01");
    assert_eq!(
        account.name(),
        &AccountName::try_new("Sapphire Reserve")?,
        "AC-01"
    );
    assert_eq!(account.kind(), AccountKind::CreditCard, "AC-01");
    assert_eq!(account.currency(), &usd()?, "AC-01");
    assert_eq!(
        account.opening_balance(),
        &signed_money(-25_000, usd()?)?,
        "AC-01"
    );
    assert_eq!(
        account.credit_limit(),
        Some(&money(500_000, usd()?)?),
        "AC-01"
    );
    assert_eq!(
        account.last_four(),
        Some(&LastFour::try_new("4242")?),
        "AC-01"
    );
    assert_eq!(
        account.bank_name(),
        Some(&BankName::try_new("Chase")?),
        "AC-01"
    );
    assert_eq!(
        account.color(),
        Some(&HexColor::try_new("#1A2B3C")?),
        "AC-01"
    );
    assert!(account.included_in_budget(), "AC-01");
    assert_eq!(account.created_at(), now, "AC-01");
    assert!(
        account.deleted_at().is_none() && !account.is_deleted(),
        "AC-01"
    );
    assert!(
        matches!(events.as_slice(), [DomainEvent::AccountRegistered { .. }]),
        "AC-01: expected [AccountRegistered], got {events:?}"
    );
    Ok(())
}

fn assert_register_all_kinds_succeeds() -> Result<(), DomainError> {
    let all_kinds = [
        AccountKind::CreditCard,
        AccountKind::DebitCard,
        AccountKind::Cash,
        AccountKind::BankAccount,
    ];
    for kind in all_kinds {
        let member_id = MemberId::new_v4();
        let mut params = base_credit_card_params(member_id, member_id, Role::Member, &[])?;
        params.kind = kind;
        params.credit_limit = None;
        let (account, events) = PaymentAccount::register(params)?;
        assert_eq!(account.id().as_uuid().get_version_num(), 4, "AC-01");
        assert_eq!(account.kind(), kind, "AC-01");
        assert!(account.credit_limit().is_none(), "AC-01");
        assert!(
            matches!(events.as_slice(), [DomainEvent::AccountRegistered { .. }]),
            "AC-01"
        );
    }
    Ok(())
}

fn assert_ac_02_rejects_kind(kind: AccountKind) -> Result<(), DomainError> {
    let member_id = MemberId::new_v4();
    let mut bad_reg = base_credit_card_params(member_id, member_id, Role::Member, &[])?;
    bad_reg.kind = kind;
    bad_reg.credit_limit = Some(money(100_000, usd()?)?);
    assert_eq!(
        PaymentAccount::register(bad_reg).err(),
        Some(DomainError::CreditLimitNotAllowed { kind }),
        "AC-02: register must reject credit_limit on {kind:?}"
    );

    let mut valid_reg = base_credit_card_params(member_id, member_id, Role::Member, &[])?;
    valid_reg.kind = kind;
    valid_reg.credit_limit = None;
    let (mut account, _) = PaymentAccount::register_at(valid_reg, base_time())?;
    let snapshot = account.clone();

    let bad_update = UpdateAccountParams {
        caller_member_id: member_id,
        caller_role: Role::Member,
        caller_permissions: vec![],
        name: AccountName::try_new("Renamed")?,
        credit_limit: Some(money(100_000, usd()?)?),
        last_four: None,
        bank_name: None,
        color: None,
        included_in_budget: true,
    };
    assert_eq!(
        account.update_details(bad_update),
        Err(DomainError::CreditLimitNotAllowed { kind }),
        "AC-02: update_details must reject credit_limit on {kind:?}"
    );
    assert_eq!(
        account, snapshot,
        "AC-02: rejected update must not mutate state"
    );
    Ok(())
}

fn assert_ac_03_opening_balance_mismatch() -> Result<(), DomainError> {
    let member_id = MemberId::new_v4();
    let expected = Some(DomainError::CurrencyMismatch {
        expected: usd()?,
        actual: eur()?,
    });

    let mut debit = base_credit_card_params(member_id, member_id, Role::Member, &[])?;
    debit.kind = AccountKind::DebitCard;
    debit.credit_limit = None;
    debit.opening_balance = signed_money(10_000, eur()?)?;
    assert_eq!(
        PaymentAccount::register(debit).err(),
        expected,
        "AC-03: DebitCard opening_balance currency mismatch"
    );

    let mut credit = base_credit_card_params(member_id, member_id, Role::Member, &[])?;
    credit.opening_balance = signed_money(-25_000, eur()?)?;
    assert_eq!(
        PaymentAccount::register(credit).err(),
        expected,
        "AC-03: CreditCard opening_balance currency mismatch"
    );
    Ok(())
}

fn assert_ac_03_credit_limit_mismatch_on_register() -> Result<(), DomainError> {
    let member_id = MemberId::new_v4();
    let mut params = base_credit_card_params(member_id, member_id, Role::Member, &[])?;
    params.credit_limit = Some(money(500_000, eur()?)?);
    assert_eq!(
        PaymentAccount::register(params).err(),
        Some(DomainError::CurrencyMismatch {
            expected: usd()?,
            actual: eur()?,
        }),
        "AC-03: credit_limit currency mismatch on register"
    );
    Ok(())
}

fn assert_ac_03_credit_limit_mismatch_on_update() -> Result<(), DomainError> {
    let owner_id = MemberId::new_v4();
    let mut account = active_credit_card(owner_id)?;
    let before = account.clone();
    let bad_update = UpdateAccountParams {
        caller_member_id: owner_id,
        caller_role: Role::Member,
        caller_permissions: vec![],
        name: AccountName::try_new("Updated Card")?,
        credit_limit: Some(money(500_000, eur()?)?),
        last_four: None,
        bank_name: None,
        color: None,
        included_in_budget: true,
    };
    assert_eq!(
        account.update_details(bad_update),
        Err(DomainError::CurrencyMismatch {
            expected: usd()?,
            actual: eur()?,
        }),
        "AC-03: credit_limit currency mismatch on update"
    );
    assert_eq!(
        account, before,
        "AC-03: rejected update must not mutate state"
    );
    Ok(())
}

fn assert_ac_04_owner_can_register_for_other_member() -> Result<(), DomainError> {
    let family_owner_id = MemberId::new_v4();
    let target_owner_id = MemberId::new_v4();
    let params = base_credit_card_params(family_owner_id, target_owner_id, Role::Owner, &[])?;
    let (account, events) = PaymentAccount::register_at(params, base_time())?;
    assert_eq!(account.owner_member_id(), target_owner_id, "AC-04");
    assert!(
        matches!(events.as_slice(), [DomainEvent::AccountRegistered { .. }]),
        "AC-04"
    );
    Ok(())
}

fn assert_ac_05_update_succeeds(spec: &CallerSpec) -> Result<(), DomainError> {
    let owner_id = MemberId::new_v4();
    let caller_id = if spec.is_owner {
        owner_id
    } else {
        MemberId::new_v4()
    };
    let mut account = active_credit_card(owner_id)?;
    let before = account.clone();

    let new_name = AccountName::try_new("Amex Platinum")?;
    let new_limit = money(1_200_000, usd()?)?;
    let new_last_four = LastFour::try_new("9999")?;
    let new_bank = BankName::try_new("American Express")?;
    let new_color = HexColor::try_new("#FF00AA")?;
    let events = account.update_details(UpdateAccountParams {
        caller_member_id: caller_id,
        caller_role: spec.role,
        caller_permissions: spec.permissions.to_vec(),
        name: new_name.clone(),
        credit_limit: Some(new_limit.clone()),
        last_four: Some(new_last_four.clone()),
        bank_name: Some(new_bank.clone()),
        color: Some(new_color.clone()),
        included_in_budget: false,
    })?;

    assert!(
        events.is_empty(),
        "AC-05: update_details must emit 0 events"
    );
    assert_eq!(account.name(), &new_name, "AC-05");
    assert_eq!(account.credit_limit(), Some(&new_limit), "AC-05");
    assert_eq!(account.last_four(), Some(&new_last_four), "AC-05");
    assert_eq!(account.bank_name(), Some(&new_bank), "AC-05");
    assert_eq!(account.color(), Some(&new_color), "AC-05");
    assert!(!account.included_in_budget(), "AC-05");
    assert_immutable_fields_preserved(&before, &account);
    Ok(())
}

fn assert_ac_05_clearing_optional_fields_succeeds() -> Result<(), DomainError> {
    let owner_id = MemberId::new_v4();
    let mut account = active_credit_card(owner_id)?;
    let before = account.clone();
    let events = account.update_details(UpdateAccountParams {
        caller_member_id: owner_id,
        caller_role: Role::Member,
        caller_permissions: vec![],
        name: AccountName::try_new("Minimal Card")?,
        credit_limit: None,
        last_four: None,
        bank_name: None,
        color: None,
        included_in_budget: false,
    })?;
    assert!(events.is_empty(), "AC-05");
    assert!(account.credit_limit().is_none(), "AC-05");
    assert!(account.last_four().is_none(), "AC-05");
    assert!(account.bank_name().is_none(), "AC-05");
    assert!(account.color().is_none(), "AC-05");
    assert_immutable_fields_preserved(&before, &account);
    Ok(())
}

fn assert_immutable_fields_preserved(before: &PaymentAccount, after: &PaymentAccount) {
    assert_eq!(after.id(), before.id(), "AC-05: id immutable");
    assert_eq!(
        after.family_id(),
        before.family_id(),
        "AC-05: family_id immutable"
    );
    assert_eq!(
        after.owner_member_id(),
        before.owner_member_id(),
        "AC-05: owner_member_id immutable"
    );
    assert_eq!(after.kind(), before.kind(), "AC-05: kind immutable");
    assert_eq!(
        after.currency(),
        before.currency(),
        "AC-05: currency immutable"
    );
    assert_eq!(
        after.opening_balance(),
        before.opening_balance(),
        "AC-05: opening_balance immutable"
    );
    assert_eq!(
        after.created_at(),
        before.created_at(),
        "AC-05: created_at immutable"
    );
    assert_eq!(
        after.deleted_at(),
        before.deleted_at(),
        "AC-05: deleted_at immutable"
    );
}

fn assert_ac_06_unauthorized_update_and_delete(spec: &CallerSpec) -> Result<(), DomainError> {
    let owner_id = MemberId::new_v4();
    let caller_id = if spec.is_owner {
        owner_id
    } else {
        MemberId::new_v4()
    };
    let mut account = active_credit_card(owner_id)?;
    let before = account.clone();

    let update_res = account.update_details(UpdateAccountParams {
        caller_member_id: caller_id,
        caller_role: spec.role,
        caller_permissions: spec.permissions.to_vec(),
        name: AccountName::try_new("Unauthorized Edit")?,
        credit_limit: None,
        last_four: None,
        bank_name: None,
        color: None,
        included_in_budget: false,
    });
    assert_eq!(
        update_res,
        Err(DomainError::InsufficientRole { role: spec.role }),
        "AC-06: unauthorized update_details"
    );
    assert_eq!(
        account, before,
        "AC-06: rejected update must not mutate state"
    );

    let del_res = account.soft_delete(caller_id, spec.role, spec.permissions);
    assert_eq!(
        del_res,
        Err(DomainError::InsufficientRole { role: spec.role }),
        "AC-06: unauthorized soft_delete"
    );
    assert!(
        !account.is_deleted() && account.deleted_at().is_none(),
        "AC-06"
    );
    Ok(())
}

fn assert_ac_06_authorized_soft_delete(spec: &CallerSpec) -> Result<(), DomainError> {
    let owner_id = MemberId::new_v4();
    let caller_id = if spec.is_owner {
        owner_id
    } else {
        MemberId::new_v4()
    };
    let mut account_at = active_credit_card(owner_id)?;
    let deleted_ts = base_time() + Duration::hours(2);
    let events_at =
        account_at.soft_delete_at(caller_id, spec.role, spec.permissions, deleted_ts)?;
    assert!(
        events_at.is_empty(),
        "AC-06: soft_delete_at must emit 0 events"
    );
    assert!(account_at.is_deleted(), "AC-06");
    assert_eq!(account_at.deleted_at(), Some(deleted_ts), "AC-06");

    let mut account_now = active_credit_card(owner_id)?;
    let events_now = account_now.soft_delete(caller_id, spec.role, spec.permissions)?;
    assert!(
        events_now.is_empty(),
        "AC-06: soft_delete must emit 0 events"
    );
    assert!(
        account_now.is_deleted() && account_now.deleted_at().is_some(),
        "AC-06"
    );
    Ok(())
}

fn assert_ac_07_rejects_mutations_after_soft_delete() -> Result<(), DomainError> {
    let owner_id = MemberId::new_v4();
    let family_owner_id = MemberId::new_v4();
    let deleted_ts = base_time() + Duration::hours(1);
    let mut account = active_credit_card(owner_id)?;
    account.soft_delete_at(owner_id, Role::Member, &[], deleted_ts)?;
    assert_deleted_account_rejects_all(&mut account, owner_id, family_owner_id, deleted_ts)
}

fn assert_ac_07_rejects_mutations_on_reconstituted_deleted() -> Result<(), DomainError> {
    let owner_id = MemberId::new_v4();
    let family_owner_id = MemberId::new_v4();
    let deleted_ts = base_time() + Duration::hours(4);
    let mut account = PaymentAccount::reconstitute(PaymentAccountParams {
        id: AccountId::new_v4(),
        family_id: FamilyId::new_v4(),
        owner_member_id: owner_id,
        name: AccountName::try_new("Closed Account")?,
        kind: AccountKind::CreditCard,
        currency: usd()?,
        opening_balance: signed_money(0, usd()?)?,
        credit_limit: Some(money(100_000, usd()?)?),
        last_four: None,
        bank_name: None,
        color: None,
        included_in_budget: true,
        created_at: base_time(),
        deleted_at: Some(deleted_ts),
    });
    assert_deleted_account_rejects_all(&mut account, owner_id, family_owner_id, deleted_ts)
}

fn assert_deleted_account_rejects_all(
    account: &mut PaymentAccount,
    owner_id: MemberId,
    family_owner_id: MemberId,
    deleted_ts: DateTime<Utc>,
) -> Result<(), DomainError> {
    let expected = Err(DomainError::AccountDeleted {
        account_id: account.id(),
    });
    assert_eq!(
        attempt_minimal_update(account, owner_id, Role::Member),
        expected,
        "AC-07: owner update on deleted account"
    );
    assert_eq!(
        attempt_minimal_update(account, family_owner_id, Role::Owner),
        expected,
        "AC-07: family owner update on deleted account"
    );
    assert_eq!(
        account.soft_delete(owner_id, Role::Member, &[]),
        expected,
        "AC-07: owner soft_delete on deleted account"
    );
    assert_eq!(
        account.soft_delete_at(
            family_owner_id,
            Role::Owner,
            &[],
            deleted_ts + Duration::minutes(5)
        ),
        expected,
        "AC-07: family owner soft_delete_at on deleted account"
    );
    assert_eq!(
        account.deleted_at(),
        Some(deleted_ts),
        "AC-07: deleted_at unchanged"
    );
    Ok(())
}

fn attempt_minimal_update(
    account: &mut PaymentAccount,
    caller_member_id: MemberId,
    caller_role: Role,
) -> Result<Vec<DomainEvent>, DomainError> {
    account.update_details(UpdateAccountParams {
        caller_member_id,
        caller_role,
        caller_permissions: vec![],
        name: AccountName::try_new("Should Fail")?,
        credit_limit: None,
        last_four: None,
        bank_name: None,
        color: None,
        included_in_budget: false,
    })
}
