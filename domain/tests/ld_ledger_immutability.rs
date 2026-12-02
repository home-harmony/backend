//! Blind spec-backed conformance tests for `backend/specs/domain/ledger-immutability.md`
//! (`LD-01`..`LD-24`).

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, Utc};
use rust_decimal::Decimal;
use uuid::Uuid;

use domain::entities::{
    AmendTransactionParams, AmendedPair, Category, CategoryParams, CreateCategoryParams,
    RecordCashWithdrawalParams, RecordExpenseParams, RecordIncomeParams, RecordTransferParams,
    Transaction, TransactionIdempotencyPayload, UpdateCategoryParams,
    derive_reversal_idempotency_key,
};
use domain::errors::DomainError;
use domain::events::DomainEvent;
use domain::ports::AccountAccess;
use domain::value_objects::{
    AccountId, AccountKind, CategoryIcon, CategoryId, CategoryKind, CategoryName, CurrencyCode,
    FamilyId, HexColor, MemberId, Permission, PositiveMoney, Role, SignedMoney, Tag,
    TransactionDescription, TransactionId, TransactionKind,
};

struct CallerSpec {
    role: Role,
    permissions: &'static [Permission],
}

const MEMBER_CALLER: CallerSpec = CallerSpec {
    role: Role::Member,
    permissions: &[],
};

const ALL_CATEGORY_CALLERS: &[CallerSpec] = &[
    CallerSpec {
        role: Role::Owner,
        permissions: &[],
    },
    CallerSpec {
        role: Role::Member,
        permissions: &[],
    },
    CallerSpec {
        role: Role::Guest,
        permissions: &[Permission::RecordAnyTransaction],
    },
    CallerSpec {
        role: Role::Child,
        permissions: &[],
    },
    CallerSpec {
        role: Role::Guest,
        permissions: &[Permission::RecordOwnTransactions],
    },
    CallerSpec {
        role: Role::Guest,
        permissions: &[],
    },
];

const RECORD_ANY_CALLERS: &[CallerSpec] = &[
    CallerSpec {
        role: Role::Owner,
        permissions: &[],
    },
    CallerSpec {
        role: Role::Member,
        permissions: &[],
    },
    CallerSpec {
        role: Role::Guest,
        permissions: &[Permission::RecordAnyTransaction],
    },
    CallerSpec {
        role: Role::Guest,
        permissions: &[
            Permission::RecordAnyTransaction,
            Permission::RecordOwnTransactions,
        ],
    },
];

const LACKS_RECORD_ANY_CALLERS: &[CallerSpec] = &[
    CallerSpec {
        role: Role::Child,
        permissions: &[],
    },
    CallerSpec {
        role: Role::Child,
        permissions: &[Permission::RecordAnyTransaction],
    },
    CallerSpec {
        role: Role::Guest,
        permissions: &[],
    },
    CallerSpec {
        role: Role::Guest,
        permissions: &[Permission::RecordOwnTransactions],
    },
    CallerSpec {
        role: Role::Guest,
        permissions: &[Permission::ViewAllTransactions],
    },
    CallerSpec {
        role: Role::Guest,
        permissions: &[Permission::ViewBudget, Permission::ManageOwnAccounts],
    },
];

const RECORD_OWN_ONLY_CALLERS: &[CallerSpec] = &[
    CallerSpec {
        role: Role::Child,
        permissions: &[],
    },
    CallerSpec {
        role: Role::Child,
        permissions: &[Permission::RecordAnyTransaction],
    },
    CallerSpec {
        role: Role::Guest,
        permissions: &[Permission::RecordOwnTransactions],
    },
    CallerSpec {
        role: Role::Guest,
        permissions: &[
            Permission::RecordOwnTransactions,
            Permission::ViewAllTransactions,
        ],
    },
];

const NO_RECORD_PERMISSION_CALLERS: &[CallerSpec] = &[
    CallerSpec {
        role: Role::Guest,
        permissions: &[],
    },
    CallerSpec {
        role: Role::Guest,
        permissions: &[Permission::ViewAllTransactions],
    },
    CallerSpec {
        role: Role::Guest,
        permissions: &[Permission::ViewAllAccounts],
    },
    CallerSpec {
        role: Role::Guest,
        permissions: &[Permission::ManageOwnAccounts],
    },
    CallerSpec {
        role: Role::Guest,
        permissions: &[Permission::ViewBudget, Permission::ViewReports],
    },
];

const ALL_CATEGORY_KINDS: &[CategoryKind] = &[
    CategoryKind::Income,
    CategoryKind::Expense,
    CategoryKind::Transfer,
];

const ALL_ACCOUNT_KINDS: &[AccountKind] = &[
    AccountKind::CreditCard,
    AccountKind::DebitCard,
    AccountKind::Cash,
    AccountKind::BankAccount,
];

const NON_CASH_ACCOUNT_KINDS: &[AccountKind] = &[
    AccountKind::CreditCard,
    AccountKind::DebitCard,
    AccountKind::BankAccount,
];

#[test]
fn ld_01_system_category_rejects_update_and_soft_delete_for_any_role() {
    for caller in ALL_CATEGORY_CALLERS {
        assert_ld_01_system_category_immutable(caller).unwrap();
    }
}

#[test]
fn ld_02_custom_category_crud_enforces_record_any_transaction_rbac() {
    for caller in RECORD_ANY_CALLERS {
        for &kind in ALL_CATEGORY_KINDS {
            assert_ld_02_authorized_category_lifecycle(caller, kind).unwrap();
        }
        assert_ld_02_authorized_soft_delete_default_clock(caller).unwrap();
    }
    for caller in LACKS_RECORD_ANY_CALLERS {
        assert_ld_02_unauthorized_category_create_rejected(caller).unwrap();
        assert_ld_02_unauthorized_category_mutate_rejected(caller).unwrap();
    }
}

#[test]
fn ld_03_record_income_creates_uuid_v7_transaction_and_emits_event() {
    assert_ld_03_income_with_category(false).unwrap();
    assert_ld_03_income_with_category(true).unwrap();
    assert_ld_03_income_default_clock().unwrap();
}

#[test]
fn ld_04_record_expense_creates_uuid_v7_transaction_and_emits_event() {
    assert_ld_04_expense_with_category(false).unwrap();
    assert_ld_04_expense_with_category(true).unwrap();
    assert_ld_04_expense_default_clock().unwrap();
}

#[test]
fn ld_05_category_kind_mismatch_rejected_and_transfer_optional_categories_accepted() {
    assert_ld_05_income_rejects_invalid_categories().unwrap();
    assert_ld_05_expense_rejects_invalid_categories().unwrap();
    assert_ld_05_transfer_category_rules().unwrap();
    assert_ld_05_cash_withdrawal_category_rules().unwrap();
}

#[test]
fn ld_06_same_account_rejected_for_transfer_and_cash_withdrawal() {
    for &kind in ALL_ACCOUNT_KINDS {
        assert_ld_06_same_account_rejected(kind).unwrap();
    }
}

#[test]
fn ld_07_cash_withdrawal_requires_non_cash_source_and_cash_destination() {
    for &src_kind in NON_CASH_ACCOUNT_KINDS {
        assert_ld_07_valid_cash_withdrawal(src_kind).unwrap();
    }
    for &src_kind in ALL_ACCOUNT_KINDS {
        assert_ld_07_invalid_destinations_for_source(src_kind).unwrap();
    }
}

#[test]
fn ld_08_same_currency_transfer_and_withdrawal_reject_destination_amount() {
    for code in ["USD", "EUR"] {
        assert_ld_08_same_currency_rejects_dest_amount(code).unwrap();
        assert_ld_08_same_currency_without_dest_amount_succeeds(code).unwrap();
    }
}

#[test]
fn ld_09_cross_currency_transfer_and_withdrawal_enforce_destination_amount_and_currency() {
    assert_ld_09_missing_destination_amount_rejected().unwrap();
    assert_ld_09_mismatched_destination_currency_rejected("USD").unwrap();
    assert_ld_09_mismatched_destination_currency_rejected("MDL").unwrap();
    assert_ld_09_valid_cross_currency_transfer_and_withdrawal().unwrap();
}

#[test]
fn ld_10_cross_currency_implied_rate_and_fx_spread_calculations() {
    assert_ld_10_implied_rate_on_cross_and_single_currency().unwrap();
    assert_ld_10_fx_spread_source_is_home().unwrap();
    assert_ld_10_fx_spread_dest_is_home().unwrap();
    assert_ld_10_fx_spread_third_currency_pair().unwrap();
}

#[test]
fn ld_11_deleted_accounts_and_categories_rejected_across_all_record_paths() {
    assert_ld_11_deleted_refs_on_income().unwrap();
    assert_ld_11_deleted_refs_on_expense().unwrap();
    assert_ld_11_deleted_refs_on_transfer().unwrap();
    assert_ld_11_deleted_refs_on_cash_withdrawal().unwrap();
}

#[test]
fn ld_12_record_transactions_enforce_own_vs_any_account_ownership_matrix() {
    for caller in NO_RECORD_PERMISSION_CALLERS {
        assert_ld_12_no_record_permission_rejected(caller).unwrap();
    }
    for caller in RECORD_OWN_ONLY_CALLERS {
        assert_ld_12_record_own_succeeds(caller).unwrap();
        assert_ld_12_record_own_rejects_other_member_accounts(caller).unwrap();
    }
    for caller in RECORD_ANY_CALLERS {
        assert_ld_12_record_any_allowed_on_other_member_accounts(caller).unwrap();
    }
}

#[test]
fn ld_13_amend_creates_reversal_and_corrected_pair_and_rejects_deleted_refs() {
    assert_ld_13_amend_expense_and_replay_check().unwrap();
    assert_ld_13_amend_income_reverses_destination_to_source().unwrap();
    assert_ld_13_amend_default_clock().unwrap();
    assert_ld_13_amend_rejects_deleted_account_and_category().unwrap();
}

#[test]
fn ld_14_amend_cross_currency_transfer_swaps_accounts_and_amounts_on_reversal() {
    assert_ld_14_cross_currency_amend(false).unwrap();
    assert_ld_14_cross_currency_amend(true).unwrap();
}

#[test]
fn ld_15_amend_rejects_reversal_already_amended_and_deleted_transactions() {
    assert_ld_15_rejects_reversal_target().unwrap();
    assert_ld_15_rejects_already_amended_target().unwrap();
    assert_ld_15_rejects_soft_deleted_target().unwrap();
}

#[test]
fn ld_16_soft_delete_marks_active_row_and_rejects_reversal_amended_or_deleted() {
    assert_ld_16_soft_delete_active_variants().unwrap();
    assert_ld_16_soft_delete_default_clock().unwrap();
    assert_ld_16_soft_delete_rejects_invalid_states().unwrap();
}

#[test]
fn ld_17_amend_and_soft_delete_enforce_recorder_ownership_and_rbac_matrix() {
    for caller in RECORD_OWN_ONLY_CALLERS {
        assert_ld_17_other_member_rejected(caller).unwrap();
        assert_ld_17_own_recorder_succeeds(caller).unwrap();
    }
    for caller in NO_RECORD_PERMISSION_CALLERS {
        assert_ld_17_other_member_rejected(caller).unwrap();
        assert_ld_17_no_permission_own_recorder_rejected(caller).unwrap();
    }
    for caller in RECORD_ANY_CALLERS {
        assert_ld_17_record_any_succeeds_for_other_member(caller).unwrap();
    }
}

#[test]
fn ld_18_idempotent_replay_detection_conflicts_and_reversal_key_derivation() {
    assert_ld_18_replay_match_and_normalization().unwrap();
    assert_ld_18_expense_field_conflicts().unwrap();
    assert_ld_18_transfer_replay_and_conflicts().unwrap();
    assert_ld_18_derive_reversal_key_properties();
}

#[test]
fn ld_19_amend_reversal_inherits_original_occurred_at_and_category_while_corrected_keeps_client_date() {
    assert_ld_19_reversal_dating_and_category().unwrap();
}

#[test]
fn ld_20_record_accepts_backdated_occurred_at_without_closed_period_rejection() {
    assert_ld_20_backdated_record_accepted().unwrap();
}

#[test]
fn ld_21_record_own_requires_ownership_of_every_touched_original_account_on_amend_and_delete() {
    for caller in RECORD_OWN_ONLY_CALLERS {
        assert_ld_21_own_account_check_on_amend_and_delete(caller).unwrap();
    }
    for caller in RECORD_ANY_CALLERS {
        assert_ld_21_record_any_unaffected(caller).unwrap();
    }
}

#[test]
fn ld_22_idempotent_replay_by_different_member_returns_idempotency_conflict() {
    assert_ld_22_different_member_replay_conflicts().unwrap();
}

#[test]
fn ld_23_deleted_and_reversed_events_carry_full_consumer_metadata() {
    assert_ld_23_enriched_event_payloads().unwrap();
}

#[test]
fn ld_24_record_amend_and_soft_delete_set_created_at_and_deleted_at_from_now() {
    assert_ld_24_watermark_timestamps_use_now().unwrap();
}

fn base_time() -> DateTime<Utc> {
    DateTime::UNIX_EPOCH + Duration::days(20_000)
}

fn usd() -> Result<CurrencyCode, DomainError> {
    currency("USD")
}

fn currency(code: &str) -> Result<CurrencyCode, DomainError> {
    Ok(CurrencyCode::try_new(code)?)
}

fn positive_usd(cents: i64) -> Result<PositiveMoney, DomainError> {
    positive_money(cents, "USD")
}

fn positive_money(cents: i64, code: &str) -> Result<PositiveMoney, DomainError> {
    PositiveMoney::new(Decimal::new(cents, 2), currency(code)?)
}

