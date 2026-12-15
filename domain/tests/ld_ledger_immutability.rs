//! Blind spec-backed conformance tests for `backend/specs/domain/ledger-immutability.md`
//! (`LD-01`..`LD-28`).

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, NaiveDate, SubsecRound, Utc};
use rust_decimal::Decimal;
use uuid::Uuid;

use domain::accounts::AccountKind;
use domain::errors::DomainError;
use domain::events::DomainEvent;
use domain::ledger::{
    AccountAccess, AmendTransactionParams, AmendedPair, Category, CategoryIcon, CategoryKind,
    CategoryName, CategoryParams, CreateCategoryParams, LedgerError, LedgerEvent,
    RecordCashWithdrawalParams, RecordExpenseParams, RecordGoalContributionTxParams,
    RecordIncomeParams, RecordLoanPaymentTxParams, RecordTransferParams, Tag, Transaction,
    TransactionCapabilities, TransactionDescription, TransactionIdempotencyPayload,
    TransactionKind, TransactionParams, TransactionSource, UpdateCategoryParams,
    derive_goal_contribution_idempotency_key, derive_goal_contribution_reversal_idempotency_key,
    derive_loan_payment_idempotency_key, derive_recurring_record_idempotency_key,
    derive_reversal_idempotency_key, loan_payment_occurred_at,
};
use domain::shared_kernel::{
    AccountId, CategoryId, CurrencyCode, FamilyActor, FamilyId, GoalContributionId, GoalId,
    GuestPermission, HexColor, LoanPaymentId, MemberId, PositiveMoney, RecurringPaymentRecordId,
    Role, SignedMoney, TransactionId,
};

#[derive(Debug)]
struct CallerSpec {
    role: Role,
    permissions: &'static [GuestPermission],
}

impl CallerSpec {
    fn actor(&self, member_id: MemberId) -> FamilyActor {
        FamilyActor::new(member_id, self.role, self.permissions)
    }
}

const MEMBER_CALLER: CallerSpec = CallerSpec {
    role: Role::Member,
    permissions: &[],
};

const OWNER_CALLER: CallerSpec = CallerSpec {
    role: Role::Owner,
    permissions: &[],
};

const VIEW_ALL_GUEST_CALLER: CallerSpec = CallerSpec {
    role: Role::Guest,
    permissions: &[GuestPermission::ViewAllTransactions],
};

/// Caller matrix of `LD-26`: Owner, Member, Child, Guest with `RecordOwn` / `RecordAny` /
/// `ViewAll` / no flags.
const LD_26_CALLERS: &[CallerSpec] = &[
    CallerSpec {
        role: Role::Owner,
        permissions: &[],
    },
    CallerSpec {
        role: Role::Member,
        permissions: &[],
    },
    CallerSpec {
        role: Role::Child,
        permissions: &[],
    },
    CallerSpec {
        role: Role::Guest,
        permissions: &[GuestPermission::RecordOwnTransactions],
    },
    CallerSpec {
        role: Role::Guest,
        permissions: &[GuestPermission::RecordAnyTransaction],
    },
    CallerSpec {
        role: Role::Guest,
        permissions: &[GuestPermission::ViewAllTransactions],
    },
    CallerSpec {
        role: Role::Guest,
        permissions: &[],
    },
];

const NO_CAPABILITIES: TransactionCapabilities = TransactionCapabilities {
    can_amend: false,
    can_delete: false,
};

const FULL_CAPABILITIES: TransactionCapabilities = TransactionCapabilities {
    can_amend: true,
    can_delete: true,
};

/// Shape of an existing ledger row used by the `LD-21` / `LD-25`..`LD-27` fixtures.
#[derive(Debug, Clone, Copy)]
enum RowKind {
    Expense,
    Income,
    Transfer,
    /// Produced by amending an `Expense`.
    Reversal,
    /// Built with `Transaction::reconstitute` (no public record constructor).
    LoanPayment,
}

const LD_26_ROW_KINDS: [RowKind; 5] = [
    RowKind::Expense,
    RowKind::Income,
    RowKind::Transfer,
    RowKind::Reversal,
    RowKind::LoanPayment,
];

/// How the last touched account of a row appears in the `touched_accounts` list, relative to
/// the caller (`LD-26`). Other touched accounts are always active and owned by the caller.
#[derive(Debug, Clone, Copy)]
enum Ownership {
    Own,
    Other,
    OwnDeleted,
    MissingFromList,
}

const LD_26_OWNERSHIPS: [Ownership; 4] = [
    Ownership::Own,
    Ownership::Other,
    Ownership::OwnDeleted,
    Ownership::MissingFromList,
];

/// Caller identity plus role/permissions acting on an existing row.
#[derive(Debug, Clone, Copy)]
struct Actor<'a> {
    id: MemberId,
    spec: &'a CallerSpec,
}

#[derive(Debug, Clone, Copy)]
struct Ld26Case {
    kind: RowKind,
    deleted: bool,
    is_already_amended: bool,
    ownership: Ownership,
    caller: &'static CallerSpec,
    recorder_is_caller: bool,
}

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
        permissions: &[GuestPermission::RecordAnyTransaction],
    },
    CallerSpec {
        role: Role::Child,
        permissions: &[],
    },
    CallerSpec {
        role: Role::Guest,
        permissions: &[GuestPermission::RecordOwnTransactions],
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
        permissions: &[GuestPermission::RecordAnyTransaction],
    },
    CallerSpec {
        role: Role::Guest,
        permissions: &[
            GuestPermission::RecordAnyTransaction,
            GuestPermission::RecordOwnTransactions,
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
        permissions: &[GuestPermission::RecordAnyTransaction],
    },
    CallerSpec {
        role: Role::Guest,
        permissions: &[],
    },
    CallerSpec {
        role: Role::Guest,
        permissions: &[GuestPermission::RecordOwnTransactions],
    },
    CallerSpec {
        role: Role::Guest,
        permissions: &[GuestPermission::ViewAllTransactions],
    },
    CallerSpec {
        role: Role::Guest,
        permissions: &[
            GuestPermission::ViewBudget,
            GuestPermission::ManageOwnAccounts,
        ],
    },
];

