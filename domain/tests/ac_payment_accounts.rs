//! Blind spec-backed conformance tests for `backend/specs/domain/payment-accounts.md`
//! (`AC-01`..`AC-12`, `AC-15`..`AC-21`).

use chrono::{DateTime, Duration, Utc};
use rust_decimal::Decimal;

use domain::entities::{
    AccountBalanceSnapshot, AccountBalanceSnapshotParams, PaymentAccount, PaymentAccountParams,
    RegisterAccountParams, UpdateAccountParams, WATERMARK_LAG, compute_snapshots_forward,
    derive_current_balance,
};
use domain::errors::DomainError;
use domain::events::DomainEvent;
use domain::ports::LedgerMovement;
use domain::value_objects::{
    AccountId, AccountKind, AccountName, BankName, CurrencyCode, FamilyId, HexColor, LastFour,
    MemberId, Money, Permission, PositiveMoney, Role, SignedMoney, SnapshotId, YearMonth,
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

#[test]
fn ac_09_derive_current_balance_applies_all_same_currency_movement_kinds() {
    assert_ac_09_spec_case().unwrap();
    assert_ac_09_negative_balance_and_inbound_transfer().unwrap();
    assert_ac_09_empty_and_unrelated_movements().unwrap();
}

#[test]
fn ac_10_derive_current_balance_handles_cross_currency_transfer_legs() {
    assert_ac_10_cross_currency_transfer().unwrap();
}

#[test]
fn ac_11_derive_current_balance_cancels_amended_cross_currency_transfer_without_mismatch() {
    assert_ac_11_amended_cross_currency_transfer().unwrap();
}

#[test]
fn ac_12_derive_current_balance_anchors_on_snapshot_and_ignores_prior_or_cutoff_movements() {
    assert_ac_12_snapshot_cutoff_and_post_snapshot_delta().unwrap();
}

#[test]
fn ac_15_derive_current_balance_applies_backdated_amendment_via_formula_b() {
    assert_ac_15_backdated_amendment_via_formula_b().unwrap();
}

#[test]
fn ac_16_derive_current_balance_subtracts_folded_movement_deleted_after_as_of() {
    assert_ac_16_folded_movement_deleted_after_as_of().unwrap();
}

#[test]
fn ac_17_derive_current_balance_ignores_deleted_rows_not_folded_at_as_of() {
    assert_ac_17_deleted_rows_not_folded_at_as_of().unwrap();
}

#[test]
fn ac_18_compute_snapshots_forward_rebuilds_from_full_ledger_visible_at_as_of() {
    assert_ac_18_forward_rebuild_visibility().unwrap();
}

#[test]
fn ac_19_compute_snapshots_forward_rejects_unclosed_month_within_watermark_lag() {
    assert_ac_19_watermark_lag_boundary().unwrap();
}

#[test]
fn ac_20_compute_snapshots_forward_is_deterministic_and_idempotent_across_movement_order() {
    assert_ac_20_deterministic_and_idempotent().unwrap();
}

#[test]
fn ac_21_derive_current_balance_applies_backdated_cross_currency_transfer_in_native_currencies() {
    assert_ac_21_backdated_cross_currency_transfer().unwrap();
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

fn mdl() -> Result<CurrencyCode, DomainError> {
    Ok(CurrencyCode::try_new("MDL")?)
}

fn pos_money(cents: i64, currency: CurrencyCode) -> Result<PositiveMoney, DomainError> {
    PositiveMoney::new(Decimal::new(cents, 2), currency)
}

fn utc_rfc3339(ts: &str) -> Result<DateTime<Utc>, DomainError> {
    DateTime::parse_from_rfc3339(ts)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| DomainError::InvariantViolation {
            message: e.to_string(),
        })
}

fn account_with_opening(
    family_id: FamilyId,
    currency: CurrencyCode,
    opening_cents: i64,
    kind: AccountKind,
) -> Result<PaymentAccount, DomainError> {
    let owner_id = MemberId::new_v4();
    let params = RegisterAccountParams {
        family_id,
        caller_member_id: owner_id,
        caller_role: Role::Member,
        caller_permissions: vec![],
        owner_member_id: owner_id,
        name: AccountName::try_new("Primary Account")?,
        kind,
        currency: currency.clone(),
        opening_balance: signed_money(opening_cents, currency)?,
        credit_limit: None,
        last_four: None,
        bank_name: None,
        color: None,
        included_in_budget: true,
    };
    let (account, _) = PaymentAccount::register_at(params, base_time())?;
    Ok(account)
}

fn inflow(
    ts: &str,
    dst: AccountId,
    cents: i64,
    currency: CurrencyCode,
) -> Result<LedgerMovement, DomainError> {
    let occurred_at = utc_rfc3339(ts)?;
    Ok(LedgerMovement {
        occurred_at,
        created_at: occurred_at,
        deleted_at: None,
        source_account_id: None,
        destination_account_id: Some(dst),
        amount: pos_money(cents, currency)?,
        destination_amount: None,
    })
}

fn outflow(
    ts: &str,
    src: AccountId,
    cents: i64,
    currency: CurrencyCode,
) -> Result<LedgerMovement, DomainError> {
    let occurred_at = utc_rfc3339(ts)?;
    Ok(LedgerMovement {
        occurred_at,
        created_at: occurred_at,
        deleted_at: None,
        source_account_id: Some(src),
        destination_account_id: None,
        amount: pos_money(cents, currency)?,
        destination_amount: None,
    })
}

fn same_ccy_transfer(
    ts: &str,
    src: AccountId,
    dst: AccountId,
    cents: i64,
    currency: CurrencyCode,
) -> Result<LedgerMovement, DomainError> {
    let occurred_at = utc_rfc3339(ts)?;
    Ok(LedgerMovement {
        occurred_at,
        created_at: occurred_at,
        deleted_at: None,
        source_account_id: Some(src),
        destination_account_id: Some(dst),
        amount: pos_money(cents, currency)?,
        destination_amount: None,
    })
}

fn fx_transfer(
    ts: &str,
    src: AccountId,
    dst: AccountId,
    src_amount: PositiveMoney,
    dst_amount: PositiveMoney,
) -> Result<LedgerMovement, DomainError> {
    let occurred_at = utc_rfc3339(ts)?;
    Ok(LedgerMovement {
        occurred_at,
        created_at: occurred_at,
        deleted_at: None,
        source_account_id: Some(src),
        destination_account_id: Some(dst),
        amount: src_amount,
        destination_amount: Some(dst_amount),
    })
}

fn snapshot_for(
    account: &PaymentAccount,
    ym: &str,
    closing_cents: i64,
    as_of: DateTime<Utc>,
    computed_at: DateTime<Utc>,
) -> Result<AccountBalanceSnapshot, DomainError> {
    Ok(AccountBalanceSnapshot::reconstitute(
        AccountBalanceSnapshotParams {
            id: SnapshotId::now_v7(),
            account_id: account.id(),
            family_id: account.family_id(),
            year_month: YearMonth::try_new(ym)?,
            closing_balance: signed_money(closing_cents, account.currency().clone())?,
            as_of,
            computed_at,
        },
    ))
}

fn assert_ac_09_spec_case() -> Result<(), DomainError> {
    let account = account_with_opening(
        FamilyId::new_v4(),
        usd()?,
        100_000,
        AccountKind::BankAccount,
    )?;
    let id = account.id();
    let movements = vec![
        inflow("2026-10-02T09:00:00Z", id, 50_000, usd()?)?,
        outflow("2026-10-03T10:00:00Z", id, 12_025, usd()?)?,
        outflow("2026-10-04T11:00:00Z", id, 20_000, usd()?)?,
        same_ccy_transfer(
            "2026-10-05T12:00:00Z",
            id,
            AccountId::new_v4(),
            10_000,
            usd()?,
        )?,
        same_ccy_transfer(
            "2026-10-06T13:00:00Z",
            id,
            AccountId::new_v4(),
            5_000,
            usd()?,
        )?,
    ];

    let balance = derive_current_balance(&account, None, &movements)?;
    assert_eq!(balance, signed_money(102_975, usd()?)?, "AC-09");
    Ok(())
}

fn assert_ac_09_negative_balance_and_inbound_transfer() -> Result<(), DomainError> {
    let card = account_with_opening(FamilyId::new_v4(), usd()?, -25_000, AccountKind::CreditCard)?;
    let id = card.id();
    let movements = vec![
        outflow("2026-10-10T10:00:00Z", id, 12_550, usd()?)?,
        same_ccy_transfer(
            "2026-10-12T10:00:00Z",
            AccountId::new_v4(),
            id,
            7_550,
            usd()?,
        )?,
    ];

    let balance = derive_current_balance(&card, None, &movements)?;
    assert_eq!(
        balance,
        signed_money(-30_000, usd()?)?,
        "AC-09: negative credit card balance with inbound transfer"
    );
    Ok(())
}

fn assert_ac_09_empty_and_unrelated_movements() -> Result<(), DomainError> {
    let account = account_with_opening(FamilyId::new_v4(), usd()?, 10_000, AccountKind::DebitCard)?;
    let unrelated = vec![same_ccy_transfer(
        "2026-10-08T10:00:00Z",
        AccountId::new_v4(),
        AccountId::new_v4(),
        99_900,
        usd()?,
    )?];

    assert_eq!(
        derive_current_balance(&account, None, &[])?,
        signed_money(10_000, usd()?)?,
        "AC-09: empty movements return opening balance"
    );
    assert_eq!(
        derive_current_balance(&account, None, &unrelated)?,
        signed_money(10_000, usd()?)?,
        "AC-09: movements for other accounts do not affect balance"
    );
    Ok(())
}

fn assert_ac_10_cross_currency_transfer() -> Result<(), DomainError> {
    let family_id = FamilyId::new_v4();
    let acct_a = account_with_opening(family_id, mdl()?, 500_000, AccountKind::BankAccount)?;
    let acct_b = account_with_opening(family_id, eur()?, 0, AccountKind::BankAccount)?;
    let movements = vec![fx_transfer(
        "2026-10-15T12:00:00Z",
        acct_a.id(),
        acct_b.id(),
        pos_money(195_000, mdl()?)?,
        pos_money(10_000, eur()?)?,
    )?];

    assert_eq!(
        derive_current_balance(&acct_a, None, &movements)?,
        signed_money(305_000, mdl()?)?,
        "AC-10: source A"
    );
    assert_eq!(
        derive_current_balance(&acct_b, None, &movements)?,
        signed_money(10_000, eur()?)?,
        "AC-10: destination B"
    );
    Ok(())
}

fn assert_ac_11_amended_cross_currency_transfer() -> Result<(), DomainError> {
    let family_id = FamilyId::new_v4();
    let acct_a = account_with_opening(family_id, mdl()?, 500_000, AccountKind::BankAccount)?;
    let acct_b = account_with_opening(family_id, eur()?, 0, AccountKind::BankAccount)?;
    let [original, reversal, corrected] = ac_11_fx_amendment_legs(acct_a.id(), acct_b.id())?;

    let cancelled = [original.clone(), reversal.clone()];
    assert_eq!(
        derive_current_balance(&acct_a, None, &cancelled)?,
        signed_money(500_000, mdl()?)?,
        "AC-11: original + reversal cancel on A"
    );
    assert_eq!(
        derive_current_balance(&acct_b, None, &cancelled)?,
        signed_money(0, eur()?)?,
        "AC-11: original + reversal cancel on B"
    );

    let all = [original, reversal, corrected];
    assert_eq!(
        derive_current_balance(&acct_a, None, &all)?,
        signed_money(304_000, mdl()?)?,
        "AC-11: A after amended cross-currency transfer"
    );
    assert_eq!(
        derive_current_balance(&acct_b, None, &all)?,
        signed_money(10_000, eur()?)?,
        "AC-11: B after amended cross-currency transfer"
    );
    Ok(())
}

fn ac_11_fx_amendment_legs(
    acct_a: AccountId,
    acct_b: AccountId,
) -> Result<[LedgerMovement; 3], DomainError> {
    let original = fx_transfer(
        "2026-10-15T12:00:00Z",
        acct_a,
        acct_b,
        pos_money(195_000, mdl()?)?,
        pos_money(10_000, eur()?)?,
    )?;
    let reversal = fx_transfer(
        "2026-10-16T09:00:00Z",
        acct_b,
        acct_a,
        pos_money(10_000, eur()?)?,
        pos_money(195_000, mdl()?)?,
    )?;
    let corrected = fx_transfer(
        "2026-10-16T09:00:01Z",
        acct_a,
        acct_b,
        pos_money(196_000, mdl()?)?,
        pos_money(10_000, eur()?)?,
    )?;
    Ok([original, reversal, corrected])
}

fn assert_ac_12_snapshot_cutoff_and_post_snapshot_delta() -> Result<(), DomainError> {
    let account =
        account_with_opening(FamilyId::new_v4(), usd()?, 50_000, AccountKind::BankAccount)?;
    let snap = snapshot_for(
        &account,
        "2026-10",
        80_000,
        utc_rfc3339("2026-11-01T00:04:00Z")?,
        utc_rfc3339("2026-11-01T00:10:00Z")?,
    )?;
    let id = account.id();
    let movements = vec![
        outflow("2026-10-31T23:59:59Z", id, 5_000, usd()?)?,
        outflow("2026-10-31T23:59:59.999999Z", id, 2_500, usd()?)?,
        inflow("2026-11-01T00:00:00Z", id, 12_500, usd()?)?,
    ];

    let balance = derive_current_balance(&account, Some(&snap), &movements)?;
    assert_eq!(
        balance,
        signed_money(92_500, usd()?)?,
        "AC-12: snapshot anchors balance and ignores movements <= 2026-10-31T23:59:59.999999Z with created_at <= as_of"
    );
    Ok(())
}

fn movement_with_lifecycle(
    occurred: &str,
    created: &str,
    deleted: Option<&str>,
    src: Option<AccountId>,
    dst: Option<AccountId>,
    cents: i64,
    currency: CurrencyCode,
) -> Result<LedgerMovement, DomainError> {
    Ok(LedgerMovement {
        occurred_at: utc_rfc3339(occurred)?,
        created_at: utc_rfc3339(created)?,
        deleted_at: deleted.map(utc_rfc3339).transpose()?,
        source_account_id: src,
        destination_account_id: dst,
        amount: pos_money(cents, currency)?,
        destination_amount: None,
    })
}

fn assert_ac_15_backdated_amendment_via_formula_b() -> Result<(), DomainError> {
    let account =
        account_with_opening(FamilyId::new_v4(), usd()?, 50_000, AccountKind::BankAccount)?;
    let snap = snapshot_for(
        &account,
        "2026-10",
        80_000,
        utc_rfc3339("2026-11-01T00:04:00Z")?,
        utc_rfc3339("2026-11-01T00:10:00Z")?,
    )?;
    let snap_before = snap.clone();
    let id = account.id();
    let original = movement_with_lifecycle(
        "2026-10-15T12:00:00Z",
        "2026-10-15T12:00:00Z",
        None,
        Some(id),
        None,
        10_000,
        usd()?,
    )?;
    let reversal = movement_with_lifecycle(
        "2026-10-15T12:00:00Z",
        "2026-11-05T10:00:00Z",
        None,
        None,
        Some(id),
        10_000,
        usd()?,
    )?;
    let corrected = movement_with_lifecycle(
        "2026-10-15T12:00:00Z",
        "2026-11-05T10:00:00Z",
        None,
        Some(id),
        None,
        6_000,
        usd()?,
    )?;

    let balance = derive_current_balance(&account, Some(&snap), &[original, reversal, corrected])?;
    assert_eq!(
        balance,
        signed_money(84_000, usd()?)?,
        "AC-15: backdated Reversal + Corrected fold via formula (b)"
    );
    assert_eq!(snap, snap_before, "AC-15: snapshot is not mutated");
    Ok(())
}

fn assert_ac_16_folded_movement_deleted_after_as_of() -> Result<(), DomainError> {
    let account =
        account_with_opening(FamilyId::new_v4(), usd()?, 50_000, AccountKind::BankAccount)?;
    let snap = snapshot_for(
        &account,
        "2026-10",
        80_000,
        utc_rfc3339("2026-11-01T00:04:00Z")?,
        utc_rfc3339("2026-11-01T00:10:00Z")?,
    )?;
    let deleted_income = movement_with_lifecycle(
        "2026-10-10T10:00:00Z",
        "2026-10-10T10:00:00Z",
        Some("2026-11-07T09:00:00Z"),
        None,
        Some(account.id()),
        5_000,
        usd()?,
    )?;
    let balance = derive_current_balance(&account, Some(&snap), &[deleted_income])?;
    assert_eq!(
        balance,
        signed_money(75_000, usd()?)?,
        "AC-16: folded income deleted after as_of is subtracted by formula (c)"
    );
    Ok(())
}

fn assert_ac_17_deleted_rows_not_folded_at_as_of() -> Result<(), DomainError> {
    let account =
        account_with_opening(FamilyId::new_v4(), usd()?, 50_000, AccountKind::BankAccount)?;
    let snap = snapshot_for(
        &account,
        "2026-10",
        80_000,
        utc_rfc3339("2026-11-01T00:04:00Z")?,
        utc_rfc3339("2026-11-01T00:10:00Z")?,
    )?;
    let id = account.id();
    let movements = vec![
        movement_with_lifecycle(
            "2026-10-20T10:00:00Z",
            "2026-10-20T10:00:00Z",
            Some("2026-10-25T10:00:00Z"),
            Some(id),
            None,
            3_000,
            usd()?,
        )?,
        movement_with_lifecycle(
            "2026-10-22T10:00:00Z",
            "2026-11-02T10:00:00Z",
            Some("2026-11-03T10:00:00Z"),
            Some(id),
            None,
            2_000,
            usd()?,
        )?,
        movement_with_lifecycle(
            "2026-11-15T10:00:00Z",
            "2026-11-15T10:00:00Z",
            Some("2026-11-20T10:00:00Z"),
            None,
            Some(id),
            1_000,
            usd()?,
        )?,
    ];
    let balance = derive_current_balance(&account, Some(&snap), &movements)?;
    assert_eq!(
        balance,
        signed_money(80_000, usd()?)?,
        "AC-17: none of the three deleted rows contributes"
    );
    Ok(())
}

fn ac_18_fixture() -> Result<(PaymentAccount, Vec<LedgerMovement>), DomainError> {
    let account = account_with_opening(
        FamilyId::new_v4(),
        eur()?,
        -10_000,
        AccountKind::BankAccount,
    )?;
    let id = account.id();
    let movements = vec![
        movement_with_lifecycle(
            "2026-10-05T12:00:00Z",
            "2026-10-05T12:00:00Z",
            None,
            Some(id),
            None,
            5_000,
            eur()?,
        )?,
        movement_with_lifecycle(
            "2026-11-10T12:00:00Z",
            "2026-11-10T12:00:00Z",
            None,
            None,
            Some(id),
            2_000,
            eur()?,
        )?,
        movement_with_lifecycle(
            "2026-11-11T12:00:00Z",
            "2026-11-11T12:00:00Z",
            Some("2026-11-12T12:00:00Z"),
            Some(id),
            None,
            500,
            eur()?,
        )?,
        movement_with_lifecycle(
            "2026-11-12T12:00:00Z",
            "2026-11-12T12:00:00Z",
            Some("2026-12-01T00:30:00Z"),
            Some(id),
            None,
            700,
            eur()?,
        )?,
        movement_with_lifecycle(
            "2026-10-20T12:00:00Z",
            "2026-12-01T00:20:00Z",
            None,
            Some(id),
            None,
            300,
            eur()?,
        )?,
        movement_with_lifecycle(
            "2026-12-01T00:00:00Z",
            "2026-12-01T00:00:00Z",
            None,
            None,
            Some(id),
            30_000,
            eur()?,
        )?,
    ];
    Ok((account, movements))
}

fn assert_ac_18_forward_rebuild_visibility() -> Result<(), DomainError> {
    let (account, movements) = ac_18_fixture()?;
    let oct = YearMonth::try_new("2026-10")?;
    let nov = YearMonth::try_new("2026-11")?;
    let as_of = utc_rfc3339("2026-12-01T00:04:00Z")?;
    let now = utc_rfc3339("2026-12-01T00:10:00Z")?;

    let (snaps, events) = compute_snapshots_forward(&account, oct, nov, &movements, as_of, now)?;
    assert_eq!(snaps.len(), 2, "AC-18");
    assert_eq!(snaps[0].year_month(), oct, "AC-18");
    assert_eq!(
        snaps[0].closing_balance(),
        &signed_money(-15_000, eur()?)?,
        "AC-18"
    );
    assert_eq!(snaps[0].as_of(), as_of, "AC-18");
    assert_eq!(snaps[1].year_month(), nov, "AC-18");
    assert_eq!(
        snaps[1].closing_balance(),
        &signed_money(-13_700, eur()?)?,
        "AC-18"
    );
    assert_eq!(snaps[1].as_of(), as_of, "AC-18");

    assert_eq!(
        events,
        vec![snaps[0].snapshotted_event(), snaps[1].snapshotted_event()],
        "AC-18: emits one AccountBalanceSnapshotted per month with snapshot_id and as_of"
    );
    assert!(
        matches!(
            &events[0],
            DomainEvent::AccountBalanceSnapshotted { snapshot_id, as_of: ev_as_of, .. }
                if *snapshot_id == snaps[0].id() && *ev_as_of == as_of
        ),
        "AC-18"
    );
    Ok(())
}

fn assert_ac_19_watermark_lag_boundary() -> Result<(), DomainError> {
    assert_eq!(WATERMARK_LAG, Duration::minutes(6), "AC-19");
    let account = account_with_opening(FamilyId::new_v4(), usd()?, 0, AccountKind::BankAccount)?;
    let nov = YearMonth::try_new("2026-11")?;
    let as_of = utc_rfc3339("2026-12-01T00:00:00Z")?;

    let too_early = utc_rfc3339("2026-12-01T00:05:00Z")?;
    assert_eq!(
        compute_snapshots_forward(&account, nov, nov, &[], as_of, too_early),
        Err(DomainError::MonthNotClosed { year_month: nov }),
        "AC-19: inside WATERMARK_LAG must return MonthNotClosed"
    );

    let at_boundary = utc_rfc3339("2026-12-01T00:05:59.999999Z")?;
    assert_eq!(
        compute_snapshots_forward(&account, nov, nov, &[], as_of, at_boundary),
        Err(DomainError::MonthNotClosed { year_month: nov }),
        "AC-19: exact EOM + WATERMARK_LAG must return MonthNotClosed"
    );

    let closed_now = utc_rfc3339("2026-12-01T00:06:00Z")?;
    let (snaps, _) = compute_snapshots_forward(&account, nov, nov, &[], as_of, closed_now)?;
    assert_eq!(snaps.len(), 1, "AC-19: after lag succeeds");
    Ok(())
}

fn assert_ac_20_deterministic_and_idempotent() -> Result<(), DomainError> {
    let (account, movements) = ac_18_fixture()?;
    let mut reversed = movements.clone();
    reversed.reverse();
    let oct = YearMonth::try_new("2026-10")?;
    let nov = YearMonth::try_new("2026-11")?;
    let as_of = utc_rfc3339("2026-12-01T00:04:00Z")?;
    let now = utc_rfc3339("2026-12-01T00:10:00Z")?;

    let (first, _) = compute_snapshots_forward(&account, oct, nov, &movements, as_of, now)?;
    let (second, _) = compute_snapshots_forward(&account, oct, nov, &reversed, as_of, now)?;
    assert_eq!(first.len(), 2, "AC-20");
    assert_eq!(second.len(), 2, "AC-20");
    for (a, b) in first.iter().zip(second.iter()) {
        assert_eq!(a.year_month(), b.year_month(), "AC-20");
        assert_eq!(a.closing_balance(), b.closing_balance(), "AC-20");
        assert_eq!(a.as_of(), b.as_of(), "AC-20");
    }
    Ok(())
}

fn assert_ac_21_backdated_cross_currency_transfer() -> Result<(), DomainError> {
    let family_id = FamilyId::new_v4();
    let acct_a = account_with_opening(family_id, mdl()?, 500_000, AccountKind::BankAccount)?;
    let acct_b = account_with_opening(family_id, eur()?, 0, AccountKind::BankAccount)?;
    let as_of = utc_rfc3339("2026-11-01T00:04:00Z")?;
    let computed_at = utc_rfc3339("2026-11-01T00:10:00Z")?;
    let snap_a = snapshot_for(&acct_a, "2026-10", 500_000, as_of, computed_at)?;
    let snap_b = snapshot_for(&acct_b, "2026-10", 0, as_of, computed_at)?;

    let backdated_fx = LedgerMovement {
        occurred_at: utc_rfc3339("2026-10-20T12:00:00Z")?,
        created_at: utc_rfc3339("2026-11-03T09:00:00Z")?,
        deleted_at: None,
        source_account_id: Some(acct_a.id()),
        destination_account_id: Some(acct_b.id()),
        amount: pos_money(195_000, mdl()?)?,
        destination_amount: Some(pos_money(10_000, eur()?)?),
    };

    assert_eq!(
        derive_current_balance(&acct_a, Some(&snap_a), std::slice::from_ref(&backdated_fx))?,
        signed_money(305_000, mdl()?)?,
        "AC-21: A decreases by 1950.00 MDL"
    );
    assert_eq!(
        derive_current_balance(&acct_b, Some(&snap_b), &[backdated_fx])?,
        signed_money(10_000, eur()?)?,
        "AC-21: B increases by 100.00 EUR"
    );
    Ok(())
}