fn signed_money(cents: i64, code: &str) -> Result<SignedMoney, DomainError> {
    Ok(SignedMoney::new(Decimal::new(cents, 2), currency(code)?))
}

fn rate_map(entries: &[(&str, Decimal)]) -> Result<BTreeMap<CurrencyCode, Decimal>, DomainError> {
    let mut map = BTreeMap::new();
    for &(code, rate) in entries {
        map.insert(currency(code)?, rate);
    }
    Ok(map)
}

fn account_access(
    owner: MemberId,
    kind: AccountKind,
    is_deleted: bool,
) -> Result<AccountAccess, DomainError> {
    Ok(AccountAccess {
        account_id: AccountId::new_v4(),
        owner_member_id: owner,
        kind,
        currency: usd()?,
        is_deleted,
    })
}

fn account_with_currency(
    owner: MemberId,
    kind: AccountKind,
    code: &str,
) -> Result<AccountAccess, DomainError> {
    Ok(AccountAccess {
        account_id: AccountId::new_v4(),
        owner_member_id: owner,
        kind,
        currency: currency(code)?,
        is_deleted: false,
    })
}

fn system_category(kind: CategoryKind, name: &str) -> Result<Category, DomainError> {
    Ok(Category::reconstitute(CategoryParams {
        id: CategoryId::new_v4(),
        family_id: None,
        name: CategoryName::try_new(name)?,
        kind,
        icon: Some(CategoryIcon::try_new("tag")?),
        color: Some(HexColor::try_new("#336699")?),
        deleted_at: None,
    }))
}

fn custom_category(
    family_id: FamilyId,
    kind: CategoryKind,
    name: &str,
    deleted_at: Option<DateTime<Utc>>,
) -> Result<Category, DomainError> {
    Ok(Category::reconstitute(CategoryParams {
        id: CategoryId::new_v4(),
        family_id: Some(family_id),
        name: CategoryName::try_new(name)?,
        kind,
        icon: Some(CategoryIcon::try_new("wallet")?),
        color: Some(HexColor::try_new("#1A2B3C")?),
        deleted_at,
    }))
}

fn sample_tags() -> Result<Vec<Tag>, DomainError> {
    Ok(vec![Tag::try_new("groceries")?, Tag::try_new("monthly")?])
}

fn sample_description() -> Result<Option<TransactionDescription>, DomainError> {
    Ok(Some(TransactionDescription::try_new("Monthly settlement")?))
}

fn assert_ld_01_system_category_immutable(caller: &CallerSpec) -> Result<(), DomainError> {
    let mut cat = system_category(CategoryKind::Expense, "Food & Dining")?;
    let before = cat.clone();
    let expected = Err(DomainError::CannotModifySystemCategory {
        category_id: cat.id(),
    });

    assert!(cat.is_system() && cat.family_id().is_none(), "LD-01");
    let update_res = cat.update(UpdateCategoryParams {
        caller_role: caller.role,
        caller_permissions: caller.permissions.to_vec(),
        name: CategoryName::try_new("Renamed System")?,
        icon: None,
        color: None,
    });
    assert_eq!(update_res, expected, "LD-01: update by {:?}", caller.role);
    assert_eq!(cat, before, "LD-01: rejected update must not mutate state");

    let del_res = cat.soft_delete(caller.role, caller.permissions);
    assert_eq!(del_res, expected, "LD-01: soft_delete by {:?}", caller.role);

    let del_at_res = cat.soft_delete_at(caller.role, caller.permissions, base_time());
    assert_eq!(
        del_at_res, expected,
        "LD-01: soft_delete_at by {:?}",
        caller.role
    );
    assert!(!cat.is_deleted() && cat.deleted_at().is_none(), "LD-01");
    Ok(())
}

fn assert_ld_02_authorized_category_lifecycle(
    caller: &CallerSpec,
    kind: CategoryKind,
) -> Result<(), DomainError> {
    let family_id = FamilyId::new_v4();
    let mut cat = Category::create_custom(CreateCategoryParams {
        family_id,
        caller_role: caller.role,
        caller_permissions: caller.permissions.to_vec(),
        name: CategoryName::try_new("Side Hustle")?,
        kind,
        icon: Some(CategoryIcon::try_new("briefcase")?),
        color: Some(HexColor::try_new("#00AA55")?),
    })?;
    assert_eq!(cat.family_id(), Some(family_id), "LD-02");
    assert!(!cat.is_system() && !cat.is_deleted(), "LD-02");
    assert_eq!(cat.kind(), kind, "LD-02");

    let new_name = CategoryName::try_new("Updated Category")?;
    let update_events = cat.update(UpdateCategoryParams {
        caller_role: caller.role,
        caller_permissions: caller.permissions.to_vec(),
        name: new_name.clone(),
        icon: None,
        color: Some(HexColor::try_new("#112233")?),
    })?;
    assert!(update_events.is_empty(), "LD-02");
    assert_eq!(cat.name(), &new_name, "LD-02");
    assert!(cat.icon().is_none(), "LD-02");

    let deleted_ts = base_time() + Duration::hours(1);
    let del_events = cat.soft_delete_at(caller.role, caller.permissions, deleted_ts)?;
    assert!(del_events.is_empty(), "LD-02");
    assert!(
        cat.is_deleted() && cat.deleted_at() == Some(deleted_ts),
        "LD-02"
    );
    Ok(())
}

fn assert_ld_02_authorized_soft_delete_default_clock(
    caller: &CallerSpec,
) -> Result<(), DomainError> {
    let mut cat = custom_category(FamilyId::new_v4(), CategoryKind::Expense, "Temp", None)?;
    let events = cat.soft_delete(caller.role, caller.permissions)?;
    assert!(events.is_empty(), "LD-02");
    assert!(cat.is_deleted() && cat.deleted_at().is_some(), "LD-02");
    Ok(())
}

fn assert_ld_02_unauthorized_category_create_rejected(
    caller: &CallerSpec,
) -> Result<(), DomainError> {
    let create_res = Category::create_custom(CreateCategoryParams {
        family_id: FamilyId::new_v4(),
        caller_role: caller.role,
        caller_permissions: caller.permissions.to_vec(),
        name: CategoryName::try_new("Blocked")?,
        kind: CategoryKind::Expense,
        icon: None,
        color: None,
    });
    assert_eq!(
        create_res.err(),
        Some(DomainError::InsufficientRole { role: caller.role }),
        "LD-02: create_custom"
    );
    Ok(())
}

fn assert_ld_02_unauthorized_category_mutate_rejected(
    caller: &CallerSpec,
) -> Result<(), DomainError> {
    let mut cat = custom_category(FamilyId::new_v4(), CategoryKind::Expense, "Custom", None)?;
    let before = cat.clone();
    let expected = Err(DomainError::InsufficientRole { role: caller.role });

    let upd_res = cat.update(UpdateCategoryParams {
        caller_role: caller.role,
        caller_permissions: caller.permissions.to_vec(),
        name: CategoryName::try_new("Edited")?,
        icon: None,
        color: None,
    });
    assert_eq!(upd_res, expected, "LD-02: update");
    assert_eq!(cat, before, "LD-02: rejected update must not mutate state");

    assert_eq!(
        cat.soft_delete(caller.role, caller.permissions),
        expected,
        "LD-02: soft_delete"
    );
    assert!(!cat.is_deleted(), "LD-02");
    Ok(())
}

fn assert_ld_03_income_with_category(use_system: bool) -> Result<(), DomainError> {
    let family_id = FamilyId::new_v4();
    let member_id = MemberId::new_v4();
    let dest = account_access(member_id, AccountKind::BankAccount, false)?;
    let cat = income_category(family_id, use_system)?;
    let occurred_at = base_time() - Duration::hours(3);
    let now = base_time();
    let key = Uuid::new_v4();
    let params = RecordIncomeParams {
        family_id,
        caller_member_id: member_id,
        caller_role: Role::Member,
        caller_permissions: &[],
        destination_account: &dest,
        category: Some(&cat),
        amount: positive_usd(250_000)?,
        tags: sample_tags()?,
        description: sample_description()?,
        occurred_at,
        idempotency_key: key,
    };

    let (tx, events) = Transaction::record_income_at(params, now)?;
    assert_income_fields(
        &tx,
        family_id,
        member_id,
        dest.account_id,
        cat.id(),
        now,
        key,
    )?;
    assert_eq!(tx.occurred_at(), occurred_at, "LD-03");
    assert_recorded_event(&tx, &events, "LD-03");
    Ok(())
}

fn assert_income_fields(
    tx: &Transaction,
    family_id: FamilyId,
    member_id: MemberId,
    dest_id: AccountId,
    cat_id: CategoryId,
    now: DateTime<Utc>,
    key: Uuid,
) -> Result<(), DomainError> {
    assert_eq!(tx.id().as_uuid().get_version_num(), 7, "LD-03: UUID v7");
    assert_eq!(tx.family_id(), family_id, "LD-03");
    assert_eq!(tx.recorded_by(), member_id, "LD-03");
    assert_eq!(tx.kind(), TransactionKind::Income, "LD-03");
    assert_eq!(tx.amount(), &positive_usd(250_000)?, "LD-03");
    assert!(tx.destination_amount().is_none(), "LD-03");
    assert!(tx.source_account_id().is_none(), "LD-03");
    assert_eq!(tx.destination_account_id(), Some(dest_id), "LD-03");
    assert_eq!(tx.category_id(), Some(cat_id), "LD-03");
    assert!(tx.amendment_of_id().is_none(), "LD-03");
    assert_eq!(tx.tags(), sample_tags()?.as_slice(), "LD-03");
    assert_eq!(tx.description(), sample_description()?.as_ref(), "LD-03");
    assert_eq!(tx.created_at(), now, "LD-03");
    assert_eq!(tx.idempotency_key(), key, "LD-03");
    assert!(tx.deleted_at().is_none() && !tx.is_deleted(), "LD-03");
    Ok(())
}

fn assert_ld_03_income_default_clock() -> Result<(), DomainError> {
    let member_id = MemberId::new_v4();
    let dest = account_access(member_id, AccountKind::BankAccount, false)?;
    let cat = system_category(CategoryKind::Income, "Salary")?;
    let (tx, events) = record_income_for(
        member_id,
        &CallerSpec {
            role: Role::Owner,
            permissions: &[],
        },
        &dest,
        Some(&cat),
    )?;
    assert_eq!(tx.id().as_uuid().get_version_num(), 7, "LD-03: UUID v7");
    assert_recorded_event(&tx, &events, "LD-03");
    Ok(())
}

fn assert_ld_04_expense_with_category(use_system: bool) -> Result<(), DomainError> {
    let family_id = FamilyId::new_v4();
    let member_id = MemberId::new_v4();
    let src = account_access(member_id, AccountKind::DebitCard, false)?;
    let cat = expense_category(family_id, use_system)?;
    let amount = positive_usd(4_550)?;
    let now = base_time();
    let (tx, events) = Transaction::record_expense_at(
        RecordExpenseParams {
            family_id,
            caller_member_id: member_id,
            caller_role: Role::Member,
            caller_permissions: &[],
            source_account: &src,
            category: Some(&cat),
            amount: amount.clone(),
            tags: sample_tags()?,
            description: sample_description()?,
            occurred_at: now - Duration::minutes(30),
            idempotency_key: Uuid::new_v4(),
        },
        now,
    )?;

    assert_eq!(tx.id().as_uuid().get_version_num(), 7, "LD-04: UUID v7");
    assert_eq!(tx.kind(), TransactionKind::Expense, "LD-04");
    assert_eq!(tx.amount(), &amount, "LD-04");
    assert_eq!(tx.source_account_id(), Some(src.account_id), "LD-04");
    assert!(
        tx.destination_account_id().is_none() && tx.destination_amount().is_none(),
        "LD-04"
    );
    assert_eq!(tx.category_id(), Some(cat.id()), "LD-04");
    assert_eq!(tx.created_at(), now, "LD-04");
    assert!(tx.deleted_at().is_none() && !tx.is_deleted(), "LD-04");
    assert_recorded_event(&tx, &events, "LD-04");
    Ok(())
}

fn assert_ld_04_expense_default_clock() -> Result<(), DomainError> {
    let member_id = MemberId::new_v4();
    let src = account_access(member_id, AccountKind::CreditCard, false)?;
    let cat = system_category(CategoryKind::Expense, "Dining")?;
    let (tx, events) = record_expense_for(
        member_id,
        &CallerSpec {
            role: Role::Member,
            permissions: &[],
        },
        &src,
        Some(&cat),
    )?;
    assert_eq!(tx.id().as_uuid().get_version_num(), 7, "LD-04: UUID v7");
    assert_recorded_event(&tx, &events, "LD-04");
    Ok(())
}

fn assert_ld_05_income_rejects_invalid_categories() -> Result<(), DomainError> {
    let member_id = MemberId::new_v4();
    let dest = account_access(member_id, AccountKind::BankAccount, false)?;
    let expense_cat = system_category(CategoryKind::Expense, "Groceries")?;
    let transfer_cat = system_category(CategoryKind::Transfer, "Internal Transfer")?;
    let caller = CallerSpec {
        role: Role::Member,
        permissions: &[],
    };

    for bad_cat in [None, Some(&expense_cat), Some(&transfer_cat)] {
        let res = record_income_for(member_id, &caller, &dest, bad_cat);
        assert!(
            matches!(res, Err(DomainError::CategoryKindMismatch { .. })),
            "LD-05: Income must reject category {bad_cat:?}, got {res:?}"
        );
    }
    Ok(())
}