const RECORD_OWN_ONLY_CALLERS: &[CallerSpec] = &[
    CallerSpec {
        role: Role::Child,
        permissions: &[],
    },
    CallerSpec {
        role: Role::Child,
        permissions: &[GuestPermission::RecordAnyTransaction],
    },
    CallerSpec {
        role: Role::Guest,
        permissions: &[GuestPermission::RecordOwnTransactions],
    },
    CallerSpec {
        role: Role::Guest,
        permissions: &[
            GuestPermission::RecordOwnTransactions,
            GuestPermission::ViewAllTransactions,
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
        permissions: &[GuestPermission::ViewAllTransactions],
    },
    CallerSpec {
        role: Role::Guest,
        permissions: &[GuestPermission::ViewAllAccounts],
    },
    CallerSpec {
        role: Role::Guest,
        permissions: &[GuestPermission::ManageOwnAccounts],
    },
    CallerSpec {
        role: Role::Guest,
        permissions: &[GuestPermission::ViewBudget, GuestPermission::ViewReports],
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
fn ld_19_amend_reversal_keeps_original_business_date_and_category() {
    assert_ld_19_reversal_dates_and_category().unwrap();
}

#[test]
fn ld_20_backdated_records_succeed_without_closed_period_check() {
    assert_ld_20_backdated_records().unwrap();
}

#[test]
fn ld_22_replay_by_different_member_conflicts() {
    assert_ld_22_record_replay_by_other_member().unwrap();
    assert_ld_22_amendment_replay_by_other_member().unwrap();
}

#[test]
fn ld_23_deleted_and_reversed_events_carry_watermark_payload() {
    assert_ld_23_deleted_event_payload().unwrap();
    assert_ld_23_reversed_event_payload().unwrap();
}

#[test]
fn ld_24_created_and_deleted_at_equal_now_truncated_to_microseconds() {
    assert_ld_24_record_created_at().unwrap();
    assert_ld_24_amend_created_at().unwrap();
    assert_ld_24_soft_delete_deleted_at().unwrap();
}

#[test]
fn ld_21_record_own_amend_and_soft_delete_require_ownership_of_every_touched_account() {
    for caller in RECORD_OWN_ONLY_CALLERS {
        assert_ld_21_other_owned_source_rejected(caller).unwrap();
        assert_ld_21_all_own_accounts_succeed(caller).unwrap();
        assert_ld_21_own_soft_deleted_account_counts_as_owned(caller).unwrap();
        assert_ld_21_transfer_with_one_foreign_leg_rejected(caller).unwrap();
        assert_ld_21_missing_touched_account_fails_closed(caller).unwrap();
    }
    for caller in RECORD_ANY_CALLERS {
        assert_ld_21_record_any_unaffected_by_account_ownership(caller).unwrap();
    }
}

#[test]
fn ld_25_capabilities_for_reports_exact_amend_and_delete_flags() {
    assert_ld_25_a_reversal_row().unwrap();
    assert_ld_25_b_soft_deleted_row().unwrap();
    assert_ld_25_c_already_amended_row().unwrap();
    for caller in RECORD_OWN_ONLY_CALLERS {
        assert_ld_25_d_e_f_record_own_account_ownership(caller).unwrap();
        assert_ld_25_g_row_recorded_by_other_member(caller).unwrap();
    }
    for caller in RECORD_ANY_CALLERS {
        assert_ld_25_h_record_any_caller(caller).unwrap();
    }
    assert_ld_25_i_view_all_guest().unwrap();
    assert_ld_25_j_loan_payment_owner().unwrap();
}

#[test]
fn ld_26_capabilities_for_agrees_with_soft_delete_and_amend_guards() {
    let cases = ld_26_cases();
    assert_eq!(cases.len(), 5 * 2 * 2 * 4 * 7 * 2, "LD-26: full matrix");
    for case in cases {
        assert_ld_26_case(case).unwrap();
    }
}

#[test]
fn ld_27_loan_payment_rejects_amend_and_soft_delete_for_every_caller() {
    for caller in RECORD_ANY_CALLERS.iter().chain(RECORD_OWN_ONLY_CALLERS) {
        assert_ld_27_own_loan_payment_immutable(caller).unwrap();
    }
    for caller in RECORD_ANY_CALLERS {
        assert_ld_27_other_members_loan_payment_immutable(caller).unwrap();
    }
    assert_ld_27_default_clock_amend_rejected().unwrap();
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
    let expected = Err(DomainError::Ledger(
        LedgerError::CannotModifySystemCategory {
            category_id: cat.id(),
        },
    ));

    let actor = caller.actor(MemberId::new_v4());
    assert!(cat.is_system() && cat.family_id().is_none(), "LD-01");
    let update_res = cat.update(UpdateCategoryParams {
        actor,
        name: CategoryName::try_new("Renamed System")?,
        icon: None,
        color: None,
    });
    assert_eq!(update_res, expected, "LD-01: update by {:?}", caller.role);
    assert_eq!(cat, before, "LD-01: rejected update must not mutate state");

    let del_res = cat.soft_delete(actor);
    assert_eq!(del_res, expected, "LD-01: soft_delete by {:?}", caller.role);

    let del_at_res = cat.soft_delete_at(actor, base_time());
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
    let actor = caller.actor(MemberId::new_v4());
    let mut cat = Category::create_custom(CreateCategoryParams {
        family_id,
        actor,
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
        actor,
        name: new_name.clone(),
        icon: None,
        color: Some(HexColor::try_new("#112233")?),
    })?;
    assert!(update_events.is_empty(), "LD-02");
    assert_eq!(cat.name(), &new_name, "LD-02");
    assert!(cat.icon().is_none(), "LD-02");

    let deleted_ts = base_time() + Duration::hours(1);
    let del_events = cat.soft_delete_at(actor, deleted_ts)?;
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
    let events = cat.soft_delete(caller.actor(MemberId::new_v4()))?;
    assert!(events.is_empty(), "LD-02");
    assert!(cat.is_deleted() && cat.deleted_at().is_some(), "LD-02");
    Ok(())
}

fn assert_ld_02_unauthorized_category_create_rejected(
    caller: &CallerSpec,
) -> Result<(), DomainError> {
    let create_res = Category::create_custom(CreateCategoryParams {
        family_id: FamilyId::new_v4(),
        actor: caller.actor(MemberId::new_v4()),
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

    let actor = caller.actor(MemberId::new_v4());
    let upd_res = cat.update(UpdateCategoryParams {
        actor,
        name: CategoryName::try_new("Edited")?,
        icon: None,
        color: None,
    });
    assert_eq!(upd_res, expected, "LD-02: update");
    assert_eq!(cat, before, "LD-02: rejected update must not mutate state");

    assert_eq!(cat.soft_delete(actor), expected, "LD-02: soft_delete");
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
        actor: FamilyActor::new(member_id, Role::Member, &[]),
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
            actor: FamilyActor::new(member_id, Role::Member, &[]),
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
            Err(DomainError::Ledger(
                LedgerError::InvalidCashWithdrawalAccounts
            )),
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
            Err(DomainError::Ledger(
                LedgerError::SameCurrencyDestinationForbidden
            )),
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
            Err(DomainError::Ledger(
                LedgerError::SameCurrencyDestinationForbidden
            )),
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
    let expected = Err(DomainError::Ledger(
        LedgerError::CrossCurrencyDestinationRequired,
    ));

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
    deleted_cat.soft_delete_at(FamilyActor::new(member_id, Role::Member, &[]), base_time())?;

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
            actor: FamilyActor::new(member_id, Role::Member, &[]),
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
    caller_permissions: &'a [GuestPermission],
    source_account: &'a AccountAccess,
    destination_account: &'a AccountAccess,
    category: Option<&'a Category>,
) -> Result<RecordTransferParams<'a>, DomainError> {
    Ok(RecordTransferParams {
        family_id,
        actor: FamilyActor::new(caller_member_id, caller_role, caller_permissions),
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
        actor: caller.actor(caller_member_id),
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
        actor: caller.actor(caller_member_id),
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
        actor: FamilyActor::new(caller_member_id, Role::Member, &[]),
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
        &[DomainEvent::Ledger(LedgerEvent::TransactionRecorded {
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
        })],
        "{rule}: expected exact [DomainEvent::Ledger(LedgerEvent::TransactionRecorded)]"
    );
}

fn assert_ld_13_amend_expense_and_replay_check() -> Result<(), DomainError> {
    let (member_id, src, cat, original) = fixture_expense(5_000)?;
    let amend_now = base_time() + Duration::hours(1);
    let key = Uuid::new_v4();
    let params = amend_expense_params(
        &original,
        false,
        std::slice::from_ref(&src),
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
    assert_eq!(rev.category_id(), original.category_id(), "LD-13/LD-19");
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
            actor: FamilyActor::new(member_id, Role::Member, &[]),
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
    assert_eq!(rev.category_id(), original.category_id(), "LD-13/LD-19");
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
        std::slice::from_ref(&src),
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
            std::slice::from_ref(&active_src),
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

    let (pair, events) = Transaction::amend_at(
        AmendTransactionParams {
            original: &original,
            is_already_amended: false,
            original_accounts: &[src.clone(), dst.clone()],
            actor: FamilyActor::new(member_id, Role::Member, &[]),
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
    assert_eq!(rev.category_id(), original.category_id(), "LD-14/LD-19");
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
            std::slice::from_ref(&src),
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
            std::slice::from_ref(&src),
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
            Err(DomainError::Ledger(LedgerError::CannotAmendReversal)),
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
        std::slice::from_ref(&src),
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
        Err(DomainError::Ledger(
            LedgerError::TransactionAlreadyAmended {
                transaction_id: original.id()
            }
        )),
        "LD-15: already-amended target must fail"
    );
    Ok(())
}

fn assert_ld_15_rejects_soft_deleted_target() -> Result<(), DomainError> {
    let (member_id, src, cat, mut original) = fixture_expense(5_000)?;
    original.soft_delete_at(
        FamilyActor::new(member_id, Role::Member, &[]),
        false,
        std::slice::from_ref(&src),
        base_time(),
    )?;
    let p = amend_expense_params(
        &original,
        false,
        std::slice::from_ref(&src),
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
        Err(DomainError::Ledger(LedgerError::TransactionDeleted {
            transaction_id: original.id()
        })),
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

    let touched = [bank.clone(), cash.clone()];
    for mut tx in txs {
        let events = tx.soft_delete_at(
            FamilyActor::new(member_id, Role::Member, &[]),
            false,
            &touched,
            delete_ts,
        )?;
        assert_eq!(tx.deleted_at(), Some(delete_ts), "LD-16");
        assert!(tx.is_deleted(), "LD-16");
        assert_deleted_event(&tx, member_id, delete_ts, &events, "LD-16");
    }
    Ok(())
}

fn assert_ld_16_soft_delete_default_clock() -> Result<(), DomainError> {
    let (member_id, src, _, mut tx) = fixture_expense(5_000)?;
    let events = tx.soft_delete(
        FamilyActor::new(member_id, Role::Owner, &[]),
        false,
        std::slice::from_ref(&src),
    )?;
    assert!(tx.is_deleted(), "LD-16: default clock");
    let deleted_ts =
        tx.deleted_at()
            .ok_or(DomainError::Ledger(LedgerError::TransactionDeleted {
                transaction_id: tx.id(),
            }))?;
    assert_deleted_event(&tx, member_id, deleted_ts, &events, "LD-16");
    Ok(())
}

fn assert_ld_16_soft_delete_rejects_invalid_states() -> Result<(), DomainError> {
    let (member_id, src, cat, mut original) = fixture_expense(5_000)?;
    let (mut pair, _) = Transaction::amend_at(
        amend_expense_params(
            &original,
            false,
            std::slice::from_ref(&src),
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
    let touched = std::slice::from_ref(&src);

    let owner_actor = FamilyActor::new(member_id, Role::Owner, &[]);
    let rev_res = pair
        .reversal
        .soft_delete_at(owner_actor, false, touched, ts);
    assert_eq!(
        rev_res,
        Err(DomainError::Ledger(LedgerError::CannotAmendReversal)),
        "LD-16"
    );
    assert!(pair.reversal.deleted_at().is_none(), "LD-16");

    let amended_res = original.soft_delete_at(owner_actor, true, touched, ts);
    assert_eq!(
        amended_res,
        Err(DomainError::Ledger(
            LedgerError::TransactionAlreadyAmended {
                transaction_id: original.id()
            }
        )),
        "LD-16: already amended"
    );
    assert!(original.deleted_at().is_none(), "LD-16");
    assert_ld_16_rejects_second_delete(&mut original, member_id, touched, ts)
}

fn assert_ld_16_rejects_second_delete(
    tx: &mut Transaction,
    member_id: MemberId,
    touched: &[AccountAccess],
    first_ts: DateTime<Utc>,
) -> Result<(), DomainError> {
    let owner_actor = FamilyActor::new(member_id, Role::Owner, &[]);
    tx.soft_delete_at(owner_actor, false, touched, first_ts)?;
    let second = tx.soft_delete_at(owner_actor, false, touched, first_ts + Duration::minutes(5));
    assert_eq!(
        second,
        Err(DomainError::Ledger(LedgerError::TransactionDeleted {
            transaction_id: tx.id()
        })),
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

    let touched = std::slice::from_ref(&m1_acct);
    for acct in [&m2_acct, &m1_acct] {
        let p = amend_expense_params(
            &original,
            false,
            touched,
            m2,
            caller,
            acct,
            Some(&cat),
            positive_usd(6_500)?,
            Uuid::new_v4(),
        )?;
        assert_eq!(
            Transaction::amend_at(p, now).map(|_| ()),
            expected,
            "LD-17: M2 amend rejected for {:?}",
            caller.role
        );
    }

    let del_res = original
        .soft_delete_at(caller.actor(m2), false, touched, now)
        .map(|_| ());
    assert_eq!(del_res, expected, "LD-17: M2 soft_delete rejected");
    assert!(original.deleted_at().is_none(), "LD-17: no mutation");
    Ok(())
}

fn assert_ld_17_own_recorder_succeeds(caller: &CallerSpec) -> Result<(), DomainError> {
    let (m1, m1_acct, cat, mut original) = fixture_expense(5_000)?;
    let m2_acct = account_access(MemberId::new_v4(), AccountKind::DebitCard, false)?;
    let now = base_time() + Duration::minutes(5);
    let touched = std::slice::from_ref(&m1_acct);
    let ok_p = amend_expense_params(
        &original,
        false,
        touched,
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

    let bad_p = amend_expense_params(
        &original,
        false,
        touched,
        m1,
        caller,
        &m2_acct,
        Some(&cat),
        positive_usd(6_500)?,
        Uuid::new_v4(),
    )?;
    assert_eq!(
        Transaction::amend_at(bad_p, now).map(|_| ()),
        Err(DomainError::InsufficientRole { role: caller.role }),
        "LD-17: own recorder cannot amend onto M2's account"
    );
    let del_events = original.soft_delete_at(caller.actor(m1), false, touched, now)?;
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
    let touched = std::slice::from_ref(&m1_acct);

    let p = amend_expense_params(
        &original,
        false,
        touched,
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
        .soft_delete_at(caller.actor(m1), false, touched, now)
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
    let touched = std::slice::from_ref(&m1_acct);

    let p = amend_expense_params(
        &original,
        false,
        touched,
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

    let del_events = original.soft_delete_at(caller.actor(m2), false, touched, now)?;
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
    fixture_expense_at(cents, base_time(), base_time())
}

fn fixture_expense_at(
    cents: i64,
    occurred_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<(MemberId, AccountAccess, Category, Transaction), DomainError> {
    let family_id = FamilyId::new_v4();
    let member_id = MemberId::new_v4();
    let src = account_access(member_id, AccountKind::DebitCard, false)?;
    let cat = system_category(CategoryKind::Expense, "Groceries")?;
    let (tx, _) = Transaction::record_expense_at(
        RecordExpenseParams {
            family_id,
            actor: FamilyActor::new(member_id, Role::Member, &[]),
            source_account: &src,
            category: Some(&cat),
            amount: positive_usd(cents)?,
            tags: sample_tags()?,
            description: sample_description()?,
            occurred_at,
            idempotency_key: Uuid::new_v4(),
        },
        now,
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
    original_accounts: &'a [AccountAccess],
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
        original_accounts,
        actor: caller.actor(caller_member_id),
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
    assert!(
        matches!(
            &events[0],
            DomainEvent::Ledger(LedgerEvent::TransactionReversed {
                family_id,
                reversal_transaction_id,
                corrected_transaction_id,
                amendment_of_id,
                source_account_id,
                destination_account_id,
                amount,
                destination_amount,
                reversed_by,
                ..
            }) if *family_id == original.family_id()
                && *reversal_transaction_id == pair.reversal.id()
                && *corrected_transaction_id == pair.corrected.id()
                && *amendment_of_id == original.id()
                && *source_account_id == pair.reversal.source_account_id()
                && *destination_account_id == pair.reversal.destination_account_id()
                && amount == pair.reversal.amount()
                && destination_amount.as_ref() == pair.reversal.destination_amount()
                && *reversed_by == caller_id
        ),
        "{rule}: unexpected first event {:?}",
        events[0]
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
        &[DomainEvent::Ledger(LedgerEvent::TransactionDeleted {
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
        })],
        "{rule}: expected exact [DomainEvent::Ledger(LedgerEvent::TransactionDeleted)]"
    );
}

// ---------------------------------------------------------------------------------------------
// LD-19 / LD-20 / LD-22 / LD-23 / LD-24: backdating, watermark stamps and replay identity.
// ---------------------------------------------------------------------------------------------

fn utc(ts: &str) -> Result<DateTime<Utc>, DomainError> {
    DateTime::parse_from_rfc3339(ts)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| DomainError::InvariantViolation {
            message: e.to_string(),
        })
}

/// Amends `original` (an Expense) with a corrected Expense of `65.00 USD` at `corrected_occurred_at`.
fn amend_backdated(
    original: &Transaction,
    member_id: MemberId,
    src: &AccountAccess,
    cat: &Category,
    corrected_occurred_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<(AmendedPair, Vec<DomainEvent>), DomainError> {
    let mut params = amend_expense_params(
        original,
        false,
        std::slice::from_ref(src),
        member_id,
        &MEMBER_CALLER,
        src,
        Some(cat),
        positive_usd(6_500)?,
        Uuid::new_v4(),
    )?;
    params.occurred_at = corrected_occurred_at;
    Transaction::amend_at(params, now)
}

fn assert_ld_19_reversal_dates_and_category() -> Result<(), DomainError> {
    let original_at = utc("2026-10-15T12:00:00Z")?;
    let corrected_at = utc("2026-11-03T08:00:00Z")?;
    let now = utc("2026-11-05T10:00:00Z")?;
    let (member_id, src, cat, original) = fixture_expense_at(10_000, original_at, original_at)?;

    let (pair, _) = amend_backdated(&original, member_id, &src, &cat, corrected_at, now)?;
    assert_eq!(
        pair.reversal.occurred_at(),
        original_at,
        "LD-19: Reversal business date"
    );
    assert_eq!(
        pair.reversal.category_id(),
        Some(cat.id()),
        "LD-19: Reversal category"
    );
    assert_eq!(
        pair.corrected.occurred_at(),
        corrected_at,
        "LD-19: Corrected business date"
    );
    assert_eq!(
        pair.reversal.created_at(),
        now,
        "LD-19: Reversal created_at"
    );
    assert_eq!(
        pair.corrected.created_at(),
        now,
        "LD-19: Corrected created_at"
    );
    Ok(())
}

fn assert_ld_20_backdated_records() -> Result<(), DomainError> {
    let occurred_at = utc("2026-08-20T10:00:00Z")?;
    let now = utc("2026-12-02T09:00:00Z")?;
    let (_, _, _, expense) = fixture_expense_at(5_000, occurred_at, now)?;
    assert_eq!(
        expense.occurred_at(),
        occurred_at,
        "LD-20: expense occurred_at"
    );
    assert_eq!(expense.created_at(), now, "LD-20: expense created_at");

    let member_id = MemberId::new_v4();
    let bank = account_access(member_id, AccountKind::BankAccount, false)?;
    let cash = account_access(member_id, AccountKind::Cash, false)?;
    let mut params = transfer_params(
        FamilyId::new_v4(),
        member_id,
        Role::Member,
        &[],
        &bank,
        &cash,
        None,
    )?;
    params.occurred_at = occurred_at;
    let (transfer, _) = Transaction::record_transfer_at(params, now)?;
    assert_eq!(
        transfer.occurred_at(),
        occurred_at,
        "LD-20: transfer occurred_at"
    );
    assert_eq!(transfer.created_at(), now, "LD-20: transfer created_at");
    Ok(())
}

fn assert_ld_22_record_replay_by_other_member() -> Result<(), DomainError> {
    let (member_id, _, _, tx) = fixture_expense(5_000)?;
    let own_replay = payload_from_transaction(&tx);
    assert_eq!(own_replay.recorded_by, member_id, "LD-22: fixture recorder");
    assert_eq!(
        tx.verify_idempotent_replay(&own_replay),
        Ok(()),
        "LD-22: same member"
    );

    let mut other_replay = own_replay;
    other_replay.recorded_by = MemberId::new_v4();
    assert_eq!(
        tx.verify_idempotent_replay(&other_replay),
        Err(DomainError::IdempotencyConflict {
            idempotency_key: tx.idempotency_key()
        }),
        "LD-22: different member"
    );
    Ok(())
}

fn assert_ld_22_amendment_replay_by_other_member() -> Result<(), DomainError> {
    let (member_id, src, cat, original) = fixture_expense(5_000)?;
    let now = base_time() + Duration::hours(1);
    let (pair, _) = amend_backdated(&original, member_id, &src, &cat, base_time(), now)?;
    let own_replay = payload_from_transaction(&pair.corrected);
    assert_eq!(
        pair.corrected
            .verify_amendment_replay(original.id(), &own_replay),
        Ok(()),
        "LD-22: same member amendment replay"
    );

    let mut other_replay = own_replay;
    other_replay.recorded_by = MemberId::new_v4();
    assert_eq!(
        pair.corrected
            .verify_amendment_replay(original.id(), &other_replay),
        Err(DomainError::IdempotencyConflict {
            idempotency_key: pair.corrected.idempotency_key()
        }),
        "LD-22: different member amendment replay"
    );
    Ok(())
}

fn assert_ld_23_deleted_event_payload() -> Result<(), DomainError> {
    let original_at = utc("2026-10-15T12:00:00Z")?;
    let now = utc("2026-11-07T09:00:00Z")?;
    let (member_id, src, cat, mut tx) = fixture_expense_at(10_000, original_at, original_at)?;

    let events = tx.soft_delete_at(
        FamilyActor::new(member_id, Role::Member, &[]),
        false,
        std::slice::from_ref(&src),
        now,
    )?;
    assert_eq!(
        events,
        vec![DomainEvent::Ledger(LedgerEvent::TransactionDeleted {
            family_id: tx.family_id(),
            transaction_id: tx.id(),
            kind: TransactionKind::Expense,
            amount: positive_usd(10_000)?,
            destination_amount: None,
            category_id: Some(cat.id()),
            source_account_id: Some(src.account_id),
            destination_account_id: None,
            original_occurred_at: original_at,
            deleted_by: member_id,
            occurred_at: now,
        })],
        "LD-23: TransactionDeleted payload"
    );
    Ok(())
}

fn assert_ld_23_reversed_event_payload() -> Result<(), DomainError> {
    let original_at = utc("2026-10-15T12:00:00Z")?;
    let corrected_at = utc("2026-11-03T08:00:00Z")?;
    let now = utc("2026-11-05T10:00:00Z")?;
    let (member_id, src, cat, original) = fixture_expense_at(10_000, original_at, original_at)?;

    let (pair, events) = amend_backdated(&original, member_id, &src, &cat, corrected_at, now)?;
    let expected = DomainEvent::Ledger(LedgerEvent::TransactionReversed {
        family_id: original.family_id(),
        reversal_transaction_id: pair.reversal.id(),
        corrected_transaction_id: pair.corrected.id(),
        amendment_of_id: original.id(),
        original_kind: TransactionKind::Expense,
        category_id: Some(cat.id()),
        source_account_id: pair.reversal.source_account_id(),
        destination_account_id: pair.reversal.destination_account_id(),
        amount: pair.reversal.amount().clone(),
        destination_amount: pair.reversal.destination_amount().cloned(),
        original_occurred_at: original_at,
        corrected_occurred_at: corrected_at,
        reversed_by: member_id,
        occurred_at: original_at,
    });
    assert_eq!(
        events.first(),
        Some(&expected),
        "LD-23: TransactionReversed payload"
    );
    Ok(())
}

fn ld_24_now() -> Result<(DateTime<Utc>, DateTime<Utc>), DomainError> {
    let raw = utc("2026-11-05T10:00:00.123456789Z")?;
    let truncated = utc("2026-11-05T10:00:00.123456Z")?;
    Ok((raw, truncated))
}

fn assert_ld_24_record_created_at() -> Result<(), DomainError> {
    let (raw, truncated) = ld_24_now()?;
    let occurred_at = utc("2026-01-10T08:00:00Z")?;
    let (_, _, _, tx) = fixture_expense_at(5_000, occurred_at, raw)?;
    assert_eq!(tx.created_at(), truncated, "LD-24: record created_at");
    assert_eq!(
        tx.occurred_at(),
        occurred_at,
        "LD-24: occurred_at independent"
    );
    Ok(())
}

fn assert_ld_24_amend_created_at() -> Result<(), DomainError> {
    let (raw, truncated) = ld_24_now()?;
    let (member_id, src, cat, original) = fixture_expense(5_000)?;
    let (pair, _) = amend_backdated(&original, member_id, &src, &cat, base_time(), raw)?;
    assert_eq!(
        pair.reversal.created_at(),
        truncated,
        "LD-24: Reversal created_at"
    );
    assert_eq!(
        pair.corrected.created_at(),
        truncated,
        "LD-24: Corrected created_at"
    );
    Ok(())
}

fn assert_ld_24_soft_delete_deleted_at() -> Result<(), DomainError> {
    let (raw, truncated) = ld_24_now()?;
    let (member_id, src, _, mut tx) = fixture_expense(5_000)?;
    tx.soft_delete_at(
        FamilyActor::new(member_id, Role::Member, &[]),
        false,
        &[src],
        raw,
    )?;
    assert_eq!(tx.deleted_at(), Some(truncated), "LD-24: deleted_at");
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// LD-21: RecordOwn callers must own every account the original touches.
// ---------------------------------------------------------------------------------------------

const LD_21_SINGLE_AND_TRANSFER_KINDS: [RowKind; 3] =
    [RowKind::Expense, RowKind::Income, RowKind::Transfer];

fn assert_ld_21_other_owned_source_rejected(caller: &CallerSpec) -> Result<(), DomainError> {
    let m1 = MemberId::new_v4();
    let m2_accounts = two_accounts(MemberId::new_v4())?;
    let actor = Actor {
        id: m1,
        spec: caller,
    };
    let expected = DomainError::InsufficientRole { role: caller.role };
    for kind in LD_21_SINGLE_AND_TRANSFER_KINDS {
        let original = build_row(kind, m1, &m2_accounts)?;
        assert_eq!(original.recorded_by(), m1, "LD-21: fixture recorded by M1");
        let touched = row_touched(kind, &m2_accounts);
        assert_mutations_rejected(
            "LD-21: accounts owned by M2",
            &original,
            &touched,
            actor,
            &expected,
        )?;
    }
    Ok(())
}

fn assert_ld_21_all_own_accounts_succeed(caller: &CallerSpec) -> Result<(), DomainError> {
    let m1 = MemberId::new_v4();
    let accounts = two_accounts(m1)?;
    let actor = Actor {
        id: m1,
        spec: caller,
    };
    for kind in LD_21_SINGLE_AND_TRANSFER_KINDS {
        let original = build_row(kind, m1, &accounts)?;
        let touched = row_touched(kind, &accounts);
        assert_mutations_succeed(
            "LD-21: all accounts owned by M1",
            &original,
            &touched,
            actor,
        )?;
    }
    Ok(())
}

fn assert_ld_21_own_soft_deleted_account_counts_as_owned(
    caller: &CallerSpec,
) -> Result<(), DomainError> {
    let m1 = MemberId::new_v4();
    let accounts = two_accounts(m1)?;
    let actor = Actor {
        id: m1,
        spec: caller,
    };
    for kind in LD_21_SINGLE_AND_TRANSFER_KINDS {
        let original = build_row(kind, m1, &accounts)?;
        let touched: Vec<AccountAccess> = row_touched(kind, &accounts)
            .iter()
            .map(deleted_copy)
            .collect();
        assert_mutations_succeed(
            "LD-21: own soft-deleted account",
            &original,
            &touched,
            actor,
        )?;
    }
    Ok(())
}

fn assert_ld_21_transfer_with_one_foreign_leg_rejected(
    caller: &CallerSpec,
) -> Result<(), DomainError> {
    let m1 = MemberId::new_v4();
    let own = account_access(m1, AccountKind::DebitCard, false)?;
    let foreign = account_access(MemberId::new_v4(), AccountKind::Cash, false)?;
    let actor = Actor {
        id: m1,
        spec: caller,
    };
    let expected = DomainError::InsufficientRole { role: caller.role };
    for legs in [
        [own.clone(), foreign.clone()],
        [foreign.clone(), own.clone()],
    ] {
        let original = build_row(RowKind::Transfer, m1, &legs)?;
        assert_mutations_rejected(
            "LD-21: one foreign transfer leg",
            &original,
            &legs,
            actor,
            &expected,
        )?;
    }
    Ok(())
}

fn assert_ld_21_missing_touched_account_fails_closed(
    caller: &CallerSpec,
) -> Result<(), DomainError> {
    let m1 = MemberId::new_v4();
    let accounts = two_accounts(m1)?;
    let unrelated_own = account_access(m1, AccountKind::BankAccount, false)?;
    let actor = Actor {
        id: m1,
        spec: caller,
    };
    let expected = DomainError::InsufficientRole { role: caller.role };
    let expense = build_row(RowKind::Expense, m1, &accounts)?;
    for touched in [vec![], vec![unrelated_own]] {
        assert_mutations_rejected(
            "LD-21: expense account missing",
            &expense,
            &touched,
            actor,
            &expected,
        )?;
    }
    let transfer = build_row(RowKind::Transfer, m1, &accounts)?;
    for leg in &accounts {
        let touched = std::slice::from_ref(leg);
        assert_mutations_rejected(
            "LD-21: transfer leg missing",
            &transfer,
            touched,
            actor,
            &expected,
        )?;
    }
    Ok(())
}

fn assert_ld_21_record_any_unaffected_by_account_ownership(
    caller: &CallerSpec,
) -> Result<(), DomainError> {
    let m1 = MemberId::new_v4();
    let m2_accounts = two_accounts(MemberId::new_v4())?;
    let actor = Actor {
        id: m1,
        spec: caller,
    };
    for kind in LD_21_SINGLE_AND_TRANSFER_KINDS {
        let original = build_row(kind, m1, &m2_accounts)?;
        let touched = row_touched(kind, &m2_accounts);
        assert_mutations_succeed(
            "LD-21: RecordAny on M2 accounts",
            &original,
            &touched,
            actor,
        )?;
        assert_mutations_succeed("LD-21: RecordAny with empty list", &original, &[], actor)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// LD-25: exact `TransactionCapabilities` per case (a)..(j).
// ---------------------------------------------------------------------------------------------

fn ld_25_otherwise_permitted_callers() -> impl Iterator<Item = &'static CallerSpec> {
    [&OWNER_CALLER, &MEMBER_CALLER]
        .into_iter()
        .chain(RECORD_ANY_CALLERS)
        .chain(RECORD_OWN_ONLY_CALLERS)
}

fn assert_ld_25_flags_for_all_permitted_callers(
    case: &str,
    row: &Transaction,
    is_already_amended: bool,
    touched: &[AccountAccess],
    expected: TransactionCapabilities,
) {
    for caller in ld_25_otherwise_permitted_callers() {
        let actor = Actor {
            id: row.recorded_by(),
            spec: caller,
        };
        assert_eq!(
            capabilities(row, is_already_amended, touched, actor),
            expected,
            "LD-25 {case}: caller {caller:?}, is_already_amended={is_already_amended}"
        );
    }
}

fn assert_ld_25_a_reversal_row() -> Result<(), DomainError> {
    let m1 = MemberId::new_v4();
    let accounts = two_accounts(m1)?;
    let row = build_row(RowKind::Reversal, m1, &accounts)?;
    assert_eq!(row.kind(), TransactionKind::Reversal, "LD-25 (a): fixture");
    let touched = row_touched(RowKind::Reversal, &accounts);
    for flag in [false, true] {
        assert_ld_25_flags_for_all_permitted_callers("(a)", &row, flag, &touched, NO_CAPABILITIES);
    }
    Ok(())
}

fn assert_ld_25_b_soft_deleted_row() -> Result<(), DomainError> {
    let m1 = MemberId::new_v4();
    let accounts = two_accounts(m1)?;
    let touched = row_touched(RowKind::Expense, &accounts);
    let mut row = build_row(RowKind::Expense, m1, &accounts)?;
    row.soft_delete_at(
        FamilyActor::new(m1, Role::Owner, &[]),
        false,
        &touched,
        base_time(),
    )?;
    assert!(row.is_deleted(), "LD-25 (b): fixture");
    assert_ld_25_flags_for_all_permitted_callers("(b)", &row, false, &touched, NO_CAPABILITIES);
    Ok(())
}

fn assert_ld_25_c_already_amended_row() -> Result<(), DomainError> {
    let m1 = MemberId::new_v4();
    let accounts = two_accounts(m1)?;
    for kind in LD_21_SINGLE_AND_TRANSFER_KINDS {
        let row = build_row(kind, m1, &accounts)?;
        let touched = row_touched(kind, &accounts);
        assert_ld_25_flags_for_all_permitted_callers("(c)", &row, true, &touched, NO_CAPABILITIES);
    }
    Ok(())
}

fn assert_ld_25_d_e_f_record_own_account_ownership(caller: &CallerSpec) -> Result<(), DomainError> {
    let m1 = MemberId::new_v4();
    let actor = Actor {
        id: m1,
        spec: caller,
    };
    let own = account_access(m1, AccountKind::DebitCard, false)?;
    let own_row = build_row(RowKind::Expense, m1, std::slice::from_ref(&own))?;
    let d = capabilities(&own_row, false, std::slice::from_ref(&own), actor);
    assert_eq!(d, FULL_CAPABILITIES, "LD-25 (d): own account, {caller:?}");

    let own_deleted = deleted_copy(&own);
    let e = capabilities(&own_row, false, std::slice::from_ref(&own_deleted), actor);
    assert_eq!(
        e, FULL_CAPABILITIES,
        "LD-25 (e): own soft-deleted account, {caller:?}"
    );

    let foreign = account_access(MemberId::new_v4(), AccountKind::DebitCard, false)?;
    let foreign_row = build_row(RowKind::Expense, m1, std::slice::from_ref(&foreign))?;
    let f = capabilities(&foreign_row, false, std::slice::from_ref(&foreign), actor);
    assert_eq!(
        f, NO_CAPABILITIES,
        "LD-25 (f): account owned by M2, {caller:?}"
    );
    Ok(())
}

fn assert_ld_25_g_row_recorded_by_other_member(caller: &CallerSpec) -> Result<(), DomainError> {
    let m1 = MemberId::new_v4();
    let m2 = MemberId::new_v4();
    let m1_acct = account_access(m1, AccountKind::DebitCard, false)?;
    let row = build_row(RowKind::Expense, m2, std::slice::from_ref(&m1_acct))?;
    assert_eq!(row.recorded_by(), m2, "LD-25 (g): fixture");
    let actor = Actor {
        id: m1,
        spec: caller,
    };
    let g = capabilities(&row, false, std::slice::from_ref(&m1_acct), actor);
    assert_eq!(g, NO_CAPABILITIES, "LD-25 (g): recorded by M2, {caller:?}");
    Ok(())
}

fn assert_ld_25_h_record_any_caller(caller: &CallerSpec) -> Result<(), DomainError> {
    let m1 = MemberId::new_v4();
    let m2 = MemberId::new_v4();
    let m2_accounts = two_accounts(m2)?;
    for kind in LD_21_SINGLE_AND_TRANSFER_KINDS {
        let touched = row_touched(kind, &m2_accounts);
        for recorder in [m1, m2] {
            let row = build_row(kind, recorder, &m2_accounts)?;
            let actor = Actor {
                id: m1,
                spec: caller,
            };
            assert_eq!(
                capabilities(&row, false, &touched, actor),
                FULL_CAPABILITIES,
                "LD-25 (h): {kind:?} on M2 accounts, recorder_is_caller={}, {caller:?}",
                recorder == m1
            );
        }
    }
    Ok(())
}

fn assert_ld_25_i_view_all_guest() -> Result<(), DomainError> {
    let m1 = MemberId::new_v4();
    let accounts = two_accounts(m1)?;
    let actor = Actor {
        id: m1,
        spec: &VIEW_ALL_GUEST_CALLER,
    };
    for kind in LD_21_SINGLE_AND_TRANSFER_KINDS {
        let touched = row_touched(kind, &accounts);
        for recorder in [m1, MemberId::new_v4()] {
            let row = build_row(kind, recorder, &accounts)?;
            assert_eq!(
                capabilities(&row, false, &touched, actor),
                NO_CAPABILITIES,
                "LD-25 (i): Guest([ViewAllTransactions]) on {kind:?}, recorder_is_caller={}",
                recorder == m1
            );
        }
    }
    Ok(())
}

fn assert_ld_25_j_loan_payment_owner() -> Result<(), DomainError> {
    let m1 = MemberId::new_v4();
    let accounts = two_accounts(m1)?;
    let row = build_row(RowKind::LoanPayment, m1, &accounts)?;
    assert!(!row.is_deleted(), "LD-25 (j): fixture active");
    let touched = row_touched(RowKind::LoanPayment, &accounts);
    let actor = Actor {
        id: m1,
        spec: &OWNER_CALLER,
    };
    assert_eq!(
        capabilities(&row, false, &touched, actor),
        NO_CAPABILITIES,
        "LD-25 (j): LoanPayment for Role::Owner"
    );
    assert_ld_25_flags_for_all_permitted_callers("(j)", &row, false, &touched, NO_CAPABILITIES);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// LD-26: `capabilities_for` agrees with the `soft_delete_at` / `amend_at` guards (exhaustive).
// ---------------------------------------------------------------------------------------------

fn ld_26_cases() -> Vec<Ld26Case> {
    let mut cases = Vec::new();
    for kind in LD_26_ROW_KINDS {
        for deleted in [false, true] {
            for is_already_amended in [false, true] {
                for ownership in LD_26_OWNERSHIPS {
                    for caller in LD_26_CALLERS {
                        for recorder_is_caller in [true, false] {
                            cases.push(Ld26Case {
                                kind,
                                deleted,
                                is_already_amended,
                                ownership,
                                caller,
                                recorder_is_caller,
                            });
                        }
                    }
                }
            }
        }
    }
    cases
}

fn assert_ld_26_case(case: Ld26Case) -> Result<(), DomainError> {
    let caller_id = MemberId::new_v4();
    let recorder = if case.recorder_is_caller {
        caller_id
    } else {
        MemberId::new_v4()
    };
    let accounts = two_accounts(caller_id)?;
    let mut row = build_row(case.kind, recorder, &accounts)?;
    if case.deleted {
        row = with_deleted_at(&row, Some(base_time() + Duration::minutes(1)));
    }
    let touched = ld_26_touched(&row_touched(case.kind, &accounts), case.ownership);
    let actor = Actor {
        id: caller_id,
        spec: case.caller,
    };
    let caps = capabilities(&row, case.is_already_amended, &touched, actor);
    let (deleted, clone) = try_soft_delete(&row, case.is_already_amended, &touched, actor);
    assert_eq!(
        caps.can_delete,
        deleted.is_ok(),
        "LD-26: can_delete vs soft_delete_at {deleted:?} for {case:?}"
    );
    if deleted.is_err() {
        assert_eq!(
            clone.deleted_at(),
            row.deleted_at(),
            "LD-26: no mutation {case:?}"
        );
    }
    let amended = try_amend(&row, case.is_already_amended, &touched, actor)?;
    assert_ld_26_amend_agrees(case, caps, &deleted, &amended);
    Ok(())
}

fn assert_ld_26_amend_agrees(
    case: Ld26Case,
    caps: TransactionCapabilities,
    deleted: &Result<(), DomainError>,
    amended: &Result<AmendedPair, DomainError>,
) {
    if caps.can_amend {
        assert!(
            amended.is_ok(),
            "LD-26: can_amend == true but amend_at failed with {:?} for {case:?}",
            amended.as_ref().err()
        );
        return;
    }
    assert!(
        amended.is_err(),
        "LD-26: can_amend == false but amend_at succeeded for {case:?}"
    );
    assert_eq!(
        amended.as_ref().err(),
        deleted.as_ref().err(),
        "LD-26: can_amend == false, amend_at error must equal soft_delete_at error for {case:?}"
    );
}

fn ld_26_touched(base: &[AccountAccess], ownership: Ownership) -> Vec<AccountAccess> {
    let mut touched = base.to_vec();
    let Some(last) = touched.last_mut() else {
        return touched;
    };
    match ownership {
        Ownership::Own => {}
        Ownership::Other => last.owner_member_id = MemberId::new_v4(),
        Ownership::OwnDeleted => last.is_deleted = true,
        Ownership::MissingFromList => {
            touched.pop();
        }
    }
    touched
}

// ---------------------------------------------------------------------------------------------
// LD-27: `LoanPayment` rows are immutable through the ledger.
// ---------------------------------------------------------------------------------------------

fn assert_ld_27_own_loan_payment_immutable(caller: &CallerSpec) -> Result<(), DomainError> {
    let m1 = MemberId::new_v4();
    let accounts = two_accounts(m1)?;
    let row = build_row(RowKind::LoanPayment, m1, &accounts)?;
    let touched = row_touched(RowKind::LoanPayment, &accounts);
    let actor = Actor {
        id: m1,
        spec: caller,
    };
    assert_mutations_rejected(
        "LD-27: own LoanPayment",
        &row,
        &touched,
        actor,
        &DomainError::Ledger(LedgerError::CannotMutateLoanPayment),
    )
}

fn assert_ld_27_other_members_loan_payment_immutable(
    caller: &CallerSpec,
) -> Result<(), DomainError> {
    let m2 = MemberId::new_v4();
    let accounts = two_accounts(m2)?;
    let row = build_row(RowKind::LoanPayment, m2, &accounts)?;
    let touched = row_touched(RowKind::LoanPayment, &accounts);
    let actor = Actor {
        id: MemberId::new_v4(),
        spec: caller,
    };
    assert_mutations_rejected(
        "LD-27: M2's LoanPayment",
        &row,
        &touched,
        actor,
        &DomainError::Ledger(LedgerError::CannotMutateLoanPayment),
    )
}

fn assert_ld_27_default_clock_amend_rejected() -> Result<(), DomainError> {
    let m1 = MemberId::new_v4();
    let accounts = two_accounts(m1)?;
    let row = build_row(RowKind::LoanPayment, m1, &accounts)?;
    let touched = row_touched(RowKind::LoanPayment, &accounts);
    let cat = system_category(CategoryKind::Expense, "Groceries")?;
    let p = amend_expense_params(
        &row,
        false,
        &touched,
        m1,
        &OWNER_CALLER,
        &accounts[0],
        Some(&cat),
        positive_usd(6_500)?,
        Uuid::new_v4(),
    )?;
    assert_eq!(
        Transaction::amend(p).map(|_| ()),
        Err(DomainError::Ledger(LedgerError::CannotMutateLoanPayment)),
        "LD-27: default-clock amend by Role::Owner"
    );
    assert!(row.deleted_at().is_none(), "LD-27: deleted_at stays None");
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Shared fixtures for LD-21 / LD-25..LD-27.
// ---------------------------------------------------------------------------------------------

fn mutation_now() -> DateTime<Utc> {
    base_time() + Duration::minutes(30)
}

/// Two distinct active USD accounts (`DebitCard`, `Cash`) owned by `owner`.
fn two_accounts(owner: MemberId) -> Result<[AccountAccess; 2], DomainError> {
    Ok([
        account_access(owner, AccountKind::DebitCard, false)?,
        account_access(owner, AccountKind::Cash, false)?,
    ])
}

fn deleted_copy(acct: &AccountAccess) -> AccountAccess {
    AccountAccess {
        is_deleted: true,
        ..acct.clone()
    }
}

fn active_copy(acct: &AccountAccess) -> AccountAccess {
    AccountAccess {
        is_deleted: false,
        ..acct.clone()
    }
}

/// Accounts the row of `kind` built by [`build_row`] touches (source / destination).
fn row_touched(kind: RowKind, accounts: &[AccountAccess]) -> Vec<AccountAccess> {
    let count = match kind {
        RowKind::Transfer => 2,
        _ => 1,
    };
    accounts.iter().take(count).cloned().collect()
}

/// Builds an active row of `kind` recorded by `recorder` touching `accounts[0]`
/// (and `accounts[1]` as the transfer destination). Recording uses `Role::Owner`
/// so any account owner is accepted at record time.
fn build_row(
    kind: RowKind,
    recorder: MemberId,
    accounts: &[AccountAccess],
) -> Result<Transaction, DomainError> {
    let first = active_copy(&accounts[0]);
    match kind {
        RowKind::Expense => {
            let cat = system_category(CategoryKind::Expense, "Groceries")?;
            Ok(record_expense_for(recorder, &OWNER_CALLER, &first, Some(&cat))?.0)
        }
        RowKind::Income => {
            let cat = system_category(CategoryKind::Income, "Salary")?;
            Ok(record_income_for(recorder, &OWNER_CALLER, &first, Some(&cat))?.0)
        }
        RowKind::Transfer => {
            let second = active_copy(&accounts[1]);
            Ok(record_transfer_for(recorder, &OWNER_CALLER, &first, &second)?.0)
        }
        RowKind::Reversal => reversal_row(recorder, &first),
        RowKind::LoanPayment => loan_payment_row(recorder, first.account_id),
    }
}

fn reversal_row(recorder: MemberId, acct: &AccountAccess) -> Result<Transaction, DomainError> {
    let cat = system_category(CategoryKind::Expense, "Groceries")?;
    let (original, _) = record_expense_for(recorder, &OWNER_CALLER, acct, Some(&cat))?;
    let p = amend_expense_params(
        &original,
        false,
        std::slice::from_ref(acct),
        recorder,
        &OWNER_CALLER,
        acct,
        Some(&cat),
        positive_usd(6_500)?,
        Uuid::new_v4(),
    )?;
    let (pair, _) = Transaction::amend_at(p, base_time() + Duration::minutes(5))?;
    Ok(pair.reversal)
}

fn loan_payment_row(recorder: MemberId, source: AccountId) -> Result<Transaction, DomainError> {
    Ok(Transaction::reconstitute(TransactionParams {
        id: TransactionId::now_v7(),
        family_id: FamilyId::new_v4(),
        recorded_by: recorder,
        kind: TransactionKind::LoanPayment,
        amount: positive_usd(25_000)?,
        destination_amount: None,
        source_account_id: Some(source),
        destination_account_id: None,
        category_id: None,
        amendment_of_id: None,
        tags: vec![],
        description: None,
        occurred_at: base_time(),
        created_at: base_time(),
        idempotency_key: Uuid::new_v4(),
        deleted_at: None,
        source: None,
    }))
}

fn with_deleted_at(tx: &Transaction, deleted_at: Option<DateTime<Utc>>) -> Transaction {
    Transaction::reconstitute(TransactionParams {
        id: tx.id(),
        family_id: tx.family_id(),
        recorded_by: tx.recorded_by(),
        kind: tx.kind(),
        amount: tx.amount().clone(),
        destination_amount: tx.destination_amount().cloned(),
        source_account_id: tx.source_account_id(),
        destination_account_id: tx.destination_account_id(),
        category_id: tx.category_id(),
        amendment_of_id: tx.amendment_of_id(),
        tags: tx.tags().to_vec(),
        description: tx.description().cloned(),
        occurred_at: tx.occurred_at(),
        created_at: tx.created_at(),
        idempotency_key: tx.idempotency_key(),
        deleted_at,
        source: tx.source(),
    })
}

fn capabilities(
    tx: &Transaction,
    is_already_amended: bool,
    touched: &[AccountAccess],
    actor: Actor<'_>,
) -> TransactionCapabilities {
    tx.capabilities_for(is_already_amended, touched, actor.spec.actor(actor.id))
}

/// Amends `original` with a corrected `Expense` payload valid for the caller: a fresh active
/// account owned by the caller plus an `Expense` category. The outer `Result` only carries
/// fixture-construction errors.
fn try_amend(
    original: &Transaction,
    is_already_amended: bool,
    touched: &[AccountAccess],
    actor: Actor<'_>,
) -> Result<Result<AmendedPair, DomainError>, DomainError> {
    let own = account_access(actor.id, AccountKind::DebitCard, false)?;
    let cat = system_category(CategoryKind::Expense, "Groceries")?;
    let p = amend_expense_params(
        original,
        is_already_amended,
        touched,
        actor.id,
        actor.spec,
        &own,
        Some(&cat),
        positive_usd(6_500)?,
        Uuid::new_v4(),
    )?;
    Ok(Transaction::amend_at(p, mutation_now()).map(|(pair, _)| pair))
}

/// Soft-deletes a clone of `original`, returning the outcome and the (possibly mutated) clone.
fn try_soft_delete(
    original: &Transaction,
    is_already_amended: bool,
    touched: &[AccountAccess],
    actor: Actor<'_>,
) -> (Result<(), DomainError>, Transaction) {
    let mut clone = original.clone();
    let res = clone
        .soft_delete_at(
            actor.spec.actor(actor.id),
            is_already_amended,
            touched,
            mutation_now(),
        )
        .map(|_| ());
    (res, clone)
}

fn assert_mutations_rejected(
    rule: &str,
    original: &Transaction,
    touched: &[AccountAccess],
    actor: Actor<'_>,
    expected: &DomainError,
) -> Result<(), DomainError> {
    let caller = actor.spec;
    let amended = try_amend(original, false, touched, actor)?;
    assert_eq!(
        amended.as_ref().err(),
        Some(expected),
        "{rule}: amend_at must fail for {caller:?}"
    );

    let (deleted, clone) = try_soft_delete(original, false, touched, actor);
    assert_eq!(
        deleted.as_ref().err(),
        Some(expected),
        "{rule}: soft_delete_at must fail for {caller:?}"
    );
    assert!(clone.deleted_at().is_none(), "{rule}: row not mutated");

    let mut default_clock = original.clone();
    let res = default_clock
        .soft_delete(caller.actor(actor.id), false, touched)
        .map(|_| ());
    assert_eq!(
        res.as_ref().err(),
        Some(expected),
        "{rule}: soft_delete must fail for {caller:?}"
    );
    assert!(
        default_clock.deleted_at().is_none(),
        "{rule}: row not mutated"
    );
    Ok(())
}

fn assert_mutations_succeed(
    rule: &str,
    original: &Transaction,
    touched: &[AccountAccess],
    actor: Actor<'_>,
) -> Result<(), DomainError> {
    let caller = actor.spec;
    let amended = try_amend(original, false, touched, actor)?;
    assert!(
        amended.is_ok(),
        "{rule}: amend_at must succeed for {caller:?}, got {:?}",
        amended.as_ref().err()
    );
    let pair = amended?;
    assert_eq!(
        pair.reversal.amendment_of_id(),
        Some(original.id()),
        "{rule}"
    );
    assert_eq!(
        pair.corrected.amendment_of_id(),
        Some(original.id()),
        "{rule}"
    );

    let (deleted, clone) = try_soft_delete(original, false, touched, actor);
    assert!(
        deleted.is_ok(),
        "{rule}: soft_delete_at must succeed for {caller:?}, got {deleted:?}"
    );
    assert_eq!(
        clone.deleted_at(),
        Some(mutation_now()),
        "{rule}: deleted_at"
    );
    Ok(())
}

// ─── LD-28: LoanPayment ledgerization ────────────────────────────────────────

#[test]
fn ld_28_record_loan_payment_builds_transaction_and_ordered_events() -> Result<(), DomainError> {
    let family_id = FamilyId::new_v4();
    let payment_id = LoanPaymentId::now_v7();
    let recorded_by = MemberId::new_v4();
    let source_account = account_with_currency(recorded_by, AccountKind::BankAccount, "EUR")?;
    let paid_date = NaiveDate::from_ymd_opt(2026, 12, 10).unwrap();
    let amount = PositiveMoney::new(Decimal::new(25_000, 2), currency("EUR")?)?;
    let description = Some(TransactionDescription::try_new("Mortgage")?);
    let now = Utc::now().trunc_subsecs(6);

    let (tx, events) = Transaction::record_loan_payment_at(
        RecordLoanPaymentTxParams {
            family_id,
            payment_id,
            recorded_by,
            source_account: &source_account,
            destination_account: None,
            source_amount: None,
            paid_date,
            amount: amount.clone(),
            description: description.clone(),
        },
        now,
    )?;

    assert_eq!(tx.kind(), TransactionKind::LoanPayment);
    assert_eq!(tx.id().as_uuid().get_version_num(), 7);
    assert_eq!(tx.family_id(), family_id);
    assert_eq!(tx.source_account_id(), Some(source_account.account_id));
    assert_eq!(tx.destination_account_id(), None);
    assert_eq!(tx.destination_amount(), None);
    assert_eq!(tx.category_id(), None);
    assert_eq!(tx.description(), description.as_ref());
    assert_eq!(tx.amount(), &amount);
    // Revised 2026-12-09: derived, domain-separated key (not the raw payment id).
    let derived = derive_loan_payment_idempotency_key(family_id, payment_id);
    assert_eq!(tx.idempotency_key(), derived);
    assert_eq!(
        derived,
        derive_loan_payment_idempotency_key(family_id, payment_id)
    );
    assert_eq!(derived.get_version_num(), 8);
    assert_ne!(derived, payment_id.into_inner());
    assert_ne!(
        derived,
        derive_reversal_idempotency_key(family_id, payment_id.into_inner())
    );
    assert_ne!(
        derived,
        derive_loan_payment_idempotency_key(FamilyId::new_v4(), payment_id)
    );
    assert_eq!(tx.occurred_at(), loan_payment_occurred_at(paid_date));
    assert_eq!(
        tx.occurred_at(),
        "2026-12-10T12:00:00Z"
            .parse::<DateTime<Utc>>()
            .expect("valid RFC3339 timestamp")
    );
    assert_eq!(tx.recorded_by(), recorded_by);
    assert_eq!(tx.created_at(), now);

    assert_eq!(events.len(), 2);
    assert!(matches!(
        &events[0],
        DomainEvent::Ledger(LedgerEvent::TransactionRecorded {
            family_id: ev_fid,
            transaction_id: ev_tx_id,
            kind: TransactionKind::LoanPayment,
            source_account_id: Some(ev_src),
            destination_account_id: None,
            ..
        }) if *ev_fid == family_id && *ev_tx_id == tx.id() && *ev_src == source_account.account_id
    ));
    assert_eq!(
        events[1],
        DomainEvent::Ledger(LedgerEvent::LoanPaymentLedgerized {
            family_id,
            payment_id,
            transaction_id: tx.id(),
            occurred_at: now,
        })
    );
    Ok(())
}

#[test]
fn ld_28_record_loan_payment_rejects_deleted_payer_and_currency_mismatch() -> Result<(), DomainError>
{
    let family_id = FamilyId::new_v4();
    let recorded_by = MemberId::new_v4();
    let deleted_account = account_access(recorded_by, AccountKind::BankAccount, true)?;
    let usd_amount = PositiveMoney::new(Decimal::new(25_000, 2), currency("USD")?)?;
    let paid_date = NaiveDate::from_ymd_opt(2026, 12, 10).unwrap();

    let deleted_res = Transaction::record_loan_payment_at(
        RecordLoanPaymentTxParams {
            family_id,
            payment_id: LoanPaymentId::now_v7(),
            recorded_by,
            source_account: &deleted_account,
            destination_account: None,
            source_amount: None,
            paid_date,
            amount: usd_amount.clone(),
            description: None,
        },
        Utc::now(),
    );
    assert_eq!(
        deleted_res,
        Err(DomainError::AccountDeleted {
            account_id: deleted_account.account_id,
        })
    );

    let eur_account = account_with_currency(recorded_by, AccountKind::BankAccount, "EUR")?;
    let mismatch_res = Transaction::record_loan_payment_at(
        RecordLoanPaymentTxParams {
            family_id,
            payment_id: LoanPaymentId::now_v7(),
            recorded_by,
            source_account: &eur_account,
            destination_account: None,
            source_amount: None,
            paid_date,
            amount: usd_amount,
            description: None,
        },
        Utc::now(),
    );
    assert_eq!(
        mismatch_res,
        Err(DomainError::CurrencyMismatch {
            expected: currency("EUR")?,
            actual: currency("USD")?,
        })
    );
    Ok(())
}

// ─── LD-31 & LD-32: Standalone LoanPayment reversal ──────────────────────────

#[test]
fn ld_31_reverse_loan_payment_creates_standalone_reversal_and_emits_reversal_ledgerized()
-> Result<(), DomainError> {
    let family_id = FamilyId::new_v4();
    let payment_id = LoanPaymentId::now_v7();
    let recorded_by = MemberId::new_v4();
    let reversed_by = MemberId::new_v4();
    let source_account = account_with_currency(recorded_by, AccountKind::BankAccount, "EUR")?;
    let paid_date = NaiveDate::from_ymd_opt(2026, 12, 10).unwrap();
    let amount = PositiveMoney::new(Decimal::new(25_000, 2), currency("EUR")?)?;
    let t_record = Utc::now().trunc_subsecs(6);
    let t_rev = t_record + Duration::minutes(5);

    let (orig, _) = Transaction::record_loan_payment_at(
        RecordLoanPaymentTxParams {
            family_id,
            payment_id,
            recorded_by,
            source_account: &source_account,
            destination_account: None,
            source_amount: None,
            paid_date,
            amount: amount.clone(),
            description: Some(TransactionDescription::try_new("Mortgage")?),
        },
        t_record,
    )?;

    // Given state (revised 2026-12-09): T carries the derived loan-payment key.
    assert_eq!(
        orig.idempotency_key(),
        derive_loan_payment_idempotency_key(family_id, payment_id)
    );
    let (reversal, events) =
        Transaction::reverse_loan_payment_at(&orig, false, payment_id, reversed_by, t_rev)?;

    assert_eq!(reversal.kind(), TransactionKind::Reversal);
    assert_eq!(reversal.source_account_id(), None);
    assert_eq!(
        reversal.destination_account_id(),
        Some(source_account.account_id)
    );
    assert_eq!(reversal.amount(), &amount);
    assert_eq!(reversal.amendment_of_id(), Some(orig.id()));
    assert_eq!(
        reversal.idempotency_key(),
        derive_reversal_idempotency_key(family_id, payment_id.into_inner())
    );
    assert_eq!(reversal.occurred_at(), orig.occurred_at());
    assert_eq!(reversal.created_at(), t_rev);
    assert_eq!(
        events,
        vec![DomainEvent::Ledger(
            LedgerEvent::LoanPaymentReversalLedgerized {
                family_id,
                payment_id,
                reversal_transaction_id: reversal.id(),
                amendment_of_id: orig.id(),
                source_account_id: None,
                destination_account_id: Some(source_account.account_id),
                amount,
                original_occurred_at: orig.occurred_at(),
                reversed_by,
                occurred_at: t_rev,
            }
        )]
    );
    Ok(())
}

/// `LD-31` follow-on of `LD-33`: the `Reversal` of a cross-currency linked row mirrors both
/// legs, so the payer gets back exactly what left it and the card gives back the loan amount.
#[test]
fn ld_31_reversal_of_cross_currency_linked_loan_payment_mirrors_both_legs()
-> Result<(), DomainError> {
    let family_id = FamilyId::new_v4();
    let payment_id = LoanPaymentId::now_v7();
    let member = MemberId::new_v4();
    let payer = account_with_currency(member, AccountKind::BankAccount, "MDL")?;
    let card = account_with_currency(member, AccountKind::CreditCard, "EUR")?;
    let loan_amount = PositiveMoney::new(Decimal::new(25_000, 2), currency("EUR")?)?;
    let source_amount = PositiveMoney::new(Decimal::new(487_500, 2), currency("MDL")?)?;
    let t_record = Utc::now().trunc_subsecs(6);

    let (orig, _) = Transaction::record_loan_payment_at(
        RecordLoanPaymentTxParams {
            family_id,
            payment_id,
            recorded_by: member,
            source_account: &payer,
            destination_account: Some(&card),
            source_amount: Some(source_amount.clone()),
            paid_date: NaiveDate::from_ymd_opt(2026, 12, 10).unwrap(),
            amount: loan_amount.clone(),
            description: None,
        },
        t_record,
    )?;
    let (reversal, events) = Transaction::reverse_loan_payment_at(
        &orig,
        false,
        payment_id,
        member,
        t_record + Duration::minutes(5),
    )?;

    assert_eq!(reversal.kind(), TransactionKind::Reversal);
    assert_eq!(reversal.source_account_id(), Some(card.account_id));
    assert_eq!(reversal.destination_account_id(), Some(payer.account_id));
    assert_eq!(reversal.amount(), &loan_amount);
    assert_eq!(reversal.destination_amount(), Some(&source_amount));
    assert!(matches!(
        events.as_slice(),
        [DomainEvent::Ledger(LedgerEvent::LoanPaymentReversalLedgerized {
            source_account_id: Some(src),
            destination_account_id: Some(dst),
            ..
        })] if *src == card.account_id && *dst == payer.account_id
    ));
    Ok(())
}

// ─── LD-33: dual-amount and linked loan_payment rows ─────────────────────────

#[test]
fn ld_33_loan_payment_row_amount_is_what_leaves_the_payer() -> Result<(), DomainError> {
    let family_id = FamilyId::new_v4();
    let member = MemberId::new_v4();
    let eur_payer = account_with_currency(member, AccountKind::BankAccount, "EUR")?;
    let mdl_payer = account_with_currency(member, AccountKind::BankAccount, "MDL")?;
    let card = account_with_currency(member, AccountKind::CreditCard, "EUR")?;
    let loan_amount = PositiveMoney::new(Decimal::new(25_000, 2), currency("EUR")?)?;
    let mdl_amount = PositiveMoney::new(Decimal::new(487_500, 2), currency("MDL")?)?;
    let record = |payer: &AccountAccess,
                  destination: Option<&AccountAccess>,
                  source_amount: Option<PositiveMoney>| {
        Transaction::record_loan_payment_at(
            RecordLoanPaymentTxParams {
                family_id,
                payment_id: LoanPaymentId::now_v7(),
                recorded_by: member,
                source_account: payer,
                destination_account: destination,
                source_amount,
                paid_date: NaiveDate::from_ymd_opt(2026, 12, 10).unwrap(),
                amount: loan_amount.clone(),
                description: None,
            },
            Utc::now(),
        )
        .map(|(tx, _)| tx)
    };

    // (a) same currency, manual loan: as LD-28.
    let tx = record(&eur_payer, None, None)?;
    assert_eq!(tx.kind(), TransactionKind::LoanPayment);
    assert_eq!(tx.amount(), &loan_amount);
    assert_eq!(tx.destination_account_id(), None);
    assert_eq!(tx.destination_amount(), None);

    // (b) MDL payer: the row's amount is the MDL outflow, the loan amount is destination_amount.
    let tx = record(&mdl_payer, None, Some(mdl_amount.clone()))?;
    assert_eq!(tx.amount(), &mdl_amount);
    assert_eq!(tx.source_account_id(), Some(mdl_payer.account_id));
    assert_eq!(tx.destination_account_id(), None);
    assert_eq!(tx.destination_amount(), Some(&loan_amount));
    assert_eq!(
        tx.implied_rate(),
        Decimal::new(25_000, 2).checked_div(Decimal::new(487_500, 2))
    );

    // (c) same currency into linked card C.
    let tx = record(&eur_payer, Some(&card), None)?;
    assert_eq!(tx.amount(), &loan_amount);
    assert_eq!(tx.destination_account_id(), Some(card.account_id));
    assert_eq!(tx.destination_amount(), None);

    // (d) MDL payer into linked card C.
    let tx = record(&mdl_payer, Some(&card), Some(mdl_amount.clone()))?;
    assert_eq!(tx.amount(), &mdl_amount);
    assert_eq!(tx.destination_account_id(), Some(card.account_id));
    assert_eq!(tx.destination_amount(), Some(&loan_amount));

    // (e) C soft-deleted.
    let deleted_card = AccountAccess {
        is_deleted: true,
        ..card.clone()
    };
    assert_eq!(
        record(&eur_payer, Some(&deleted_card), None).map(|_| ()),
        Err(DomainError::AccountDeleted {
            account_id: card.account_id,
        })
    );

    // The source_amount must be in the payer's currency (as the debt side enforces, `LN-55`).
    assert_eq!(
        record(&eur_payer, None, Some(mdl_amount)).map(|_| ()),
        Err(DomainError::CurrencyMismatch {
            expected: currency("EUR")?,
            actual: currency("MDL")?,
        })
    );
    Ok(())
}

#[test]
fn ld_32_reverse_loan_payment_guards_already_amended_non_loan_payment_and_keeps_capabilities_locked()
-> Result<(), DomainError> {
    let family_id = FamilyId::new_v4();
    let payment_id = LoanPaymentId::now_v7();
    let member_id = MemberId::new_v4();
    let source_account = account_with_currency(member_id, AccountKind::BankAccount, "EUR")?;
    let paid_date = NaiveDate::from_ymd_opt(2026, 12, 10).unwrap();
    let amount = PositiveMoney::new(Decimal::new(25_000, 2), currency("EUR")?)?;
    let now = Utc::now().trunc_subsecs(6);

    let (loan_tx, _) = Transaction::record_loan_payment_at(
        RecordLoanPaymentTxParams {
            family_id,
            payment_id,
            recorded_by: member_id,
            source_account: &source_account,
            destination_account: None,
            source_amount: None,
            paid_date,
            amount,
            description: None,
        },
        now,
    )?;

    assert_eq!(
        Transaction::reverse_loan_payment_at(&loan_tx, true, payment_id, member_id, now),
        Err(DomainError::Ledger(
            LedgerError::TransactionAlreadyAmended {
                transaction_id: loan_tx.id(),
            }
        ))
    );

    let expense = sample_expense_tx(base_time(), Uuid::new_v4())?;
    assert!(matches!(
        Transaction::reverse_loan_payment_at(&expense, false, payment_id, member_id, now),
        Err(DomainError::InvariantViolation { .. })
    ));

    let owner = FamilyActor::new(member_id, Role::Owner, &[]);
    let caps = loan_tx.capabilities_for(true, &[source_account], owner);
    assert!(!caps.can_amend && !caps.can_delete);
    Ok(())
}

// ─── LD-40..41, LD-44..45, LD-48..50: goal contribution ledger rows ──────────

#[test]
fn ld_40_goal_contribution_builds_sourced_transfer_and_ledgerized_event() -> Result<(), DomainError>
{
    let family_id = FamilyId::new_v4();
    let goal_id = GoalId::new_v4();
    let contribution_id = GoalContributionId::now_v7();
    let member_id = MemberId::new_v4();
    let source_account = account_with_currency(member_id, AccountKind::BankAccount, "EUR")?;
    let destination_account = account_with_currency(member_id, AccountKind::BankAccount, "EUR")?;
    let amount = PositiveMoney::new(Decimal::new(10_000, 2), currency("EUR")?)?;
    let contributed_date = NaiveDate::from_ymd_opt(2026, 12, 7).unwrap();
    let now = Utc::now().trunc_subsecs(6);
    let description = Some(TransactionDescription::try_new("Vacation")?);

    let (tx, events) = Transaction::record_goal_contribution_at(
        RecordGoalContributionTxParams {
            family_id,
            goal_id,
            contribution_id,
            recorded_by: member_id,
            source_account: &source_account,
            destination_account: &destination_account,
            contributed_date,
            amount: amount.clone(),
            description: description.clone(),
        },
        now,
    )?;

    let expected_key = derive_goal_contribution_idempotency_key(family_id, contribution_id);
    assert_ne!(
        expected_key,
        derive_recurring_record_idempotency_key(
            family_id,
            RecurringPaymentRecordId::from_uuid_unchecked(contribution_id.into_inner()),
        )
    );
    assert_ne!(
        expected_key,
        derive_goal_contribution_reversal_idempotency_key(family_id, contribution_id)
    );
    assert_eq!(tx.kind(), TransactionKind::Transfer);
    assert_eq!(tx.source_account_id(), Some(source_account.account_id));
    assert_eq!(
        tx.destination_account_id(),
        Some(destination_account.account_id)
    );
    assert_eq!(tx.destination_amount(), None);
    assert_eq!(tx.category_id(), None);
    assert_eq!(tx.description(), description.as_ref());
    assert_eq!(tx.amount(), &amount);
    assert_eq!(tx.idempotency_key(), expected_key);
    assert_eq!(tx.occurred_at(), loan_payment_occurred_at(contributed_date));
    assert_eq!(tx.recorded_by(), member_id);
    assert_eq!(tx.created_at(), now);
    assert_eq!(
        tx.source(),
        Some(TransactionSource::GoalContribution(contribution_id))
    );
    assert_eq!(
        events,
        vec![
            tx.to_recorded_event(),
            DomainEvent::Ledger(LedgerEvent::GoalContributionLedgerized {
                family_id,
                goal_id,
                contribution_id,
                transaction_id: tx.id(),
                occurred_at: now,
            }),
        ]
    );
    let _ = ("LD-40", "LD-48");
    Ok(())
}

#[test]
fn ld_41_goal_contribution_guards_currency_same_account_and_deleted() -> Result<(), DomainError> {
    let family_id = FamilyId::new_v4();
    let goal_id = GoalId::new_v4();
    let contribution_id = GoalContributionId::now_v7();
    let member_id = MemberId::new_v4();
    let eur_src = account_with_currency(member_id, AccountKind::BankAccount, "EUR")?;
    let eur_dst = account_with_currency(member_id, AccountKind::BankAccount, "EUR")?;
    let mdl_src = account_with_currency(member_id, AccountKind::BankAccount, "MDL")?;
    let eur_amount = PositiveMoney::new(Decimal::new(10_000, 2), currency("EUR")?)?;
    let now = Utc::now().trunc_subsecs(6);
    let try_record = |src: &AccountAccess, dst: &AccountAccess| {
        Transaction::record_goal_contribution_at(
            RecordGoalContributionTxParams {
                family_id,
                goal_id,
                contribution_id,
                recorded_by: member_id,
                source_account: src,
                destination_account: dst,
                contributed_date: NaiveDate::from_ymd_opt(2026, 12, 7).unwrap(),
                amount: eur_amount.clone(),
                description: None,
            },
            now,
        )
    };

    assert_eq!(
        try_record(&mdl_src, &eur_dst),
        Err(DomainError::CurrencyMismatch {
            expected: currency("MDL")?,
            actual: currency("EUR")?,
        })
    );
    assert_eq!(
        try_record(&eur_dst, &eur_dst),
        Err(DomainError::SameAccountTransfer {
            account_id: eur_dst.account_id,
        })
    );
    let deleted_src = AccountAccess {
        is_deleted: true,
        ..eur_src.clone()
    };
    assert_eq!(
        try_record(&deleted_src, &eur_dst),
        Err(DomainError::AccountDeleted {
            account_id: deleted_src.account_id,
        })
    );
    let deleted_dst = AccountAccess {
        is_deleted: true,
        ..eur_dst.clone()
    };
    assert_eq!(
        try_record(&eur_src, &deleted_dst),
        Err(DomainError::AccountDeleted {
            account_id: deleted_dst.account_id,
        })
    );
    Ok(())
}

#[test]
fn ld_44_45_49_50_goal_contribution_reversal_and_source_mutation_locks() -> Result<(), DomainError>
{
    let family_id = FamilyId::new_v4();
    let goal_id = GoalId::new_v4();
    let contribution_id = GoalContributionId::now_v7();
    let member_id = MemberId::new_v4();
    let src = account_with_currency(member_id, AccountKind::BankAccount, "EUR")?;
    let dst = account_with_currency(member_id, AccountKind::BankAccount, "EUR")?;
    let amount = PositiveMoney::new(Decimal::new(10_000, 2), currency("EUR")?)?;
    let t_rec = Utc::now().trunc_subsecs(6);
    let t_rev = t_rec + Duration::days(3);

    let (orig, _) = Transaction::record_goal_contribution_at(
        RecordGoalContributionTxParams {
            family_id,
            goal_id,
            contribution_id,
            recorded_by: member_id,
            source_account: &src,
            destination_account: &dst,
            contributed_date: NaiveDate::from_ymd_opt(2026, 12, 7).unwrap(),
            amount: amount.clone(),
            description: None,
        },
        t_rec,
    )?;

    let owner = FamilyActor::new(member_id, Role::Owner, &[]);
    let caps = orig.capabilities_for(false, &[src.clone(), dst.clone()], owner);
    assert!(!caps.can_amend && !caps.can_delete);
    let mut direct_del = orig.clone();
    assert_eq!(
        direct_del.soft_delete_at(owner, false, &[src.clone(), dst.clone()], t_rev),
        Err(DomainError::Ledger(
            LedgerError::CannotMutateSourcedTransaction
        ))
    );

    let (reversal, events) = Transaction::reverse_goal_contribution_at(
        &orig,
        false,
        goal_id,
        contribution_id,
        member_id,
        t_rev,
    )?;
    assert_eq!(reversal.kind(), TransactionKind::Reversal);
    assert_eq!(reversal.source_account_id(), Some(dst.account_id));
    assert_eq!(reversal.destination_account_id(), Some(src.account_id));
    assert_eq!(reversal.amount(), &amount);
    assert_eq!(reversal.amendment_of_id(), Some(orig.id()));
    assert_eq!(
        reversal.idempotency_key(),
        derive_goal_contribution_reversal_idempotency_key(family_id, contribution_id)
    );
    assert_eq!(reversal.occurred_at(), orig.occurred_at());
    assert_eq!(reversal.created_at(), t_rev);
    assert_eq!(reversal.source(), None);
    assert_eq!(
        events,
        vec![DomainEvent::Ledger(
            LedgerEvent::GoalContributionReversalLedgerized {
                family_id,
                goal_id,
                contribution_id,
                reversal_transaction_id: reversal.id(),
                amendment_of_id: orig.id(),
                source_account_id: Some(dst.account_id),
                destination_account_id: Some(src.account_id),
                amount,
                original_occurred_at: orig.occurred_at(),
                reversed_by: member_id,
                occurred_at: t_rev,
            }
        )]
    );

    assert_eq!(
        Transaction::reverse_goal_contribution_at(
            &orig,
            true,
            goal_id,
            contribution_id,
            member_id,
            t_rev
        ),
        Err(DomainError::Ledger(
            LedgerError::TransactionAlreadyAmended {
                transaction_id: orig.id(),
            }
        ))
    );
    let wrong_id = GoalContributionId::now_v7();
    assert!(matches!(
        Transaction::reverse_goal_contribution_at(
            &orig, false, goal_id, wrong_id, member_id, t_rev
        ),
        Err(DomainError::InvariantViolation { .. })
    ));
    let expense = sample_expense_tx(base_time(), Uuid::new_v4())?;
    assert!(matches!(
        Transaction::reverse_goal_contribution_at(
            &expense,
            false,
            goal_id,
            contribution_id,
            member_id,
            t_rev
        ),
        Err(DomainError::InvariantViolation { .. })
    ));
    let _ = ("LD-44", "LD-45", "LD-49", "LD-50", expense.id());
    Ok(())
}
