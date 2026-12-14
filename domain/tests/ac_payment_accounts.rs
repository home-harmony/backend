//! Blind spec-backed conformance tests for `backend/specs/domain/payment-accounts.md`
//! (`AC-01`..`AC-12`, `AC-15`..`AC-21`; `AC-13`/`AC-14` are `Deprecated`).

use chrono::{DateTime, Duration, Utc};
use rust_decimal::Decimal;

use domain::accounts::{
    AccountBalanceSnapshot, AccountBalanceSnapshotParams, AccountKind, AccountName, AccountsError,
    AccountsEvent, BankName, LastFour, LedgerMovement, PaymentAccount, PaymentAccountParams,
    RegisterAccountParams, UpdateAccountParams, compute_snapshots_forward, derive_current_balance,
};
use domain::errors::DomainError;
use domain::events::DomainEvent;
use domain::shared_kernel::{
    AccountId, CurrencyCode, FamilyActor, FamilyId, GuestPermission, HexColor, MemberId,
    PositiveMoney, Role, SignedMoney, SnapshotId, YearMonth,
};

struct CallerSpec {
    is_owner: bool,
    role: Role,
    permissions: &'static [GuestPermission],
}

struct ViewCase {
    id: &'static str,
    caller: CallerSpec,
    expected_allowed: bool,
}

const AC_01_REGISTER_CALLERS: &[(Role, &[GuestPermission])] = &[
    (Role::Owner, &[]),
    (Role::Member, &[]),
    (Role::Child, &[]),
    (Role::Guest, &[GuestPermission::ManageOwnAccounts]),
];

const AC_01_UNAUTHORIZED_REGISTER_CALLERS: &[(Role, &[GuestPermission])] = &[
    (Role::Guest, &[]),
    (Role::Guest, &[GuestPermission::ViewAllAccounts]),
    (Role::Guest, &[GuestPermission::ViewBudget]),
];

const AC_02_NON_CREDIT_KINDS: &[AccountKind] = &[
    AccountKind::DebitCard,
    AccountKind::Cash,
    AccountKind::BankAccount,
];