fn assert_ld_05_expense_rejects_invalid_categories() -> Result<(), DomainError> {
    let member_id = MemberId::new_v4();
    let src = account_access(member_id, AccountKind::DebitCard, false)?;
    let income_cat = system_category(CategoryKind::Income, "Salary")?;
    let transfer_cat = system_category(CategoryKind::Transfer, "Internal Transfer")?;
    let caller = CallerSpec {
        role: Role::Member,
        permissions: &[],
    };

    for bad_cat in [None, Some(&income_cat), Some(&transfer_cat)] {
        let res = record_expense_for(member_id, &caller, &src, bad_cat);
        assert!(
            matches!(res, Err(DomainError::CategoryKindMismatch { .. })),
            "LD-05: Expense must reject category {bad_cat:?}, got {res:?}"
        );
    }
    Ok(())
}

fn assert_ld_05_transfer_category_rules() -> Result<(), DomainError> {
    let member_id = MemberId::new_v4();
    let src = account_access(member_id, AccountKind::BankAccount, false)?;
    let dst = account_access(member_id, AccountKind::DebitCard, false)?;
    let income_cat = system_category(CategoryKind::Income, "Salary")?;
    let expense_cat = system_category(CategoryKind::Expense, "Groceries")?;
    let transfer_cat = system_category(CategoryKind::Transfer, "Account Transfer")?;

    for bad_cat in [Some(&income_cat), Some(&expense_cat)] {
        let res = Transaction::record_transfer(transfer_params(
            FamilyId::new_v4(),
            member_id,
            Role::Member,
            &[],
            &src,
            &dst,
            bad_cat,
        )?);
        assert!(
            matches!(res, Err(DomainError::CategoryKindMismatch { .. })),
            "LD-05: Transfer must reject non-transfer category"
        );
    }
    for ok_cat in [None, Some(&transfer_cat)] {
        let (tx, events) = Transaction::record_transfer_at(
            transfer_params(
                FamilyId::new_v4(),
                member_id,
                Role::Member,
                &[],
                &src,
                &dst,
                ok_cat,
            )?,
            base_time(),
        )?;
        assert_eq!(tx.kind(), TransactionKind::Transfer, "LD-05");
        assert_eq!(tx.category_id(), ok_cat.map(Category::id), "LD-05");
        assert_recorded_event(&tx, &events, "LD-05");
    }
    Ok(())
}

fn assert_ld_05_cash_withdrawal_category_rules() -> Result<(), DomainError> {
    let member_id = MemberId::new_v4();
    let src = account_access(member_id, AccountKind::DebitCard, false)?;
    let dst = account_access(member_id, AccountKind::Cash, false)?;
    let income_cat = system_category(CategoryKind::Income, "Salary")?;
    let expense_cat = system_category(CategoryKind::Expense, "Groceries")?;
    let transfer_cat = system_category(CategoryKind::Transfer, "ATM Withdrawal")?;

    for bad_cat in [Some(&income_cat), Some(&expense_cat)] {
        let res = Transaction::record_cash_withdrawal(transfer_params(
            FamilyId::new_v4(),
            member_id,
            Role::Member,
            &[],
            &src,
            &dst,
            bad_cat,
        )?);
        assert!(
            matches!(res, Err(DomainError::CategoryKindMismatch { .. })),
            "LD-05: CashWithdrawal must reject non-transfer category"
        );
    }
    for ok_cat in [None, Some(&transfer_cat)] {
        let (tx, events) = Transaction::record_cash_withdrawal(transfer_params(
            FamilyId::new_v4(),
            member_id,
            Role::Member,
            &[],
            &src,
            &dst,
            ok_cat,
        )?)?;
        assert_eq!(tx.kind(), TransactionKind::CashWithdrawal, "LD-05");
        assert_eq!(tx.category_id(), ok_cat.map(Category::id), "LD-05");
        assert_recorded_event(&tx, &events, "LD-05");
    }
    Ok(())
}

fn assert_ld_06_same_account_rejected(kind: AccountKind) -> Result<(), DomainError> {
    let member_id = MemberId::new_v4();
    let acct = account_access(member_id, kind, false)?;
    let expected = Err(DomainError::SameAccountTransfer {
        account_id: acct.account_id,
    });

    let transfer_res = Transaction::record_transfer(transfer_params(
        FamilyId::new_v4(),
        member_id,
        Role::Member,
        &[],
        &acct,
        &acct,
        None,
    )?);
    assert_eq!(transfer_res, expected, "LD-06: transfer same {kind:?}");

    let withdrawal_res = Transaction::record_cash_withdrawal(transfer_params(
        FamilyId::new_v4(),
        member_id,
        Role::Member,
        &[],
        &acct,
        &acct,
        None,
    )?);
    assert_eq!(withdrawal_res, expected, "LD-06: withdrawal same {kind:?}");
    Ok(())
}

fn assert_ld_07_valid_cash_withdrawal(src_kind: AccountKind) -> Result<(), DomainError> {
    let member_id = MemberId::new_v4();
    let src = account_access(member_id, src_kind, false)?;
    let dst = account_access(member_id, AccountKind::Cash, false)?;
    let (tx, events) = Transaction::record_cash_withdrawal_at(
        transfer_params(
            FamilyId::new_v4(),
            member_id,
            Role::Member,
            &[],
            &src,
            &dst,
            None,
        )?,
        base_time(),
    )?;
    assert_eq!(tx.id().as_uuid().get_version_num(), 7, "LD-07: UUID v7");
    assert_eq!(tx.kind(), TransactionKind::CashWithdrawal, "LD-07");
    assert_eq!(tx.source_account_id(), Some(src.account_id), "LD-07");
    assert_eq!(tx.destination_account_id(), Some(dst.account_id), "LD-07");
    assert!(tx.destination_amount().is_none(), "LD-07");
    assert_recorded_event(&tx, &events, "LD-07");
    Ok(())
}

fn assert_ld_07_invalid_destinations_for_source(src_kind: AccountKind) -> Result<(), DomainError> {
    let member_id = MemberId::new_v4();
    for &dst_kind in ALL_ACCOUNT_KINDS {
        if src_kind != AccountKind::Cash && dst_kind == AccountKind::Cash {
            continue;
        }
        let src = account_access(member_id, src_kind, false)?;
        let dst = account_access(member_id, dst_kind, false)?;
        let res = Transaction::record_cash_withdrawal(transfer_params(
            FamilyId::new_v4(),
            member_id,
            Role::Member,
            &[],
            &src,
            &dst,
            None,
        )?);
        assert_eq!(
            res,
            Err(DomainError::InvalidCashWithdrawalAccounts),
            "LD-07: {src_kind:?} -> {dst_kind:?} must fail"
        );
    }
    Ok(())
}

fn assert_ld_08_same_currency_rejects_dest_amount(code: &str) -> Result<(), DomainError> {
    let member_id = MemberId::new_v4();
    let src = account_with_currency(member_id, AccountKind::DebitCard, code)?;
    let dst = account_with_currency(member_id, AccountKind::Cash, code)?;

    for dest_cents in [5_000_i64, 10_000_i64] {
        let transfer_res = Transaction::record_transfer(transfer_params_with_amounts(
            member_id,
            &src,
            &dst,
            positive_money(10_000, code)?,
            Some(positive_money(dest_cents, code)?),
        ));
        assert_eq!(
            transfer_res,
            Err(DomainError::SameCurrencyDestinationForbidden),
            "LD-08: same-currency transfer ({code}) must reject destination_amount"
        );

        let withdrawal_res = Transaction::record_cash_withdrawal(transfer_params_with_amounts(
            member_id,
            &src,
            &dst,
            positive_money(10_000, code)?,
            Some(positive_money(dest_cents, code)?),
        ));
        assert_eq!(
            withdrawal_res,
            Err(DomainError::SameCurrencyDestinationForbidden),
            "LD-08: same-currency withdrawal ({code}) must reject destination_amount"
        );
    }
    Ok(())
}

fn assert_ld_08_same_currency_without_dest_amount_succeeds(code: &str) -> Result<(), DomainError> {
    let member_id = MemberId::new_v4();
    let src = account_with_currency(member_id, AccountKind::BankAccount, code)?;
    let dst = account_with_currency(member_id, AccountKind::Cash, code)?;

    let (transfer_tx, transfer_events) = Transaction::record_transfer_at(
        transfer_params_with_amounts(member_id, &src, &dst, positive_money(5_000, code)?, None),
        base_time(),
    )?;
    assert!(transfer_tx.destination_amount().is_none(), "LD-08");
    assert_recorded_event(&transfer_tx, &transfer_events, "LD-08");

    let (withdrawal_tx, withdrawal_events) = Transaction::record_cash_withdrawal_at(
        transfer_params_with_amounts(member_id, &src, &dst, positive_money(5_000, code)?, None),
        base_time(),
    )?;
    assert!(withdrawal_tx.destination_amount().is_none(), "LD-08");
    assert_recorded_event(&withdrawal_tx, &withdrawal_events, "LD-08");
    Ok(())
}

fn assert_ld_09_missing_destination_amount_rejected() -> Result<(), DomainError> {
    let member_id = MemberId::new_v4();
    let src = account_with_currency(member_id, AccountKind::DebitCard, "MDL")?;
    let dst = account_with_currency(member_id, AccountKind::Cash, "EUR")?;
    let expected = Err(DomainError::CrossCurrencyDestinationRequired);

    let transfer_res = Transaction::record_transfer(transfer_params_with_amounts(
        member_id,
        &src,
        &dst,
        positive_money(195_000, "MDL")?,
        None,
    ));
    assert_eq!(transfer_res, expected, "LD-09: transfer missing dest amt");

    let withdrawal_res = Transaction::record_cash_withdrawal(transfer_params_with_amounts(
        member_id,
        &src,
        &dst,
        positive_money(195_000, "MDL")?,
        None,
    ));
    assert_eq!(
        withdrawal_res, expected,
        "LD-09: withdrawal missing dest amt"
    );
    Ok(())
}

fn assert_ld_09_mismatched_destination_currency_rejected(
    bad_code: &str,
) -> Result<(), DomainError> {
    let member_id = MemberId::new_v4();
    let src = account_with_currency(member_id, AccountKind::DebitCard, "MDL")?;
    let dst = account_with_currency(member_id, AccountKind::Cash, "EUR")?;
    let expected = Err(DomainError::CurrencyMismatch {
        expected: currency("EUR")?,
        actual: currency(bad_code)?,
    });

    let transfer_res = Transaction::record_transfer(transfer_params_with_amounts(
        member_id,
        &src,
        &dst,
        positive_money(195_000, "MDL")?,
        Some(positive_money(10_000, bad_code)?),
    ));
    assert_eq!(
        transfer_res, expected,
        "LD-09: transfer mismatched destination currency {bad_code}"
    );

    let withdrawal_res = Transaction::record_cash_withdrawal(transfer_params_with_amounts(
        member_id,
        &src,
        &dst,
        positive_money(195_000, "MDL")?,
        Some(positive_money(10_000, bad_code)?),
    ));
    assert_eq!(
        withdrawal_res, expected,
        "LD-09: withdrawal mismatched destination currency {bad_code}"
    );
    Ok(())
}

fn assert_ld_09_valid_cross_currency_transfer_and_withdrawal() -> Result<(), DomainError> {
    let member_id = MemberId::new_v4();
    let src = account_with_currency(member_id, AccountKind::BankAccount, "MDL")?;
    let dst = account_with_currency(member_id, AccountKind::Cash, "EUR")?;
    let src_amt = positive_money(195_000, "MDL")?;
    let dst_amt = positive_money(10_000, "EUR")?;

    for (as_withdrawal, expected_kind) in [
        (false, TransactionKind::Transfer),
        (true, TransactionKind::CashWithdrawal),
    ] {
        let params = transfer_params_with_amounts(
            member_id,
            &src,
            &dst,
            src_amt.clone(),
            Some(dst_amt.clone()),
        );
        let (tx, events) = if as_withdrawal {
            Transaction::record_cash_withdrawal_at(params, base_time())?
        } else {
            Transaction::record_transfer_at(params, base_time())?
        };
        assert_cross_currency_tx(&tx, &events, expected_kind, &src, &dst, &src_amt, &dst_amt);
    }
    Ok(())
}

fn assert_cross_currency_tx(
    tx: &Transaction,
    events: &[DomainEvent],
    kind: TransactionKind,
    src: &AccountAccess,
    dst: &AccountAccess,
    src_amt: &PositiveMoney,
    dst_amt: &PositiveMoney,
) {
    assert_eq!(tx.id().as_uuid().get_version_num(), 7, "LD-09: UUID v7");
    assert_eq!(tx.kind(), kind, "LD-09");
    assert_eq!(tx.amount(), src_amt, "LD-09");
    assert_eq!(tx.destination_amount(), Some(dst_amt), "LD-09");
    assert_eq!(tx.source_account_id(), Some(src.account_id), "LD-09");
    assert_eq!(tx.destination_account_id(), Some(dst.account_id), "LD-09");
    assert_recorded_event(tx, events, "LD-09");
}

fn assert_ld_10_implied_rate_on_cross_and_single_currency() -> Result<(), DomainError> {
    let expected_rate = Decimal::from(100) / Decimal::from(1950);
    let transfer = sample_cross_currency_tx("MDL", 195_000, "EUR", 10_000, false)?;
    let withdrawal = sample_cross_currency_tx("MDL", 195_000, "EUR", 10_000, true)?;
    assert_eq!(transfer.implied_rate(), Some(expected_rate), "LD-10");
    assert_eq!(withdrawal.implied_rate(), Some(expected_rate), "LD-10");

    let member_id = MemberId::new_v4();
    let bank = account_access(member_id, AccountKind::BankAccount, false)?;
    let cash = account_access(member_id, AccountKind::Cash, false)?;
    let inc_cat = system_category(CategoryKind::Income, "Salary")?;
    let caller = CallerSpec {
        role: Role::Member,
        permissions: &[],
    };
    let (income, _) = record_income_for(member_id, &caller, &bank, Some(&inc_cat))?;
    let expense = sample_expense_tx(base_time(), Uuid::new_v4())?;
    let (same_transfer, _) = record_transfer_for(member_id, &caller, &bank, &cash)?;
    let (same_withdrawal, _) = record_cash_withdrawal_for(member_id, &caller, &bank, &cash)?;
    let mdl = currency("MDL")?;
    let rates = rate_map(&[
        ("EUR", Decimal::new(1_920, 2)),
        ("USD", Decimal::new(1_800, 2)),
    ])?;

    for tx in [income, expense, same_transfer, same_withdrawal] {
        assert_eq!(tx.implied_rate(), None, "LD-10: single-currency rate");
        assert_eq!(
            tx.fx_spread(&mdl, &rates),
            None,
            "LD-10: single-currency spread"
        );
    }
    Ok(())
}

fn assert_ld_10_fx_spread_source_is_home() -> Result<(), DomainError> {
    let mdl = currency("MDL")?;
    let transfer = sample_cross_currency_tx("MDL", 195_000, "EUR", 10_000, false)?;
    let withdrawal = sample_cross_currency_tx("MDL", 195_000, "EUR", 10_000, true)?;

    let official_1920 = rate_map(&[("EUR", Decimal::new(1_920, 2))])?;
    let official_1980 = rate_map(&[("EUR", Decimal::new(1_980, 2))])?;
    let official_1950 = rate_map(&[("EUR", Decimal::new(1_950, 2))])?;
    let empty_rates = BTreeMap::new();
    let unrelated_rates = rate_map(&[("USD", Decimal::new(1_800, 2))])?;

    for tx in [&transfer, &withdrawal] {
        assert_eq!(
            tx.fx_spread(&mdl, &official_1920),
            Some(signed_money(3_000, "MDL")?),
            "LD-10: 1950 - 1920 = +30.00 MDL"
        );
        assert_eq!(
            tx.fx_spread(&mdl, &official_1980),
            Some(signed_money(-3_000, "MDL")?),
            "LD-10: better-than-official rate gives negative spread -30.00 MDL"
        );
        assert_eq!(
            tx.fx_spread(&mdl, &official_1950),
            Some(signed_money(0, "MDL")?),
            "LD-10: exact official rate gives 0.00 MDL spread"
        );
        assert_eq!(tx.fx_spread(&mdl, &empty_rates), None, "LD-10: empty map");
        assert_eq!(
            tx.fx_spread(&mdl, &unrelated_rates),
            None,
            "LD-10: missing EUR rate"
        );
    }
    Ok(())
}

fn assert_ld_10_fx_spread_dest_is_home() -> Result<(), DomainError> {
    let mdl = currency("MDL")?;
    let tx = sample_cross_currency_tx("EUR", 10_000, "MDL", 190_000, false)?;

    let official_1920 = rate_map(&[("EUR", Decimal::new(1_920, 2))])?;
    let official_1880 = rate_map(&[("EUR", Decimal::new(1_880, 2))])?;
    let empty_rates = BTreeMap::new();

    assert_eq!(
        tx.fx_spread(&mdl, &official_1920),
        Some(signed_money(2_000, "MDL")?),
        "LD-10: 100 EUR @ 19.20 -> 1900 MDL = +20.00 MDL spread"
    );
    assert_eq!(
        tx.fx_spread(&mdl, &official_1880),
        Some(signed_money(-2_000, "MDL")?),
        "LD-10: 100 EUR @ 18.80 -> 1900 MDL = -20.00 MDL spread"
    );
    assert_eq!(
        tx.fx_spread(&mdl, &empty_rates),
        None,
        "LD-10: missing EUR rate when dest is home"
    );
    Ok(())
}

fn assert_ld_10_fx_spread_third_currency_pair() -> Result<(), DomainError> {
    let mdl = currency("MDL")?;
    let loss_tx = sample_cross_currency_tx("EUR", 10_000, "USD", 10_500, false)?;
    let gain_tx = sample_cross_currency_tx("EUR", 10_000, "USD", 10_800, false)?;

    let both_rates = rate_map(&[
        ("EUR", Decimal::new(1_920, 2)),
        ("USD", Decimal::new(1_800, 2)),
    ])?;
    let only_eur = rate_map(&[("EUR", Decimal::new(1_920, 2))])?;
    let only_usd = rate_map(&[("USD", Decimal::new(1_800, 2))])?;

    assert_eq!(
        loss_tx.fx_spread(&mdl, &both_rates),
        Some(signed_money(3_000, "MDL")?),
        "LD-10: 100 EUR (1920 MDL) -> 105 USD (1890 MDL) = +30.00 MDL"
    );
    assert_eq!(
        gain_tx.fx_spread(&mdl, &both_rates),
        Some(signed_money(-2_400, "MDL")?),
        "LD-10: 100 EUR (1920 MDL) -> 108 USD (1944 MDL) = -24.00 MDL"
    );
    assert_eq!(loss_tx.fx_spread(&mdl, &only_eur), None, "LD-10: no USD");
    assert_eq!(loss_tx.fx_spread(&mdl, &only_usd), None, "LD-10: no EUR");
    Ok(())
}

fn assert_ld_11_deleted_refs_on_income() -> Result<(), DomainError> {
    let family_id = FamilyId::new_v4();
    let member_id = MemberId::new_v4();
    let caller = CallerSpec {
        role: Role::Member,
        permissions: &[],
    };
    let deleted_dest = account_access(member_id, AccountKind::BankAccount, true)?;
    let active_dest = account_access(member_id, AccountKind::BankAccount, false)?;
    let active_cat = system_category(CategoryKind::Income, "Salary")?;
    let deleted_cat = custom_category(family_id, CategoryKind::Income, "Old", Some(base_time()))?;

    assert_eq!(
        record_income_for(member_id, &caller, &deleted_dest, Some(&active_cat)),
        Err(DomainError::AccountDeleted {
            account_id: deleted_dest.account_id
        }),
        "LD-11: income deleted destination"
    );
    assert_eq!(
        record_income_for(member_id, &caller, &active_dest, Some(&deleted_cat)),
        Err(DomainError::CategoryDeleted {
            category_id: deleted_cat.id()
        }),
        "LD-11: income deleted category"
    );
    Ok(())
}

fn assert_ld_11_deleted_refs_on_expense() -> Result<(), DomainError> {
    let family_id = FamilyId::new_v4();
    let member_id = MemberId::new_v4();
    let caller = CallerSpec {
        role: Role::Member,
        permissions: &[],
    };
    let deleted_src = account_access(member_id, AccountKind::DebitCard, true)?;
    let active_src = account_access(member_id, AccountKind::DebitCard, false)?;
    let active_cat = system_category(CategoryKind::Expense, "Food")?;
    let mut deleted_cat = custom_category(family_id, CategoryKind::Expense, "Snacks", None)?;
    deleted_cat.soft_delete_at(Role::Member, &[], base_time())?;

    assert_eq!(
        record_expense_for(member_id, &caller, &deleted_src, Some(&active_cat)),
        Err(DomainError::AccountDeleted {
            account_id: deleted_src.account_id
        }),
        "LD-11: expense deleted source"
    );
    assert_eq!(
        record_expense_for(member_id, &caller, &active_src, Some(&deleted_cat)),
        Err(DomainError::CategoryDeleted {
            category_id: deleted_cat.id()
        }),
        "LD-11: expense deleted category"
    );
    Ok(())
}

fn assert_ld_11_deleted_refs_on_transfer() -> Result<(), DomainError> {
    assert_ld_11_two_account_deleted_refs(
        AccountKind::BankAccount,
        AccountKind::DebitCard,
        Transaction::record_transfer,
        "transfer",
    )
}

fn assert_ld_11_deleted_refs_on_cash_withdrawal() -> Result<(), DomainError> {
    assert_ld_11_two_account_deleted_refs(
        AccountKind::DebitCard,
        AccountKind::Cash,
        Transaction::record_cash_withdrawal,
        "withdrawal",
    )
}