const AC_04_NON_OWNER_CALLERS: &[(Role, &[GuestPermission])] = &[
    (Role::Member, &[]),
    (Role::Child, &[]),
    (Role::Guest, &[GuestPermission::ManageOwnAccounts]),
    (
        Role::Guest,
        &[
            GuestPermission::ManageOwnAccounts,
            GuestPermission::ViewAllAccounts,
        ],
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
        permissions: &[GuestPermission::ManageOwnAccounts],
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
        permissions: &[
            GuestPermission::ViewAllAccounts,
            GuestPermission::ManageOwnAccounts,
        ],
    },
    CallerSpec {
        is_owner: false,
        role: Role::Guest,
        permissions: &[GuestPermission::ViewAllAccounts],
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
        permissions: &[GuestPermission::ViewAllAccounts],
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
            permissions: &[GuestPermission::ViewAllAccounts],
        },
        expected_allowed: false,
    },
    ViewCase {
        id: "AC-08",
        caller: CallerSpec {
            is_owner: false,
            role: Role::Guest,
            permissions: &[GuestPermission::ManageOwnAccounts],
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
            permissions: &[
                GuestPermission::ViewBudget,
                GuestPermission::RecordOwnTransactions,
            ],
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
            permissions: &[GuestPermission::ViewBudget],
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
            permissions: &[GuestPermission::ManageOwnAccounts],
        },
        expected_allowed: true,
    },
    ViewCase {
        id: "AC-08",
        caller: CallerSpec {
            is_owner: true,
            role: Role::Guest,
            permissions: &[GuestPermission::ViewAllAccounts],
        },
        expected_allowed: true,
    },
    ViewCase {
        id: "AC-08",
        caller: CallerSpec {
            is_owner: true,
            role: Role::Guest,
            permissions: &[
                GuestPermission::ViewAllAccounts,
                GuestPermission::ManageOwnAccounts,
            ],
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
            permissions: &[GuestPermission::ViewAllAccounts],
        },
        expected_allowed: true,
    },
    ViewCase {
        id: "AC-08",
        caller: CallerSpec {
            is_owner: false,
            role: Role::Guest,
            permissions: &[
                GuestPermission::ViewAllAccounts,
                GuestPermission::ManageOwnAccounts,
            ],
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
        let actor = FamilyActor::new(caller_id, case.caller.role, case.caller.permissions);
        let can = account.can_view(actor);
        let asserted = account.assert_can_view(actor);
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
fn ac_15_backdated_amendment_after_snapshot_counts_reversal_and_corrected_rows() {
    assert_ac_15_backdated_amendment().unwrap();
}

#[test]
fn ac_16_row_folded_into_snapshot_and_deleted_after_watermark_is_subtracted() {
    assert_ac_16_folded_then_deleted().unwrap();
}

#[test]
fn ac_17_inactive_rows_that_never_reached_the_snapshot_contribute_nothing() {
    assert_ac_17_inactive_rows_ignored().unwrap();
}

#[test]
fn ac_18_compute_snapshots_forward_rebuilds_each_month_from_rows_visible_at_as_of() {
    assert_ac_18_forward_rebuild().unwrap();
}

#[test]
fn ac_19_compute_snapshots_forward_rejects_month_inside_watermark_lag() {
    assert_ac_19_month_not_closed().unwrap();
}

#[test]
fn ac_20_compute_snapshots_forward_is_deterministic_and_order_independent() {
    assert_ac_20_deterministic_rebuild().unwrap();
}

#[test]
fn ac_21_backdated_cross_currency_transfer_applies_native_currency_legs() {
    assert_ac_21_backdated_fx_transfer().unwrap();
}

#[test]
fn ac_22_zero_or_negative_credit_limit_is_unrepresentable_and_none_means_no_limit() {
    assert_ac_22_non_positive_credit_limit_rejected().unwrap();
    assert_ac_22_none_credit_limit_registers().unwrap();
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

fn base_credit_card_params(
    caller_member_id: MemberId,
    owner_member_id: MemberId,
    caller_role: Role,
    caller_permissions: &[GuestPermission],
) -> Result<RegisterAccountParams, DomainError> {
    Ok(RegisterAccountParams {
        family_id: FamilyId::new_v4(),
        actor: FamilyActor::new(caller_member_id, caller_role, caller_permissions),
        owner_member_id,
        name: AccountName::try_new("Sapphire Reserve")?,
        kind: AccountKind::CreditCard,
        currency: usd()?,
        opening_balance: signed_money(-25_000, usd()?)?,
        credit_limit: Some(pos_money(500_000, usd()?)?),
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
    perms: &[GuestPermission],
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
        Some(&pos_money(500_000, usd()?)?),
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
        matches!(
            events.as_slice(),
            [DomainEvent::Accounts(
                AccountsEvent::AccountRegistered { .. }
            )]
        ),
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
            matches!(
                events.as_slice(),
                [DomainEvent::Accounts(
                    AccountsEvent::AccountRegistered { .. }
                )]
            ),
            "AC-01"
        );
    }
    Ok(())
}

fn assert_ac_02_rejects_kind(kind: AccountKind) -> Result<(), DomainError> {
    let member_id = MemberId::new_v4();
    let mut bad_reg = base_credit_card_params(member_id, member_id, Role::Member, &[])?;
    bad_reg.kind = kind;
    bad_reg.credit_limit = Some(pos_money(100_000, usd()?)?);
    assert_eq!(
        PaymentAccount::register(bad_reg).err(),
        Some(DomainError::Accounts(
            AccountsError::CreditLimitNotAllowed { kind }
        )),
        "AC-02: register must reject credit_limit on {kind:?}"
    );

    let mut valid_reg = base_credit_card_params(member_id, member_id, Role::Member, &[])?;
    valid_reg.kind = kind;
    valid_reg.credit_limit = None;
    let (mut account, _) = PaymentAccount::register_at(valid_reg, base_time())?;
    let snapshot = account.clone();

    let bad_update = UpdateAccountParams {
        actor: FamilyActor::new(member_id, Role::Member, &[]),
        name: AccountName::try_new("Renamed")?,
        credit_limit: Some(pos_money(100_000, usd()?)?),
        last_four: None,
        bank_name: None,
        color: None,
        included_in_budget: true,
    };
    assert_eq!(
        account.update_details(bad_update),
        Err(DomainError::Accounts(
            AccountsError::CreditLimitNotAllowed { kind }
        )),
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
    params.credit_limit = Some(pos_money(500_000, eur()?)?);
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
        actor: FamilyActor::new(owner_id, Role::Member, &[]),
        name: AccountName::try_new("Updated Card")?,
        credit_limit: Some(pos_money(500_000, eur()?)?),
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
        matches!(
            events.as_slice(),
            [DomainEvent::Accounts(
                AccountsEvent::AccountRegistered { .. }
            )]
        ),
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
    let new_limit = pos_money(1_200_000, usd()?)?;
    let new_last_four = LastFour::try_new("9999")?;
    let new_bank = BankName::try_new("American Express")?;
    let new_color = HexColor::try_new("#FF00AA")?;
    let events = account.update_details(UpdateAccountParams {
        actor: FamilyActor::new(caller_id, spec.role, spec.permissions),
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
        actor: FamilyActor::new(owner_id, Role::Member, &[]),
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

    let actor = FamilyActor::new(caller_id, spec.role, spec.permissions);
    let update_res = account.update_details(UpdateAccountParams {
        actor,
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

    let del_res = account.soft_delete(actor);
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
    let actor = FamilyActor::new(caller_id, spec.role, spec.permissions);
    let mut account_at = active_credit_card(owner_id)?;
    let deleted_ts = base_time() + Duration::hours(2);
    let events_at = account_at.soft_delete_at(actor, deleted_ts)?;
    assert!(
        events_at.is_empty(),
        "AC-06: soft_delete_at must emit 0 events"
    );
    assert!(account_at.is_deleted(), "AC-06");
    assert_eq!(account_at.deleted_at(), Some(deleted_ts), "AC-06");

    let mut account_now = active_credit_card(owner_id)?;
    let events_now = account_now.soft_delete(actor)?;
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
    account.soft_delete_at(FamilyActor::new(owner_id, Role::Member, &[]), deleted_ts)?;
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
        credit_limit: Some(pos_money(100_000, usd()?)?),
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
        account.soft_delete(FamilyActor::new(owner_id, Role::Member, &[])),
        expected,
        "AC-07: owner soft_delete on deleted account"
    );
    assert_eq!(
        account.soft_delete_at(
            FamilyActor::new(family_owner_id, Role::Owner, &[]),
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
        actor: FamilyActor::new(caller_member_id, caller_role, &[]),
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

fn assert_ac_22_non_positive_credit_limit_rejected() -> Result<(), DomainError> {
    for cents in [0, -100] {
        let amount = Decimal::new(cents, 2);
        assert_eq!(
            pos_money(cents, usd()?),
            Err(DomainError::NonPositiveAmount { amount }),
            "AC-22: credit_limit of {amount} USD must be rejected"
        );
    }
    Ok(())
}

fn assert_ac_22_none_credit_limit_registers() -> Result<(), DomainError> {
    let member_id = MemberId::new_v4();
    let mut params = base_credit_card_params(member_id, member_id, Role::Member, &[])?;
    params.credit_limit = None;
    let (account, _) = PaymentAccount::register(params)?;
    assert_eq!(account.kind(), AccountKind::CreditCard, "AC-22");
    assert!(
        account.credit_limit().is_none(),
        "AC-22: no credit limit is None"
    );
    Ok(())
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
        actor: FamilyActor::new(owner_id, Role::Member, &[]),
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

/// Returns `movement` with explicit watermark timestamps (`created_at`, `deleted_at`).
fn stamped(
    mut movement: LedgerMovement,
    created_at: &str,
    deleted_at: Option<&str>,
) -> Result<LedgerMovement, DomainError> {
    movement.created_at = utc_rfc3339(created_at)?;
    movement.deleted_at = deleted_at.map(utc_rfc3339).transpose()?;
    Ok(movement)
}

fn snapshot_for(
    account: &PaymentAccount,
    ym: &str,
    closing_cents: i64,
    as_of: DateTime<Utc>,
) -> Result<AccountBalanceSnapshot, DomainError> {
    Ok(AccountBalanceSnapshot::reconstitute(
        AccountBalanceSnapshotParams {
            id: SnapshotId::now_v7(),
            account_id: account.id(),
            family_id: account.family_id(),
            year_month: YearMonth::try_new(ym)?,
            closing_balance: signed_money(closing_cents, account.currency().clone())?,
            as_of,
            computed_at: as_of,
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
        "AC-12: snapshot anchors balance and ignores movements <= 2026-10-31T23:59:59.999999Z"
    );
    Ok(())
}

fn oct_snapshot_as_of() -> Result<DateTime<Utc>, DomainError> {
    utc_rfc3339("2026-11-01T00:04:00Z")
}

fn assert_ac_15_backdated_amendment() -> Result<(), DomainError> {
    let account =
        account_with_opening(FamilyId::new_v4(), usd()?, 50_000, AccountKind::BankAccount)?;
    let snap = snapshot_for(&account, "2026-10", 80_000, oct_snapshot_as_of()?)?;
    let snap_before = snap.clone();
    let id = account.id();
    let original = stamped(
        outflow("2026-10-15T00:00:00Z", id, 10_000, usd()?)?,
        "2026-10-15T00:00:00Z",
        None,
    )?;
    let reversal = stamped(
        inflow("2026-10-15T12:00:00Z", id, 10_000, usd()?)?,
        "2026-11-05T10:00:00Z",
        None,
    )?;
    let corrected = stamped(
        outflow("2026-10-15T12:00:00Z", id, 6_000, usd()?)?,
        "2026-11-05T10:00:00Z",
        None,
    )?;

    let balance = derive_current_balance(&account, Some(&snap), &[original, reversal, corrected])?;
    assert_eq!(
        balance,
        signed_money(84_000, usd()?)?,
        "AC-15: 800 + 100 - 60"
    );
    assert_eq!(snap, snap_before, "AC-15: snapshot is not mutated");
    Ok(())
}

fn assert_ac_16_folded_then_deleted() -> Result<(), DomainError> {
    let account =
        account_with_opening(FamilyId::new_v4(), usd()?, 50_000, AccountKind::BankAccount)?;
    let snap = snapshot_for(&account, "2026-10", 80_000, oct_snapshot_as_of()?)?;
    let income = stamped(
        inflow("2026-10-10T00:00:00Z", account.id(), 5_000, usd()?)?,
        "2026-10-10T00:00:00Z",
        Some("2026-11-07T09:00:00Z"),
    )?;

    let balance = derive_current_balance(&account, Some(&snap), &[income])?;
    assert_eq!(balance, signed_money(75_000, usd()?)?, "AC-16: 800 - 50");
    Ok(())
}

fn assert_ac_17_inactive_rows_ignored() -> Result<(), DomainError> {
    let account =
        account_with_opening(FamilyId::new_v4(), usd()?, 50_000, AccountKind::BankAccount)?;
    let snap = snapshot_for(&account, "2026-10", 80_000, oct_snapshot_as_of()?)?;
    let id = account.id();
    let deleted_before_as_of = stamped(
        outflow("2026-10-20T00:00:00Z", id, 3_000, usd()?)?,
        "2026-10-20T00:00:00Z",
        Some("2026-10-25T00:00:00Z"),
    )?;
    let created_and_deleted_after = stamped(
        outflow("2026-10-21T00:00:00Z", id, 2_000, usd()?)?,
        "2026-11-02T00:00:00Z",
        Some("2026-11-03T00:00:00Z"),
    )?;
    let deleted_november = stamped(
        inflow("2026-11-10T00:00:00Z", id, 1_000, usd()?)?,
        "2026-11-10T00:00:00Z",
        Some("2026-11-20T00:00:00Z"),
    )?;

    let movements = [
        deleted_before_as_of,
        created_and_deleted_after,
        deleted_november,
    ];
    let balance = derive_current_balance(&account, Some(&snap), &movements)?;
    assert_eq!(
        balance,
        signed_money(80_000, usd()?)?,
        "AC-17: no row contributes"
    );
    Ok(())
}

fn ac_18_account_and_movements() -> Result<(PaymentAccount, Vec<LedgerMovement>), DomainError> {
    let account = account_with_opening(
        FamilyId::new_v4(),
        eur()?,
        -10_000,
        AccountKind::BankAccount,
    )?;
    let id = account.id();
    let movements = vec![
        stamped(
            outflow("2026-10-05T00:00:00Z", id, 5_000, eur()?)?,
            "2026-10-05T00:00:00Z",
            None,
        )?,
        stamped(
            inflow("2026-11-10T00:00:00Z", id, 2_000, eur()?)?,
            "2026-11-10T00:00:00Z",
            None,
        )?,
        stamped(
            outflow("2026-11-11T00:00:00Z", id, 500, eur()?)?,
            "2026-11-11T00:00:00Z",
            Some("2026-11-12T00:00:00Z"),
        )?,
        stamped(
            outflow("2026-11-12T00:00:00Z", id, 700, eur()?)?,
            "2026-11-12T00:00:00Z",
            Some("2026-12-01T00:30:00Z"),
        )?,
        stamped(
            outflow("2026-10-25T00:00:00Z", id, 300, eur()?)?,
            "2026-12-01T00:20:00Z",
            None,
        )?,
        stamped(
            inflow("2026-12-02T00:00:00Z", id, 30_000, eur()?)?,
            "2026-12-02T00:00:00Z",
            None,
        )?,
    ];
    Ok((account, movements))
}

fn ac_18_rebuild(
    account: &PaymentAccount,
    movements: &[LedgerMovement],
) -> Result<(Vec<AccountBalanceSnapshot>, Vec<DomainEvent>), DomainError> {
    compute_snapshots_forward(
        account,
        YearMonth::try_new("2026-10")?,
        YearMonth::try_new("2026-11")?,
        movements,
        utc_rfc3339("2026-12-01T00:04:00Z")?,
        utc_rfc3339("2026-12-01T00:10:00Z")?,
    )
}

fn assert_ac_18_forward_rebuild() -> Result<(), DomainError> {
    let (account, movements) = ac_18_account_and_movements()?;
    let (snapshots, events) = ac_18_rebuild(&account, &movements)?;
    let as_of = utc_rfc3339("2026-12-01T00:04:00Z")?;

    let months: Vec<String> = snapshots.iter().map(|s| s.year_month().as_str()).collect();
    assert_eq!(
        months,
        vec!["2026-10", "2026-11"],
        "AC-18: one snapshot per month"
    );
    assert_eq!(
        snapshots[0].closing_balance(),
        &signed_money(-15_000, eur()?)?,
        "AC-18: Oct"
    );
    assert_eq!(
        snapshots[1].closing_balance(),
        &signed_money(-13_700, eur()?)?,
        "AC-18: Nov"
    );
    for snap in &snapshots {
        assert_eq!(snap.as_of(), as_of, "AC-18: shared as_of");
        assert_eq!(snap.account_id(), account.id(), "AC-18");
        assert_eq!(
            snap.id().as_uuid().get_version_num(),
            7,
            "AC-18: UUID v7 id"
        );
    }
    let expected_events: Vec<DomainEvent> = snapshots
        .iter()
        .map(|snap| {
            DomainEvent::Accounts(AccountsEvent::AccountBalanceSnapshotted {
                family_id: account.family_id(),
                account_id: account.id(),
                snapshot_id: snap.id(),
                year_month: snap.year_month(),
                closing_balance: snap.closing_balance().clone(),
                as_of,
                occurred_at: snap.computed_at(),
            })
        })
        .collect();
    assert_eq!(
        events, expected_events,
        "AC-18: one event per month with snapshot_id and as_of"
    );
    Ok(())
}

fn assert_ac_19_month_not_closed() -> Result<(), DomainError> {
    let account = account_with_opening(FamilyId::new_v4(), usd()?, 0, AccountKind::BankAccount)?;
    let nov = YearMonth::try_new("2026-11")?;
    let as_of = utc_rfc3339("2026-11-30T00:00:00Z")?;

    let too_early = utc_rfc3339("2026-12-01T00:05:00Z")?;
    assert_eq!(
        compute_snapshots_forward(&account, nov, nov, &[], as_of, too_early).map(|_| ()),
        Err(DomainError::Accounts(AccountsError::MonthNotClosed {
            year_month: nov
        })),
        "AC-19: EOM + lag >= now"
    );
    let closed = utc_rfc3339("2026-12-01T00:06:00Z")?;
    assert!(
        compute_snapshots_forward(&account, nov, nov, &[], as_of, closed).is_ok(),
        "AC-19: EOM + lag < now"
    );
    Ok(())
}

fn assert_ac_20_deterministic_rebuild() -> Result<(), DomainError> {
    let (account, movements) = ac_18_account_and_movements()?;
    let mut reversed = movements.clone();
    reversed.reverse();

    let first = ac_18_rebuild(&account, &movements)?.0;
    let second = ac_18_rebuild(&account, &reversed)?.0;
    let third = ac_18_rebuild(&account, &reversed)?.0;
    let summary =
        |snaps: &[AccountBalanceSnapshot]| -> Vec<(YearMonth, SignedMoney, DateTime<Utc>)> {
            snaps
                .iter()
                .map(|s| (s.year_month(), s.closing_balance().clone(), s.as_of()))
                .collect()
        };
    assert_eq!(
        summary(&first),
        summary(&second),
        "AC-20: order-independent"
    );
    assert_eq!(summary(&second), summary(&third), "AC-20: repeatable");
    Ok(())
}

fn assert_ac_21_backdated_fx_transfer() -> Result<(), DomainError> {
    let family_id = FamilyId::new_v4();
    let acct_a = account_with_opening(family_id, mdl()?, 500_000, AccountKind::BankAccount)?;
    let acct_b = account_with_opening(family_id, eur()?, 0, AccountKind::BankAccount)?;
    let snap_a = snapshot_for(&acct_a, "2026-10", 400_000, oct_snapshot_as_of()?)?;
    let snap_b = snapshot_for(&acct_b, "2026-10", 5_000, oct_snapshot_as_of()?)?;
    let transfer = stamped(
        fx_transfer(
            "2026-10-20T00:00:00Z",
            acct_a.id(),
            acct_b.id(),
            pos_money(195_000, mdl()?)?,
            pos_money(10_000, eur()?)?,
        )?,
        "2026-11-03T00:00:00Z",
        None,
    )?;
    let movements = [transfer];

    assert_eq!(
        derive_current_balance(&acct_a, Some(&snap_a), &movements)?,
        signed_money(205_000, mdl()?)?,
        "AC-21: A decreases by 1950.00 MDL"
    );
    assert_eq!(
        derive_current_balance(&acct_b, Some(&snap_b), &movements)?,
        signed_money(15_000, eur()?)?,
        "AC-21: B increases by 100.00 EUR"
    );
    Ok(())
}