fn assert_ld_11_two_account_deleted_refs<F>(
    src_kind: AccountKind,
    dst_kind: AccountKind,
    record_fn: F,
    label: &str,
) -> Result<(), DomainError>
where
    F: Fn(RecordTransferParams<'_>) -> Result<(Transaction, Vec<DomainEvent>), DomainError>,
{
    let family_id = FamilyId::new_v4();
    let member_id = MemberId::new_v4();
    let active_src = account_access(member_id, src_kind, false)?;
    let active_dst = account_access(member_id, dst_kind, false)?;
    let deleted_src = account_access(member_id, src_kind, true)?;
    let deleted_dst = account_access(member_id, dst_kind, true)?;
    let deleted_cat = custom_category(family_id, CategoryKind::Transfer, "Old", Some(base_time()))?;

    let err_src = DomainError::AccountDeleted {
        account_id: deleted_src.account_id,
    };
    let err_dst = DomainError::AccountDeleted {
        account_id: deleted_dst.account_id,
    };
    let err_cat = DomainError::CategoryDeleted {
        category_id: deleted_cat.id(),
    };
    for (src, dst, cat, err, detail) in [
        (&deleted_src, &active_dst, None, err_src, "deleted source"),
        (&active_src, &deleted_dst, None, err_dst, "deleted dest"),
        (&active_src, &active_dst, Some(&deleted_cat), err_cat, "cat"),
    ] {
        let p = transfer_params(family_id, member_id, Role::Member, &[], src, dst, cat)?;
        assert_eq!(record_fn(p), Err(err), "LD-11: {label} {detail}");
    }
    Ok(())
}

fn assert_ld_12_no_record_permission_rejected(caller: &CallerSpec) -> Result<(), DomainError> {
    let member_id = MemberId::new_v4();
    let own_bank = account_access(member_id, AccountKind::BankAccount, false)?;
    let own_cash = account_access(member_id, AccountKind::Cash, false)?;
    let income_cat = system_category(CategoryKind::Income, "Salary")?;
    let expense_cat = system_category(CategoryKind::Expense, "Food")?;
    let expected = Err(DomainError::InsufficientRole { role: caller.role });

    assert_eq!(
        record_income_for(member_id, caller, &own_bank, Some(&income_cat)).map(|_| ()),
        expected,
        "LD-12: no record perm income"
    );
    assert_eq!(
        record_expense_for(member_id, caller, &own_bank, Some(&expense_cat)).map(|_| ()),
        expected,
        "LD-12: no record perm expense"
    );
    assert_eq!(
        record_transfer_for(member_id, caller, &own_bank, &own_cash).map(|_| ()),
        expected,
        "LD-12: no record perm transfer"
    );
    assert_eq!(
        record_cash_withdrawal_for(member_id, caller, &own_bank, &own_cash).map(|_| ()),
        expected,
        "LD-12: no record perm cash withdrawal"
    );
    Ok(())
}

fn assert_ld_12_record_own_succeeds(caller: &CallerSpec) -> Result<(), DomainError> {
    let caller_id = MemberId::new_v4();
    let own_bank = account_access(caller_id, AccountKind::BankAccount, false)?;
    let own_cash = account_access(caller_id, AccountKind::Cash, false)?;
    let income_cat = system_category(CategoryKind::Income, "Allowance")?;
    let expense_cat = system_category(CategoryKind::Expense, "Snacks")?;

    assert!(
        record_income_for(caller_id, caller, &own_bank, Some(&income_cat)).is_ok(),
        "LD-12"
    );
    assert!(
        record_expense_for(caller_id, caller, &own_bank, Some(&expense_cat)).is_ok(),
        "LD-12"
    );
    assert!(
        record_transfer_for(caller_id, caller, &own_bank, &own_cash).is_ok(),
        "LD-12"
    );
    assert!(
        record_cash_withdrawal_for(caller_id, caller, &own_bank, &own_cash).is_ok(),
        "LD-12"
    );
    Ok(())
}

fn assert_ld_12_record_own_rejects_other_member_accounts(
    caller: &CallerSpec,
) -> Result<(), DomainError> {
    let caller_id = MemberId::new_v4();
    let other_id = MemberId::new_v4();
    let own_bank = account_access(caller_id, AccountKind::BankAccount, false)?;
    let own_cash = account_access(caller_id, AccountKind::Cash, false)?;
    let other_bank = account_access(other_id, AccountKind::BankAccount, false)?;
    let other_cash = account_access(other_id, AccountKind::Cash, false)?;
    let income_cat = system_category(CategoryKind::Income, "Allowance")?;
    let expense_cat = system_category(CategoryKind::Expense, "Snacks")?;
    let expected = Err(DomainError::InsufficientRole { role: caller.role });

    assert_eq!(
        record_income_for(caller_id, caller, &other_bank, Some(&income_cat)).map(|_| ()),
        expected,
        "LD-12"
    );
    assert_eq!(
        record_expense_for(caller_id, caller, &other_bank, Some(&expense_cat)).map(|_| ()),
        expected,
        "LD-12"
    );
    for (src, dst) in [
        (&other_bank, &own_cash),
        (&own_bank, &other_cash),
        (&other_bank, &other_cash),
    ] {
        assert_eq!(
            record_transfer_for(caller_id, caller, src, dst).map(|_| ()),
            expected,
            "LD-12"
        );
        assert_eq!(
            record_cash_withdrawal_for(caller_id, caller, src, dst).map(|_| ()),
            expected,
            "LD-12"
        );
    }
    Ok(())
}

fn assert_ld_12_record_any_allowed_on_other_member_accounts(
    caller: &CallerSpec,
) -> Result<(), DomainError> {
    let caller_id = MemberId::new_v4();
    let other_id = MemberId::new_v4();
    let other_bank = account_access(other_id, AccountKind::BankAccount, false)?;
    let other_cash = account_access(other_id, AccountKind::Cash, false)?;
    let income_cat = system_category(CategoryKind::Income, "Salary")?;
    let expense_cat = system_category(CategoryKind::Expense, "Food")?;

    assert!(
        record_income_for(caller_id, caller, &other_bank, Some(&income_cat)).is_ok(),
        "LD-12"
    );
    assert!(
        record_expense_for(caller_id, caller, &other_bank, Some(&expense_cat)).is_ok(),
        "LD-12"
    );
    assert!(
        record_transfer_for(caller_id, caller, &other_bank, &other_cash).is_ok(),
        "LD-12"
    );
    assert!(
        record_cash_withdrawal_for(caller_id, caller, &other_bank, &other_cash).is_ok(),
        "LD-12"
    );
    Ok(())
}

fn assert_ld_18_replay_match_and_normalization() -> Result<(), DomainError> {
    let occurred_at = base_time() + Duration::nanoseconds(123_456_000);
    let tx = sample_expense_tx(occurred_at, Uuid::new_v4())?;
    let baseline = payload_from_transaction(&tx);
    assert_eq!(
        tx.verify_idempotent_replay(&baseline),
        Ok(()),
        "LD-18: exact"
    );

    let mut sub_micro = baseline.clone();
    sub_micro.occurred_at = occurred_at + Duration::nanoseconds(789);
    assert_eq!(
        tx.verify_idempotent_replay(&sub_micro),
        Ok(()),
        "LD-18: sub-us"
    );

    let mut scaled_amount = baseline;
    scaled_amount.amount = PositiveMoney::new(Decimal::new(500, 1), usd()?)?;
    assert_eq!(
        tx.verify_idempotent_replay(&scaled_amount),
        Ok(()),
        "LD-18: scale"
    );
    Ok(())
}

fn assert_ld_18_expense_field_conflicts() -> Result<(), DomainError> {
    let key = Uuid::new_v4();
    let tx = sample_expense_tx(base_time(), key)?;
    let baseline = payload_from_transaction(&tx);
    for (field, candidate) in expense_conflict_candidates(&baseline)? {
        assert_eq!(
            tx.verify_idempotent_replay(&candidate),
            Err(DomainError::IdempotencyConflict {
                idempotency_key: key
            }),
            "LD-18: conflict on {field}"
        );
    }
    Ok(())
}

fn expense_conflict_candidates(
    base: &TransactionIdempotencyPayload,
) -> Result<Vec<(&'static str, TransactionIdempotencyPayload)>, DomainError> {
    let mut amount = base.clone();
    amount.amount = positive_usd(6_000)?;
    let mut kind = base.clone();
    kind.kind = TransactionKind::Income;
    let mut source = base.clone();
    source.source_account_id = Some(AccountId::new_v4());
    let mut category = base.clone();
    category.category_id = Some(CategoryId::new_v4());
    let mut tags = base.clone();
    tags.tags = vec![Tag::try_new("different")?];
    let mut desc = base.clone();
    desc.description = None;
    let mut time = base.clone();
    time.occurred_at += Duration::seconds(1);
    Ok(vec![
        ("amount", amount),
        ("kind", kind),
        ("source", source),
        ("category", category),
        ("tags", tags),
        ("desc", desc),
        ("time", time),
    ])
}

fn assert_ld_18_transfer_replay_and_conflicts() -> Result<(), DomainError> {
    let member_id = MemberId::new_v4();
    let src = account_access(member_id, AccountKind::BankAccount, false)?;
    let dst = account_access(member_id, AccountKind::Cash, false)?;
    let (tx, _) = Transaction::record_cash_withdrawal(transfer_params(
        FamilyId::new_v4(),
        member_id,
        Role::Member,
        &[],
        &src,
        &dst,
        None,
    )?)?;
    let baseline = payload_from_transaction(&tx);
    assert_eq!(
        tx.verify_idempotent_replay(&baseline),
        Ok(()),
        "LD-18: replay"
    );

    let expected = Err(DomainError::IdempotencyConflict {
        idempotency_key: tx.idempotency_key(),
    });
    let mut bad_dest = baseline.clone();
    bad_dest.destination_account_id = Some(AccountId::new_v4());
    assert_eq!(
        tx.verify_idempotent_replay(&bad_dest),
        expected,
        "LD-18: dest"
    );

    let mut bad_dest_amount = baseline;
    bad_dest_amount.destination_amount = Some(positive_usd(1_000)?);
    assert_eq!(
        tx.verify_idempotent_replay(&bad_dest_amount),
        expected,
        "LD-18: destination_amount"
    );
    Ok(())
}

fn assert_ld_18_derive_reversal_key_properties() {
    let family_a = FamilyId::new_v4();
    let family_b = FamilyId::new_v4();
    let key_1 = Uuid::new_v4();
    let key_2 = Uuid::new_v4();

    let derived_a1 = derive_reversal_idempotency_key(family_a, key_1);
    let derived_a1_repeat = derive_reversal_idempotency_key(family_a, key_1);
    let derived_b1 = derive_reversal_idempotency_key(family_b, key_1);
    let derived_a2 = derive_reversal_idempotency_key(family_a, key_2);

    assert_eq!(derived_a1, derived_a1_repeat, "LD-18: deterministic");
    assert_ne!(derived_a1, key_1, "LD-18: distinct from original key");
    assert_ne!(
        derived_a1, derived_b1,
        "LD-18: domain-separated by family_id"
    );
    assert_ne!(derived_a1, derived_a2, "LD-18: distinct for distinct keys");
    assert_ne!(
        derive_reversal_idempotency_key(family_a, Uuid::nil()),
        Uuid::nil(),
        "LD-18: distinct from nil key"
    );
}

fn sample_expense_tx(occurred_at: DateTime<Utc>, key: Uuid) -> Result<Transaction, DomainError> {
    let member_id = MemberId::new_v4();
    let src = account_access(member_id, AccountKind::DebitCard, false)?;
    let cat = system_category(CategoryKind::Expense, "Groceries")?;
    let (tx, _) = Transaction::record_expense_at(
        RecordExpenseParams {
            family_id: FamilyId::new_v4(),
            caller_member_id: member_id,
            caller_role: Role::Member,
            caller_permissions: &[],
            source_account: &src,
            category: Some(&cat),
            amount: positive_usd(5_000)?,
            tags: sample_tags()?,
            description: sample_description()?,
            occurred_at,
            idempotency_key: key,
        },
        base_time(),
    )?;
    Ok(tx)
}

fn income_category(family_id: FamilyId, use_system: bool) -> Result<Category, DomainError> {
    if use_system {
        return system_category(CategoryKind::Income, "Salary");
    }
    custom_category(family_id, CategoryKind::Income, "Bonus", None)
}

fn expense_category(family_id: FamilyId, use_system: bool) -> Result<Category, DomainError> {
    if use_system {
        return system_category(CategoryKind::Expense, "Groceries");
    }
    custom_category(family_id, CategoryKind::Expense, "Coffee", None)
}

fn payload_from_transaction(tx: &Transaction) -> TransactionIdempotencyPayload {
    TransactionIdempotencyPayload {
        recorded_by: tx.recorded_by(),
        kind: tx.kind(),
        amount: tx.amount().clone(),
        destination_amount: tx.destination_amount().cloned(),
        source_account_id: tx.source_account_id(),
        destination_account_id: tx.destination_account_id(),
        category_id: tx.category_id(),
        tags: tx.tags().to_vec(),
        description: tx.description().cloned(),
        occurred_at: tx.occurred_at(),
    }
}

fn transfer_params<'a>(
    family_id: FamilyId,
    caller_member_id: MemberId,
    caller_role: Role,
    caller_permissions: &'a [Permission],
    source_account: &'a AccountAccess,
    destination_account: &'a AccountAccess,
    category: Option<&'a Category>,
) -> Result<RecordTransferParams<'a>, DomainError> {
    Ok(RecordTransferParams {
        family_id,
        caller_member_id,
        caller_role,
        caller_permissions,
        source_account,
        destination_account,
        category,
        amount: positive_usd(10_000)?,
        destination_amount: None,
        tags: vec![],
        description: None,
        occurred_at: base_time(),
        idempotency_key: Uuid::new_v4(),
    })
}

fn record_income_for(
    caller_member_id: MemberId,
    caller: &CallerSpec,
    dest: &AccountAccess,
    cat: Option<&Category>,
) -> Result<(Transaction, Vec<DomainEvent>), DomainError> {
    Transaction::record_income(RecordIncomeParams {
        family_id: FamilyId::new_v4(),
        caller_member_id,
        caller_role: caller.role,
        caller_permissions: caller.permissions,
        destination_account: dest,
        category: cat,
        amount: positive_usd(5_000)?,
        tags: vec![],
        description: None,
        occurred_at: base_time(),
        idempotency_key: Uuid::new_v4(),
    })
}

fn record_expense_for(
    caller_member_id: MemberId,
    caller: &CallerSpec,
    src: &AccountAccess,
    cat: Option<&Category>,
) -> Result<(Transaction, Vec<DomainEvent>), DomainError> {
    Transaction::record_expense(RecordExpenseParams {
        family_id: FamilyId::new_v4(),
        caller_member_id,
        caller_role: caller.role,
        caller_permissions: caller.permissions,
        source_account: src,
        category: cat,
        amount: positive_usd(2_000)?,
        tags: vec![],
        description: None,
        occurred_at: base_time(),
        idempotency_key: Uuid::new_v4(),
    })
}

fn record_transfer_for(
    caller_member_id: MemberId,
    caller: &CallerSpec,
    src: &AccountAccess,
    dst: &AccountAccess,
) -> Result<(Transaction, Vec<DomainEvent>), DomainError> {
    Transaction::record_transfer(transfer_params(
        FamilyId::new_v4(),
        caller_member_id,
        caller.role,
        caller.permissions,
        src,
        dst,
        None,
    )?)
}

fn record_cash_withdrawal_for(
    caller_member_id: MemberId,
    caller: &CallerSpec,
    src: &AccountAccess,
    dst: &AccountAccess,
) -> Result<(Transaction, Vec<DomainEvent>), DomainError> {
    let params: RecordCashWithdrawalParams<'_> = transfer_params(
        FamilyId::new_v4(),
        caller_member_id,
        caller.role,
        caller.permissions,
        src,
        dst,
        None,
    )?;
    Transaction::record_cash_withdrawal(params)
}

fn transfer_params_with_amounts<'a>(
    caller_member_id: MemberId,
    source_account: &'a AccountAccess,
    destination_account: &'a AccountAccess,
    amount: PositiveMoney,
    destination_amount: Option<PositiveMoney>,
) -> RecordTransferParams<'a> {
    RecordTransferParams {
        family_id: FamilyId::new_v4(),
        caller_member_id,
        caller_role: Role::Member,
        caller_permissions: &[],
        source_account,
        destination_account,
        category: None,
        amount,
        destination_amount,
        tags: vec![],
        description: None,
        occurred_at: base_time(),
        idempotency_key: Uuid::new_v4(),
    }
}

fn sample_cross_currency_tx(
    src_code: &str,
    src_cents: i64,
    dst_code: &str,
    dst_cents: i64,
    as_withdrawal: bool,
) -> Result<Transaction, DomainError> {
    let member_id = MemberId::new_v4();
    let src = account_with_currency(member_id, AccountKind::BankAccount, src_code)?;
    let dst = account_with_currency(member_id, AccountKind::Cash, dst_code)?;
    let params = transfer_params_with_amounts(
        member_id,
        &src,
        &dst,
        positive_money(src_cents, src_code)?,
        Some(positive_money(dst_cents, dst_code)?),
    );
    let (tx, _) = if as_withdrawal {
        Transaction::record_cash_withdrawal_at(params, base_time())?
    } else {
        Transaction::record_transfer_at(params, base_time())?
    };
    Ok(tx)
}

fn assert_recorded_event(tx: &Transaction, events: &[DomainEvent], rule: &str) {
    assert_eq!(
        events,
        &[DomainEvent::TransactionRecorded {
            family_id: tx.family_id(),
            transaction_id: tx.id(),
            recorded_by: tx.recorded_by(),
            kind: tx.kind(),
            amount: tx.amount().clone(),
            destination_amount: tx.destination_amount().cloned(),
            source_account_id: tx.source_account_id(),
            destination_account_id: tx.destination_account_id(),
            category_id: tx.category_id(),
            amendment_of_id: tx.amendment_of_id(),
            occurred_at: tx.occurred_at(),
        }],
        "{rule}: expected exact [DomainEvent::TransactionRecorded]"
    );
}

fn assert_ld_13_amend_expense_and_replay_check() -> Result<(), DomainError> {
    let (member_id, src, cat, original) = fixture_expense(5_000)?;
    let amend_now = base_time() + Duration::hours(1);
    let key = Uuid::new_v4();
    let params = amend_expense_params(
        &original,
        false,
        member_id,
        &MEMBER_CALLER,
        &src,
        Some(&cat),
        positive_usd(6_500)?,
        key,
    )?;

    let (pair, events) = Transaction::amend_at(params, amend_now)?;
    assert!(
        original.deleted_at().is_none() && !original.is_deleted(),
        "LD-13: original remains active"
    );
    assert_ld_13_expense_reversal(&original, &pair, member_id, src.account_id, amend_now, key)?;
    assert_ld_13_expense_corrected(
        &original,
        &pair.corrected,
        member_id,
        src.account_id,
        cat.id(),
        amend_now,
        key,
    )?;
    assert_amend_events(&original, &pair, member_id, &events, "LD-13");
    assert_amend_replay_checks(&original, &pair.corrected, key)
}

fn assert_ld_13_expense_reversal(
    original: &Transaction,
    pair: &AmendedPair,
    caller_id: MemberId,
    account_id: AccountId,
    now: DateTime<Utc>,
    key: Uuid,
) -> Result<(), DomainError> {
    let expected_rev_key = derive_reversal_idempotency_key(original.family_id(), key);
    let rev = &pair.reversal;
    assert_eq!(rev.id().as_uuid().get_version_num(), 7, "LD-13");
    assert_eq!(pair.corrected.id().as_uuid().get_version_num(), 7, "LD-13");
    assert!(rev.id() < pair.corrected.id(), "LD-13: ordering");
    assert_eq!(rev.kind(), TransactionKind::Reversal, "LD-13");
    assert_eq!(rev.source_account_id(), None, "LD-13");
    assert_eq!(rev.destination_account_id(), Some(account_id), "LD-13");
    assert_eq!(rev.amount(), &positive_usd(5_000)?, "LD-13");
    assert_eq!(rev.destination_amount(), None, "LD-13");
    assert_eq!(rev.category_id(), original.category_id(), "LD-13");
    assert_eq!(rev.amendment_of_id(), Some(original.id()), "LD-13");
    assert_eq!(rev.idempotency_key(), expected_rev_key, "LD-13");
    assert_ne!(rev.idempotency_key(), key, "LD-13");
    assert_eq!(rev.created_at(), now, "LD-13");
    assert_eq!(rev.recorded_by(), caller_id, "LD-13");
    assert!(rev.deleted_at().is_none(), "LD-13");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn assert_ld_13_expense_corrected(
    original: &Transaction,
    corrected: &Transaction,
    caller_id: MemberId,
    account_id: AccountId,
    category_id: CategoryId,
    now: DateTime<Utc>,
    key: Uuid,
) -> Result<(), DomainError> {
    assert_eq!(corrected.kind(), TransactionKind::Expense, "LD-13");
    assert_eq!(corrected.source_account_id(), Some(account_id), "LD-13");
    assert_eq!(corrected.destination_account_id(), None, "LD-13");
    assert_eq!(corrected.amount(), &positive_usd(6_500)?, "LD-13");
    assert_eq!(corrected.destination_amount(), None, "LD-13");
    assert_eq!(corrected.category_id(), Some(category_id), "LD-13");
    assert_eq!(corrected.amendment_of_id(), Some(original.id()), "LD-13");
    assert_eq!(corrected.idempotency_key(), key, "LD-13");
    assert_eq!(corrected.created_at(), now, "LD-13");
    assert_eq!(corrected.recorded_by(), caller_id, "LD-13");
    assert!(corrected.deleted_at().is_none(), "LD-13");
    Ok(())
}

fn assert_amend_replay_checks(
    original: &Transaction,
    corrected: &Transaction,
    key: Uuid,
) -> Result<(), DomainError> {
    let baseline = payload_from_transaction(corrected);
    assert_eq!(
        corrected.verify_amendment_replay(original.id(), &baseline),
        Ok(()),
        "LD-13: exact amendment replay"
    );

    let conflict = Err(DomainError::IdempotencyConflict {
        idempotency_key: key,
    });
    assert_eq!(
        corrected.verify_amendment_replay(TransactionId::now_v7(), &baseline),
        conflict,
        "LD-13: different target original id must conflict"
    );

    let mut changed = baseline;
    changed.amount = positive_usd(7_000)?;
    assert_eq!(
        corrected.verify_amendment_replay(original.id(), &changed),
        conflict,
        "LD-13: modified corrected amount must conflict"
    );
    Ok(())
}

fn assert_ld_13_amend_income_reverses_destination_to_source() -> Result<(), DomainError> {
    let member_id = MemberId::new_v4();
    let dest = account_access(member_id, AccountKind::BankAccount, false)?;
    let cat = system_category(CategoryKind::Income, "Salary")?;
    let (original, _) = record_income_for(member_id, &MEMBER_CALLER, &dest, Some(&cat))?;
    let now = base_time() + Duration::minutes(15);
    let (pair, events) = Transaction::amend_at(
        AmendTransactionParams {
            original: &original,
            is_already_amended: false,
            original_accounts: std::slice::from_ref(&dest),
            caller_member_id: member_id,
            caller_role: Role::Member,
            caller_permissions: &[],
            corrected_kind: TransactionKind::Income,
            source_account: None,
            destination_account: Some(&dest),
            category: Some(&cat),
            amount: positive_usd(7_500)?,
            destination_amount: None,
            tags: vec![],
            description: None,
            occurred_at: base_time(),
            idempotency_key: Uuid::new_v4(),
        },
        now,
    )?;
    assert_ld_13_income_reversal(&original, &pair, member_id, dest.account_id, &events);
    Ok(())
}

fn assert_ld_13_income_reversal(
    original: &Transaction,
    pair: &AmendedPair,
    member_id: MemberId,
    dest_id: AccountId,
    events: &[DomainEvent],
) {
    let rev = &pair.reversal;
    assert!(original.deleted_at().is_none(), "LD-13: income original");
    assert_eq!(rev.kind(), TransactionKind::Reversal, "LD-13");
    assert_eq!(rev.source_account_id(), Some(dest_id), "LD-13");
    assert_eq!(rev.destination_account_id(), None, "LD-13");
    assert_eq!(rev.amount(), original.amount(), "LD-13");
    assert_eq!(rev.category_id(), original.category_id(), "LD-13");
    assert_eq!(rev.amendment_of_id(), Some(original.id()), "LD-13");
    assert!(rev.id() < pair.corrected.id(), "LD-13");
    assert_amend_events(original, pair, member_id, events, "LD-13");
}

fn assert_ld_13_amend_default_clock() -> Result<(), DomainError> {
    let (member_id, src, cat, original) = fixture_expense(5_000)?;
    let key = Uuid::new_v4();
    let params = amend_expense_params(
        &original,
        false,
        member_id,
        &MEMBER_CALLER,
        &src,
        Some(&cat),
        positive_usd(6_000)?,
        key,
    )?;

    let (pair, events) = Transaction::amend(params)?;
    assert_eq!(pair.reversal.id().as_uuid().get_version_num(), 7, "LD-13");
    assert_eq!(pair.corrected.id().as_uuid().get_version_num(), 7, "LD-13");
    assert!(pair.reversal.id() < pair.corrected.id(), "LD-13");
    assert_amend_events(&original, &pair, member_id, &events, "LD-13");
    Ok(())
}

fn assert_ld_13_amend_rejects_deleted_account_and_category() -> Result<(), DomainError> {
    let (member_id, active_src, active_cat, original) = fixture_expense(5_000)?;
    let deleted_src = account_access(member_id, AccountKind::DebitCard, true)?;
    let deleted_cat = custom_category(
        original.family_id(),
        CategoryKind::Expense,
        "Archived",
        Some(base_time()),
    )?;
    let ts = base_time() + Duration::minutes(5);
    let bad_acct = DomainError::AccountDeleted {
        account_id: deleted_src.account_id,
    };
    let bad_cat = DomainError::CategoryDeleted {
        category_id: deleted_cat.id(),
    };
    for (acct, cat, expected, label) in [
        (&deleted_src, &active_cat, bad_acct, "deleted account"),
        (&active_src, &deleted_cat, bad_cat, "deleted category"),
    ] {
        let p = amend_expense_params(
            &original,
            false,
            member_id,
            &MEMBER_CALLER,
            acct,
            Some(cat),
            positive_usd(6_500)?,
            Uuid::new_v4(),
        )?;
        assert_eq!(
            Transaction::amend_at(p, ts),
            Err(expected),
            "LD-13: {label}"
        );
    }
    Ok(())
}

fn assert_ld_14_cross_currency_amend(as_withdrawal: bool) -> Result<(), DomainError> {
    let member_id = MemberId::new_v4();
    let src = account_with_currency(member_id, AccountKind::BankAccount, "MDL")?;
    let dst = account_with_currency(member_id, AccountKind::Cash, "EUR")?;
    let (original, kind) = record_cross_currency_fixture(member_id, &src, &dst, as_withdrawal)?;
    let key = Uuid::new_v4();
    let now = base_time() + Duration::hours(2);

    let orig_accounts = [src.clone(), dst.clone()];
    let (pair, events) = Transaction::amend_at(
        AmendTransactionParams {
            original: &original,
            is_already_amended: false,
            original_accounts: &orig_accounts,
            caller_member_id: member_id,
            caller_role: Role::Member,
            caller_permissions: &[],
            corrected_kind: kind,
            source_account: Some(&src),
            destination_account: Some(&dst),
            category: None,
            amount: positive_money(198_000, "MDL")?,
            destination_amount: Some(positive_money(10_000, "EUR")?),
            tags: vec![],
            description: None,
            occurred_at: base_time(),
            idempotency_key: key,
        },
        now,
    )?;

    assert_ld_14_pair(&original, &pair, kind, &src, &dst, key)?;
    assert_amend_events(&original, &pair, member_id, &events, "LD-14");
    Ok(())
}

fn assert_ld_14_pair(
    original: &Transaction,
    pair: &AmendedPair,
    kind: TransactionKind,
    src: &AccountAccess,
    dst: &AccountAccess,
    key: Uuid,
) -> Result<(), DomainError> {
    assert_ld_14_reversal(original, pair, src, dst, key)?;
    assert_ld_14_corrected(original, &pair.corrected, kind, src, dst, key)
}

fn assert_ld_14_reversal(
    original: &Transaction,
    pair: &AmendedPair,
    src: &AccountAccess,
    dst: &AccountAccess,
    key: Uuid,
) -> Result<(), DomainError> {
    let rev = &pair.reversal;
    assert!(original.deleted_at().is_none(), "LD-14");
    assert!(rev.id() < pair.corrected.id(), "LD-14");
    assert_eq!(rev.id().as_uuid().get_version_num(), 7, "LD-14");
    assert_eq!(pair.corrected.id().as_uuid().get_version_num(), 7, "LD-14");
    assert_eq!(rev.kind(), TransactionKind::Reversal, "LD-14");
    assert_eq!(rev.source_account_id(), Some(dst.account_id), "LD-14");
    assert_eq!(rev.destination_account_id(), Some(src.account_id), "LD-14");
    assert_eq!(rev.amount(), &positive_money(10_000, "EUR")?, "LD-14");
    assert_eq!(
        rev.destination_amount(),
        Some(&positive_money(195_000, "MDL")?),
        "LD-14"
    );
    assert_eq!(rev.category_id(), None, "LD-14");
    assert_eq!(rev.amendment_of_id(), Some(original.id()), "LD-14");
    assert_eq!(
        rev.idempotency_key(),
        derive_reversal_idempotency_key(original.family_id(), key),
        "LD-14"
    );
    Ok(())
}

fn assert_ld_14_corrected(
    original: &Transaction,
    corrected: &Transaction,
    kind: TransactionKind,
    src: &AccountAccess,
    dst: &AccountAccess,
    key: Uuid,
) -> Result<(), DomainError> {
    assert_eq!(corrected.kind(), kind, "LD-14");
    assert_eq!(corrected.source_account_id(), Some(src.account_id), "LD-14");
    assert_eq!(
        corrected.destination_account_id(),
        Some(dst.account_id),
        "LD-14"
    );
    assert_eq!(
        corrected.amount(),
        &positive_money(198_000, "MDL")?,
        "LD-14"
    );
    assert_eq!(
        corrected.destination_amount(),
        Some(&positive_money(10_000, "EUR")?),
        "LD-14"
    );
    assert_eq!(corrected.amendment_of_id(), Some(original.id()), "LD-14");
    assert_eq!(corrected.idempotency_key(), key, "LD-14");
    Ok(())
}

fn assert_ld_15_rejects_reversal_target() -> Result<(), DomainError> {
    let (member_id, src, cat, original) = fixture_expense(5_000)?;
    let (pair, _) = Transaction::amend_at(
        amend_expense_params(
            &original,
            false,
            member_id,
            &MEMBER_CALLER,
            &src,
            Some(&cat),
            positive_usd(6_500)?,
            Uuid::new_v4(),
        )?,
        base_time() + Duration::minutes(10),
    )?;

    for is_already_amended in [false, true] {
        let p = amend_expense_params(
            &pair.reversal,
            is_already_amended,
            member_id,
            &MEMBER_CALLER,
            &src,
            Some(&cat),
            positive_usd(7_000)?,
            Uuid::new_v4(),
        )?;
        let res = Transaction::amend_at(p, base_time() + Duration::minutes(20));
        assert_eq!(
            res,
            Err(DomainError::CannotAmendReversal),
            "LD-15: cannot amend Reversal (is_already_amended={is_already_amended})"
        );
    }
    Ok(())
}

fn assert_ld_15_rejects_already_amended_target() -> Result<(), DomainError> {
    let (member_id, src, cat, original) = fixture_expense(5_000)?;
    let p = amend_expense_params(
        &original,
        true,
        member_id,
        &MEMBER_CALLER,
        &src,
        Some(&cat),
        positive_usd(6_500)?,
        Uuid::new_v4(),
    )?;
    let res = Transaction::amend_at(p, base_time() + Duration::minutes(10));
    assert_eq!(
        res,
        Err(DomainError::TransactionAlreadyAmended {
            transaction_id: original.id()
        }),
        "LD-15: already-amended target must fail"
    );
    Ok(())
}

fn assert_ld_15_rejects_soft_deleted_target() -> Result<(), DomainError> {
    let (member_id, src, cat, mut original) = fixture_expense(5_000)?;
    original.soft_delete_at(
        member_id,
        Role::Member,
        &[],
        false,
        std::slice::from_ref(&src),
        base_time(),
    )?;
    let p = amend_expense_params(
        &original,
        false,
        member_id,
        &MEMBER_CALLER,
        &src,
        Some(&cat),
        positive_usd(6_500)?,
        Uuid::new_v4(),
    )?;
    let res = Transaction::amend_at(p, base_time() + Duration::minutes(10));
    assert_eq!(
        res,
        Err(DomainError::TransactionDeleted {
            transaction_id: original.id()
        }),
        "LD-15: soft-deleted target must fail"
    );
    Ok(())
}

fn assert_ld_16_soft_delete_active_variants() -> Result<(), DomainError> {
    let member_id = MemberId::new_v4();
    let bank = account_access(member_id, AccountKind::BankAccount, false)?;
    let cash = account_access(member_id, AccountKind::Cash, false)?;
    let inc_cat = system_category(CategoryKind::Income, "Salary")?;
    let exp_cat = system_category(CategoryKind::Expense, "Food")?;
    let delete_ts = base_time() + Duration::hours(3);

    let txs = [
        record_income_for(member_id, &MEMBER_CALLER, &bank, Some(&inc_cat))?.0,
        record_expense_for(member_id, &MEMBER_CALLER, &bank, Some(&exp_cat))?.0,
        record_transfer_for(member_id, &MEMBER_CALLER, &bank, &cash)?.0,
        record_cash_withdrawal_for(member_id, &MEMBER_CALLER, &bank, &cash)?.0,
    ];

    let orig_accounts = [bank.clone(), cash.clone()];
    for mut tx in txs {
        let events =
            tx.soft_delete_at(member_id, Role::Member, &[], false, &orig_accounts, delete_ts)?;
        assert_eq!(tx.deleted_at(), Some(delete_ts), "LD-16");
        assert!(tx.is_deleted(), "LD-16");
        assert_deleted_event(&tx, member_id, delete_ts, &events, "LD-16");
    }
    Ok(())
}

fn assert_ld_16_soft_delete_default_clock() -> Result<(), DomainError> {
    let (member_id, src, _, mut tx) = fixture_expense(5_000)?;
    let events = tx.soft_delete(member_id, Role::Owner, &[], false, &[src])?;
    assert!(tx.is_deleted(), "LD-16: default clock");
    let deleted_ts = tx.deleted_at().ok_or(DomainError::TransactionDeleted {
        transaction_id: tx.id(),
    })?;
    assert_deleted_event(&tx, member_id, deleted_ts, &events, "LD-16");
    Ok(())
}

fn assert_ld_16_soft_delete_rejects_invalid_states() -> Result<(), DomainError> {
    let (member_id, src, cat, mut original) = fixture_expense(5_000)?;
    let (mut pair, _) = Transaction::amend_at(
        amend_expense_params(
            &original,
            false,
            member_id,
            &MEMBER_CALLER,
            &src,
            Some(&cat),
            positive_usd(6_500)?,
            Uuid::new_v4(),
        )?,
        base_time() + Duration::minutes(5),
    )?;
    let ts = base_time() + Duration::minutes(10);

    let rev_res = pair.reversal.soft_delete_at(
        member_id,
        Role::Owner,
        &[],
        false,
        std::slice::from_ref(&src),
        ts,
    );
    assert_eq!(rev_res, Err(DomainError::CannotAmendReversal), "LD-16");
    assert!(pair.reversal.deleted_at().is_none(), "LD-16");

    let amended_res = original.soft_delete_at(
        member_id,
        Role::Owner,
        &[],
        true,
        std::slice::from_ref(&src),
        ts,
    );
    assert_eq!(
        amended_res,
        Err(DomainError::TransactionAlreadyAmended {
            transaction_id: original.id()
        }),
        "LD-16: already amended"
    );
    assert!(original.deleted_at().is_none(), "LD-16");
    assert_ld_16_rejects_second_delete(&mut original, member_id, &src, ts)
}

fn assert_ld_16_rejects_second_delete(
    tx: &mut Transaction,
    member_id: MemberId,
    src: &AccountAccess,
    first_ts: DateTime<Utc>,
) -> Result<(), DomainError> {
    tx.soft_delete_at(
        member_id,
        Role::Owner,
        &[],
        false,
        std::slice::from_ref(src),
        first_ts,
    )?;
    let second = tx.soft_delete_at(
        member_id,
        Role::Owner,
        &[],
        false,
        std::slice::from_ref(src),
        first_ts + Duration::minutes(5),
    );
    assert_eq!(
        second,
        Err(DomainError::TransactionDeleted {
            transaction_id: tx.id()
        }),
        "LD-16: already deleted"
    );
    assert_eq!(tx.deleted_at(), Some(first_ts), "LD-16: keep original ts");
    Ok(())
}

fn assert_ld_17_other_member_rejected(caller: &CallerSpec) -> Result<(), DomainError> {
    let (_m1, m1_acct, cat, mut original) = fixture_expense(5_000)?;
    let m2 = MemberId::new_v4();
    let m2_acct = account_access(m2, AccountKind::DebitCard, false)?;
    let expected = Err(DomainError::InsufficientRole { role: caller.role });
    let now = base_time() + Duration::minutes(5);

    for acct in [&m2_acct, &m1_acct] {
        let mut p = amend_expense_params(
            &original,
            false,
            m2,
            caller,
            acct,
            Some(&cat),
            positive_usd(6_500)?,
            Uuid::new_v4(),
        )?;
        p.original_accounts = std::slice::from_ref(&m1_acct);
        assert_eq!(
            Transaction::amend_at(p, now).map(|_| ()),
            expected,
            "LD-17: M2 amend rejected for {:?}",
            caller.role
        );
    }

    let del_res = original
        .soft_delete_at(m2, caller.role, caller.permissions, false, &[m1_acct], now)
        .map(|_| ());
    assert_eq!(del_res, expected, "LD-17: M2 soft_delete rejected");
    assert!(original.deleted_at().is_none(), "LD-17: no mutation");
    Ok(())
}

fn assert_ld_17_own_recorder_succeeds(caller: &CallerSpec) -> Result<(), DomainError> {
    let (m1, m1_acct, cat, mut original) = fixture_expense(5_000)?;
    let m2_acct = account_access(MemberId::new_v4(), AccountKind::DebitCard, false)?;
    let now = base_time() + Duration::minutes(5);
    let ok_p = amend_expense_params(
        &original,
        false,
        m1,
        caller,
        &m1_acct,
        Some(&cat),
        positive_usd(6_500)?,
        Uuid::new_v4(),
    )?;
    let (pair, events) = Transaction::amend_at(ok_p, now)?;
    assert_eq!(pair.reversal.recorded_by(), m1, "LD-17");
    assert_amend_events(&original, &pair, m1, &events, "LD-17");

    let mut bad_p = amend_expense_params(
        &original,
        false,
        m1,
        caller,
        &m2_acct,
        Some(&cat),
        positive_usd(6_500)?,
        Uuid::new_v4(),
    )?;
    bad_p.original_accounts = std::slice::from_ref(&m1_acct);
    assert_eq!(
        Transaction::amend_at(bad_p, now).map(|_| ()),
        Err(DomainError::InsufficientRole { role: caller.role }),
        "LD-17: own recorder cannot amend onto M2's account"
    );
    let del_events = original.soft_delete_at(
        m1,
        caller.role,
        caller.permissions,
        false,
        &[m1_acct],
        now,
    )?;
    assert_eq!(original.deleted_at(), Some(now), "LD-17: own soft_delete");
    assert_deleted_event(&original, m1, now, &del_events, "LD-17");
    Ok(())
}

fn assert_ld_17_no_permission_own_recorder_rejected(
    caller: &CallerSpec,
) -> Result<(), DomainError> {
    let (m1, m1_acct, cat, mut original) = fixture_expense(5_000)?;
    let expected = Err(DomainError::InsufficientRole { role: caller.role });
    let now = base_time() + Duration::minutes(5);

    let p = amend_expense_params(
        &original,
        false,
        m1,
        caller,
        &m1_acct,
        Some(&cat),
        positive_usd(6_500)?,
        Uuid::new_v4(),
    )?;
    assert_eq!(
        Transaction::amend_at(p, now).map(|_| ()),
        expected,
        "LD-17: no-perm own amend rejected"
    );

    let del_res = original
        .soft_delete_at(m1, caller.role, caller.permissions, false, &[m1_acct], now)
        .map(|_| ());
    assert_eq!(del_res, expected, "LD-17: no-perm own soft_delete rejected");
    assert!(original.deleted_at().is_none(), "LD-17");
    Ok(())
}

fn assert_ld_17_record_any_succeeds_for_other_member(
    caller: &CallerSpec,
) -> Result<(), DomainError> {
    let (_m1, m1_acct, cat, mut original) = fixture_expense(5_000)?;
    let m2 = MemberId::new_v4();
    let now = base_time() + Duration::minutes(5);

    let p = amend_expense_params(
        &original,
        false,
        m2,
        caller,
        &m1_acct,
        Some(&cat),
        positive_usd(6_500)?,
        Uuid::new_v4(),
    )?;
    let (pair, events) = Transaction::amend_at(p, now)?;
    assert_eq!(pair.reversal.recorded_by(), m2, "LD-17");
    assert_eq!(pair.corrected.recorded_by(), m2, "LD-17");
    assert_amend_events(&original, &pair, m2, &events, "LD-17");

    let del_events = original.soft_delete_at(
        m2,
        caller.role,
        caller.permissions,
        false,
        &[m1_acct],
        now,
    )?;
    assert_eq!(
        original.deleted_at(),
        Some(now),
        "LD-17: record-any soft_delete"
    );
    assert_deleted_event(&original, m2, now, &del_events, "LD-17");
    Ok(())
}

fn fixture_expense(
    cents: i64,
) -> Result<(MemberId, AccountAccess, Category, Transaction), DomainError> {
    let family_id = FamilyId::new_v4();
    let member_id = MemberId::new_v4();
    let src = account_access(member_id, AccountKind::DebitCard, false)?;
    let cat = system_category(CategoryKind::Expense, "Groceries")?;
    let (tx, _) = Transaction::record_expense_at(
        RecordExpenseParams {
            family_id,
            caller_member_id: member_id,
            caller_role: Role::Member,
            caller_permissions: &[],
            source_account: &src,
            category: Some(&cat),
            amount: positive_usd(cents)?,
            tags: sample_tags()?,
            description: sample_description()?,
            occurred_at: base_time(),
            idempotency_key: Uuid::new_v4(),
        },
        base_time(),
    )?;
    Ok((member_id, src, cat, tx))
}

fn record_cross_currency_fixture(
    member_id: MemberId,
    src: &AccountAccess,
    dst: &AccountAccess,
    as_withdrawal: bool,
) -> Result<(Transaction, TransactionKind), DomainError> {
    let params = transfer_params_with_amounts(
        member_id,
        src,
        dst,
        positive_money(195_000, "MDL")?,
        Some(positive_money(10_000, "EUR")?),
    );
    if as_withdrawal {
        let (tx, _) = Transaction::record_cash_withdrawal_at(params, base_time())?;
        return Ok((tx, TransactionKind::CashWithdrawal));
    }
    let (tx, _) = Transaction::record_transfer_at(params, base_time())?;
    Ok((tx, TransactionKind::Transfer))
}

#[allow(clippy::too_many_arguments)]
fn amend_expense_params<'a>(
    original: &'a Transaction,
    is_already_amended: bool,
    caller_member_id: MemberId,
    caller: &'a CallerSpec,
    source_account: &'a AccountAccess,
    category: Option<&'a Category>,
    amount: PositiveMoney,
    idempotency_key: Uuid,
) -> Result<AmendTransactionParams<'a>, DomainError> {
    Ok(AmendTransactionParams {
        original,
        is_already_amended,
        original_accounts: std::slice::from_ref(source_account),
        caller_member_id,
        caller_role: caller.role,
        caller_permissions: caller.permissions,
        corrected_kind: TransactionKind::Expense,
        source_account: Some(source_account),
        destination_account: None,
        category,
        amount,
        destination_amount: None,
        tags: sample_tags()?,
        description: sample_description()?,
        occurred_at: base_time(),
        idempotency_key,
    })
}

fn assert_amend_events(
    original: &Transaction,
    pair: &AmendedPair,
    caller_id: MemberId,
    events: &[DomainEvent],
    rule: &str,
) {
    assert_eq!(events.len(), 2, "{rule}: expected 2 events on amend");
    assert_eq!(
        events[0],
        DomainEvent::TransactionReversed {
            family_id: original.family_id(),
            reversal_transaction_id: pair.reversal.id(),
            corrected_transaction_id: pair.corrected.id(),
            amendment_of_id: original.id(),
            original_kind: original.kind(),
            category_id: original.category_id(),
            source_account_id: pair.reversal.source_account_id(),
            destination_account_id: pair.reversal.destination_account_id(),
            amount: pair.reversal.amount().clone(),
            destination_amount: pair.reversal.destination_amount().cloned(),
            original_occurred_at: original.occurred_at(),
            corrected_occurred_at: pair.corrected.occurred_at(),
            reversed_by: caller_id,
            occurred_at: original.occurred_at(),
        },
        "{rule}: unexpected first event"
    );
    assert_recorded_event(&pair.corrected, &events[1..2], rule);
}

fn assert_deleted_event(
    tx: &Transaction,
    caller_id: MemberId,
    now: DateTime<Utc>,
    events: &[DomainEvent],
    rule: &str,
) {
    assert_eq!(
        events,
        &[DomainEvent::TransactionDeleted {
            family_id: tx.family_id(),
            transaction_id: tx.id(),
            kind: tx.kind(),
            amount: tx.amount().clone(),
            destination_amount: tx.destination_amount().cloned(),
            category_id: tx.category_id(),
            source_account_id: tx.source_account_id(),
            destination_account_id: tx.destination_account_id(),
            original_occurred_at: tx.occurred_at(),
            deleted_by: caller_id,
            occurred_at: now,
        }],
        "{rule}: expected exact [DomainEvent::TransactionDeleted]"
    );
}

fn assert_ld_19_reversal_dating_and_category() -> Result<(), DomainError> {
    let family_id = FamilyId::new_v4();
    let member_id = MemberId::new_v4();
    let src = account_access(member_id, AccountKind::DebitCard, false)?;
    let cat = system_category(CategoryKind::Expense, "Groceries")?;
    let oct_15 = utc_rfc3339("2026-10-15T12:00:00Z")?;
    let nov_03 = utc_rfc3339("2026-11-03T08:00:00Z")?;
    let amend_now = utc_rfc3339("2026-11-05T10:00:00Z")?;

    let (original, _) = Transaction::record_expense_at(
        RecordExpenseParams {
            family_id,
            caller_member_id: member_id,
            caller_role: Role::Member,
            caller_permissions: &[],
            source_account: &src,
            category: Some(&cat),
            amount: positive_usd(10_000)?,
            tags: vec![],
            description: None,
            occurred_at: oct_15,
            idempotency_key: Uuid::new_v4(),
        },
        oct_15,
    )?;

    let (pair, _) = Transaction::amend_at(
        AmendTransactionParams {
            original: &original,
            is_already_amended: false,
            original_accounts: std::slice::from_ref(&src),
            caller_member_id: member_id,
            caller_role: Role::Member,
            caller_permissions: &[],
            corrected_kind: TransactionKind::Expense,
            source_account: Some(&src),
            destination_account: None,
            category: Some(&cat),
            amount: positive_usd(6_000)?,
            destination_amount: None,
            tags: vec![],
            description: None,
            occurred_at: nov_03,
            idempotency_key: Uuid::new_v4(),
        },
        amend_now,
    )?;

    assert_eq!(pair.reversal.occurred_at(), oct_15, "LD-19");
    assert_eq!(pair.reversal.category_id(), Some(cat.id()), "LD-19");
    assert_eq!(pair.corrected.occurred_at(), nov_03, "LD-19");
    assert_eq!(pair.reversal.created_at(), amend_now, "LD-19");
    assert_eq!(pair.corrected.created_at(), amend_now, "LD-19");
    Ok(())
}

fn assert_ld_20_backdated_record_accepted() -> Result<(), DomainError> {
    let family_id = FamilyId::new_v4();
    let member_id = MemberId::new_v4();
    let src = account_access(member_id, AccountKind::DebitCard, false)?;
    let cat = system_category(CategoryKind::Expense, "Groceries")?;
    let backdated = utc_rfc3339("2026-08-20T10:00:00Z")?;
    let now = utc_rfc3339("2026-12-02T09:00:00Z")?;

    let (tx, _) = Transaction::record_expense_at(
        RecordExpenseParams {
            family_id,
            caller_member_id: member_id,
            caller_role: Role::Member,
            caller_permissions: &[],
            source_account: &src,
            category: Some(&cat),
            amount: positive_usd(4_200)?,
            tags: vec![],
            description: None,
            occurred_at: backdated,
            idempotency_key: Uuid::new_v4(),
        },
        now,
    )?;
    assert_eq!(tx.occurred_at(), backdated, "LD-20");
    assert_eq!(tx.created_at(), now, "LD-20");
    Ok(())
}

fn assert_ld_21_own_account_check_on_amend_and_delete(
    caller: &CallerSpec,
) -> Result<(), DomainError> {
    let m1 = MemberId::new_v4();
    let m2 = MemberId::new_v4();
    let m1_acct = account_access(m1, AccountKind::DebitCard, false)?;
    let m2_acct = account_access(m2, AccountKind::DebitCard, false)?;
    let cat = system_category(CategoryKind::Expense, "Food")?;
    let now = base_time();

    let (mut foreign_acct_tx, _) = Transaction::record_expense_at(
        RecordExpenseParams {
            family_id: FamilyId::new_v4(),
            caller_member_id: m1,
            caller_role: Role::Member,
            caller_permissions: &[],
            source_account: &m2_acct,
            category: Some(&cat),
            amount: positive_usd(3_000)?,
            tags: vec![],
            description: None,
            occurred_at: now,
            idempotency_key: Uuid::new_v4(),
        },
        now,
    )?;

    let mut bad_amend = amend_expense_params(
        &foreign_acct_tx,
        false,
        m1,
        caller,
        &m1_acct,
        Some(&cat),
        positive_usd(3_500)?,
        Uuid::new_v4(),
    )?;
    bad_amend.original_accounts = std::slice::from_ref(&m2_acct);
    assert_eq!(
        Transaction::amend_at(bad_amend, now).map(|_| ()),
        Err(DomainError::InsufficientRole { role: caller.role }),
        "LD-21: RecordOwnTransactions cannot amend tx touching M2's account"
    );

    let bad_del = foreign_acct_tx
        .soft_delete_at(m1, caller.role, caller.permissions, false, &[m2_acct], now)
        .map(|_| ());
    assert_eq!(
        bad_del,
        Err(DomainError::InsufficientRole { role: caller.role }),
        "LD-21: RecordOwnTransactions cannot delete tx touching M2's account"
    );

    let (mut own_acct_tx, _) = Transaction::record_expense_at(
        RecordExpenseParams {
            family_id: FamilyId::new_v4(),
            caller_member_id: m1,
            caller_role: caller.role,
            caller_permissions: caller.permissions,
            source_account: &m1_acct,
            category: Some(&cat),
            amount: positive_usd(3_000)?,
            tags: vec![],
            description: None,
            occurred_at: now,
            idempotency_key: Uuid::new_v4(),
        },
        now,
    )?;
    let ok_amend = amend_expense_params(
        &own_acct_tx,
        false,
        m1,
        caller,
        &m1_acct,
        Some(&cat),
        positive_usd(3_500)?,
        Uuid::new_v4(),
    )?;
    assert!(Transaction::amend_at(ok_amend, now).is_ok(), "LD-21");
    assert!(
        own_acct_tx
            .soft_delete_at(m1, caller.role, caller.permissions, false, &[m1_acct], now)
            .is_ok(),
        "LD-21"
    );
    Ok(())
}

fn assert_ld_21_record_any_unaffected(caller: &CallerSpec) -> Result<(), DomainError> {
    let m1 = MemberId::new_v4();
    let m2 = MemberId::new_v4();
    let m2_acct = account_access(m2, AccountKind::DebitCard, false)?;
    let cat = system_category(CategoryKind::Expense, "Food")?;
    let now = base_time();
    let (mut tx, _) = Transaction::record_expense_at(
        RecordExpenseParams {
            family_id: FamilyId::new_v4(),
            caller_member_id: m1,
            caller_role: Role::Member,
            caller_permissions: &[],
            source_account: &m2_acct,
            category: Some(&cat),
            amount: positive_usd(3_000)?,
            tags: vec![],
            description: None,
            occurred_at: now,
            idempotency_key: Uuid::new_v4(),
        },
        now,
    )?;
    let ok_amend = amend_expense_params(
        &tx,
        false,
        m1,
        caller,
        &m2_acct,
        Some(&cat),
        positive_usd(3_500)?,
        Uuid::new_v4(),
    )?;
    assert!(Transaction::amend_at(ok_amend, now).is_ok(), "LD-21");
    assert!(
        tx.soft_delete_at(m1, caller.role, caller.permissions, false, &[m2_acct], now)
            .is_ok(),
        "LD-21"
    );
    Ok(())
}

fn assert_ld_22_different_member_replay_conflicts() -> Result<(), DomainError> {
    let key = Uuid::new_v4();
    let tx = sample_expense_tx(base_time(), key)?;
    let mut payload = payload_from_transaction(&tx);
    assert_eq!(tx.verify_idempotent_replay(&payload), Ok(()), "LD-22");

    let other_member = MemberId::new_v4();
    payload.recorded_by = other_member;
    assert_eq!(
        tx.verify_idempotent_replay(&payload),
        Err(DomainError::IdempotencyConflict {
            idempotency_key: key
        }),
        "LD-22: different member replay on record must conflict"
    );

    let (m1, src, cat, original) = fixture_expense(5_000)?;
    let amend_key = Uuid::new_v4();
    let (pair, _) = Transaction::amend_at(
        amend_expense_params(
            &original,
            false,
            m1,
            &MEMBER_CALLER,
            &src,
            Some(&cat),
            positive_usd(6_500)?,
            amend_key,
        )?,
        base_time(),
    )?;
    let mut amend_payload = payload_from_transaction(&pair.corrected);
    assert_eq!(
        pair.corrected
            .verify_amendment_replay(original.id(), &amend_payload),
        Ok(()),
        "LD-22"
    );
    amend_payload.recorded_by = other_member;
    assert_eq!(
        pair.corrected
            .verify_amendment_replay(original.id(), &amend_payload),
        Err(DomainError::IdempotencyConflict {
            idempotency_key: amend_key
        }),
        "LD-22: different member replay on amend must conflict"
    );
    Ok(())
}

fn assert_ld_23_enriched_event_payloads() -> Result<(), DomainError> {
    let member_id = MemberId::new_v4();
    let src = account_access(member_id, AccountKind::DebitCard, false)?;
    let cat = system_category(CategoryKind::Expense, "Groceries")?;
    let oct_15 = utc_rfc3339("2026-10-15T12:00:00Z")?;
    let nov_03 = utc_rfc3339("2026-11-03T08:00:00Z")?;
    let now = utc_rfc3339("2026-11-05T10:00:00Z")?;

    let (mut tx, _) = Transaction::record_expense_at(
        RecordExpenseParams {
            family_id: FamilyId::new_v4(),
            caller_member_id: member_id,
            caller_role: Role::Member,
            caller_permissions: &[],
            source_account: &src,
            category: Some(&cat),
            amount: positive_usd(10_000)?,
            tags: vec![],
            description: None,
            occurred_at: oct_15,
            idempotency_key: Uuid::new_v4(),
        },
        oct_15,
    )?;

    let (pair, amend_events) = Transaction::amend_at(
        AmendTransactionParams {
            original: &tx,
            is_already_amended: false,
            original_accounts: std::slice::from_ref(&src),
            caller_member_id: member_id,
            caller_role: Role::Member,
            caller_permissions: &[],
            corrected_kind: TransactionKind::Expense,
            source_account: Some(&src),
            destination_account: None,
            category: Some(&cat),
            amount: positive_usd(6_000)?,
            destination_amount: None,
            tags: vec![],
            description: None,
            occurred_at: nov_03,
            idempotency_key: Uuid::new_v4(),
        },
        now,
    )?;
    assert_amend_events(&tx, &pair, member_id, &amend_events, "LD-23");

    let del_events = tx.soft_delete_at(member_id, Role::Member, &[], false, &[src], now)?;
    assert_deleted_event(&tx, member_id, now, &del_events, "LD-23");
    Ok(())
}

fn assert_ld_24_watermark_timestamps_use_now() -> Result<(), DomainError> {
    let member_id = MemberId::new_v4();
    let src = account_access(member_id, AccountKind::DebitCard, false)?;
    let cat = system_category(CategoryKind::Expense, "Groceries")?;
    let business_date = utc_rfc3339("2026-08-10T14:00:00Z")?;
    let now_raw = utc_rfc3339("2026-12-02T09:00:00Z")? + Duration::nanoseconds(654_321_999);
    let now_norm = utc_rfc3339("2026-12-02T09:00:00Z")? + Duration::microseconds(654_321);

    let (mut tx, _) = Transaction::record_expense_at(
        RecordExpenseParams {
            family_id: FamilyId::new_v4(),
            caller_member_id: member_id,
            caller_role: Role::Member,
            caller_permissions: &[],
            source_account: &src,
            category: Some(&cat),
            amount: positive_usd(2_500)?,
            tags: vec![],
            description: None,
            occurred_at: business_date,
            idempotency_key: Uuid::new_v4(),
        },
        now_raw,
    )?;
    assert_eq!(tx.created_at(), now_norm, "LD-24: record created_at");
    assert_eq!(tx.occurred_at(), business_date, "LD-24");

    let amend_raw = now_raw + Duration::minutes(10);
    let amend_norm = now_norm + Duration::minutes(10);
    let (pair, _) = Transaction::amend_at(
        amend_expense_params(
            &tx,
            false,
            member_id,
            &MEMBER_CALLER,
            &src,
            Some(&cat),
            positive_usd(3_000)?,
            Uuid::new_v4(),
        )?,
        amend_raw,
    )?;
    assert_eq!(pair.reversal.created_at(), amend_norm, "LD-24: reversal");
    assert_eq!(pair.corrected.created_at(), amend_norm, "LD-24: corrected");

    let del_raw = now_raw + Duration::minutes(20);
    let del_norm = now_norm + Duration::minutes(20);
    tx.soft_delete_at(member_id, Role::Member, &[], false, &[src], del_raw)?;
    assert_eq!(tx.deleted_at(), Some(del_norm), "LD-24: deleted_at");
    Ok(())
}

fn utc_rfc3339(ts: &str) -> Result<DateTime<Utc>, DomainError> {
    DateTime::parse_from_rfc3339(ts)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| DomainError::InvariantViolation {
            message: e.to_string(),
        })
}
