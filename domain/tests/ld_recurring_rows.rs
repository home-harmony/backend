//! Blind spec-backed conformance tests for the Sprint 6 B1 ledger rules of
//! `backend/specs/domain/ledger-immutability.md`: the `expense` row of a recurring payment
//! record and its reversal (`LD-34`, `LD-35`, `LD-37`, `LD-38`) and the source marker
//! (`LD-48`..`LD-50`). `LD-36` and `LD-39` run against PostgreSQL through `ledger_events`.

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use rust_decimal::Decimal;
use uuid::Uuid;

use domain::{
    accounts::AccountKind,
    errors::DomainError,
    events::DomainEvent,
    ledger::{
        AccountAccess, AmendTransactionParams, Category, CategoryKind, CategoryName,
        CategoryParams, LedgerError, LedgerEvent, RecordExpenseParams,
        RecordRecurringExpenseTxParams, Transaction, TransactionDescription, TransactionKind,
        TransactionParams, TransactionSource, derive_loan_payment_idempotency_key,
        derive_recurring_record_idempotency_key, derive_recurring_record_reversal_idempotency_key,
        derive_reversal_idempotency_key,
    },
    shared_kernel::{
        AccountId, CategoryId, CurrencyCode, FamilyActor, FamilyId, GoalContributionId,
        GuestPermission, LoanPaymentId, MemberId, PositiveMoney, RecurringPaymentId,
        RecurringPaymentRecordId, Role,
    },
};

/// Fixture construction that must succeed; panics with the error otherwise.
trait OrPanic<T> {
    fn or_panic(self) -> T;
}

impl<T, E: std::fmt::Debug> OrPanic<T> for Result<T, E> {
    fn or_panic(self) -> T {
        self.unwrap_or_else(|err| panic!("fixture: {err:?}"))
    }
}

impl<T> OrPanic<T> for Option<T> {
    fn or_panic(self) -> T {
        self.unwrap_or_else(|| panic!("fixture: None"))
    }
}

struct Fixture {
    family: FamilyId,
    item: RecurringPaymentId,
    record: RecurringPaymentRecordId,
    m1: MemberId,
    account: AccountAccess,
    category: Category,
}

fn fixture() -> Fixture {
    let m1 = MemberId::new_v4();
    Fixture {
        family: FamilyId::new_v4(),
        item: RecurringPaymentId::new_v4(),
        record: RecurringPaymentRecordId::now_v7(),
        m1,
        account: AccountAccess {
            account_id: AccountId::new_v4(),
            owner_member_id: m1,
            kind: AccountKind::BankAccount,
            currency: cur("MDL"),
            is_deleted: false,
        },
        category: category(CategoryKind::Expense, None),
    }
}

impl Fixture {
    fn params<'a>(
        &'a self,
        account: &'a AccountAccess,
        category: &'a Category,
        amount: PositiveMoney,
    ) -> RecordRecurringExpenseTxParams<'a> {
        RecordRecurringExpenseTxParams {
            family_id: self.family,
            recurring_payment_id: self.item,
            record_id: self.record,
            recorded_by: self.m1,
            source_account: account,
            category,
            paid_date: d(2026, 12, 5),
            amount,
            description: Some(TransactionDescription::try_new("Rent").or_panic()),
        }
    }

    fn expense_row(&self) -> Transaction {
        let (row, _) = Transaction::record_recurring_expense_at(
            self.params(&self.account, &self.category, mdl("1250.00")),
            at(2026, 12, 5, 18, 30),
        )
        .or_panic();
        row
    }
}

fn at(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, m, d, h, min, 0).unwrap()
}

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).or_panic()
}

fn cur(code: &str) -> CurrencyCode {
    CurrencyCode::try_new(code).or_panic()
}

fn money(amount: &str, code: &str) -> PositiveMoney {
    PositiveMoney::new(amount.parse::<Decimal>().or_panic(), cur(code)).or_panic()
}

fn mdl(amount: &str) -> PositiveMoney {
    money(amount, "MDL")
}

fn category(kind: CategoryKind, deleted_at: Option<DateTime<Utc>>) -> Category {
    Category::reconstitute(CategoryParams {
        id: CategoryId::new_v4(),
        family_id: None,
        name: CategoryName::try_new("Housing").or_panic(),
        kind,
        icon: None,
        color: None,
        deleted_at,
    })
}

fn with_source(row: &Transaction, source: Option<TransactionSource>) -> Transaction {
    Transaction::reconstitute(TransactionParams {
        id: row.id(),
        family_id: row.family_id(),
        recorded_by: row.recorded_by(),
        kind: row.kind(),
        amount: row.amount().clone(),
        destination_amount: row.destination_amount().cloned(),
        source_account_id: row.source_account_id(),
        destination_account_id: row.destination_account_id(),
        category_id: row.category_id(),
        amendment_of_id: row.amendment_of_id(),
        tags: row.tags().to_vec(),
        description: row.description().cloned(),
        occurred_at: row.occurred_at(),
        created_at: row.created_at(),
        idempotency_key: row.idempotency_key(),
        deleted_at: row.deleted_at(),
        source,
    })
}

// ─── LD-34, LD-35 ─────────────────────────────────────────────────────────────

#[test]
fn ld_34_recurring_record_becomes_a_sourced_expense_row_and_ledgerized_event() {
    let f = fixture();
    let now = at(2026, 12, 5, 18, 30);
    let (row, events) = Transaction::record_recurring_expense_at(
        f.params(&f.account, &f.category, mdl("1250.00")),
        now,
    )
    .unwrap();
    assert_eq!(row.kind(), TransactionKind::Expense);
    assert_eq!(row.id().into_inner().get_version_num(), 7);
    assert_eq!(row.source_account_id(), Some(f.account.account_id));
    assert_eq!(row.destination_account_id(), None);
    assert_eq!(row.destination_amount(), None);
    assert_eq!(row.category_id(), Some(f.category.id()));
    assert_eq!(row.amount(), &mdl("1250.00"));
    assert_eq!(row.description().map(AsRef::as_ref), Some("Rent"));
    assert_eq!(row.amendment_of_id(), None);
    let key = derive_recurring_record_idempotency_key(f.family, f.record);
    assert_eq!(row.idempotency_key(), key);
    assert_eq!(key.get_version_num(), 8);
    assert_ne!(
        key,
        derive_loan_payment_idempotency_key(
            f.family,
            LoanPaymentId::try_from_uuid(f.record.into_inner()).unwrap()
        )
    );
    assert_ne!(
        key,
        derive_recurring_record_reversal_idempotency_key(f.family, f.record)
    );
    assert_eq!(row.occurred_at(), at(2026, 12, 5, 12, 0));
    assert_eq!(row.recorded_by(), f.m1);
    assert_eq!(row.created_at(), now);
    assert_eq!(events.len(), 2);
    assert_eq!(events[0], row.to_recorded_event());
    assert_eq!(
        events[1],
        DomainEvent::Ledger(LedgerEvent::RecurringPaymentLedgerized {
            family_id: f.family,
            recurring_payment_id: f.item,
            record_id: f.record,
            transaction_id: row.id(),
            occurred_at: now,
        })
    );
}

#[test]
fn ld_35_recurring_row_refuses_deleted_or_wrong_account_and_category() {
    let f = fixture();
    let now = at(2026, 12, 6, 9, 0);
    let deleted_account = AccountAccess {
        is_deleted: true,
        ..f.account.clone()
    };
    let deleted_category = category(CategoryKind::Expense, Some(at(2026, 12, 1, 0, 0)));
    let income = category(CategoryKind::Income, None);
    let cases: [(&AccountAccess, &Category, PositiveMoney, DomainError); 4] = [
        (
            &deleted_account,
            &f.category,
            mdl("1250.00"),
            DomainError::AccountDeleted {
                account_id: f.account.account_id,
            },
        ),
        (
            &f.account,
            &deleted_category,
            mdl("1250.00"),
            DomainError::CategoryDeleted {
                category_id: deleted_category.id(),
            },
        ),
        (
            &f.account,
            &income,
            mdl("1250.00"),
            DomainError::CategoryKindMismatch {
                expected: "expense".to_owned(),
                actual: "income".to_owned(),
            },
        ),
        (
            &f.account,
            &f.category,
            money("1250.00", "EUR"),
            DomainError::CurrencyMismatch {
                expected: cur("MDL"),
                actual: cur("EUR"),
            },
        ),
    ];
    for (account, cat, amount, expected) in cases {
        assert_eq!(
            Transaction::record_recurring_expense_at(f.params(account, cat, amount), now)
                .map(|_| ()),
            Err(expected)
        );
    }
}

// ─── LD-37, LD-38 ─────────────────────────────────────────────────────────────

#[test]
fn ld_37_record_reversal_mirrors_the_row_without_a_corrected_row() {
    let f = fixture();
    let original = f.expense_row();
    let now = at(2026, 12, 9, 8, 0);
    let (reversal, events) =
        Transaction::reverse_recurring_expense_at(&original, false, f.item, f.record, f.m1, now)
            .unwrap();
    assert_eq!(reversal.kind(), TransactionKind::Reversal);
    assert_eq!(reversal.source_account_id(), None);
    assert_eq!(
        reversal.destination_account_id(),
        Some(f.account.account_id)
    );
    assert_eq!(reversal.amount(), &mdl("1250.00"));
    assert_eq!(reversal.destination_amount(), None);
    assert_eq!(reversal.category_id(), Some(f.category.id()));
    assert_eq!(reversal.amendment_of_id(), Some(original.id()));
    let key = derive_recurring_record_reversal_idempotency_key(f.family, f.record);
    assert_eq!(reversal.idempotency_key(), key);
    assert_eq!(key.get_version_num(), 8);
    assert_ne!(
        key,
        derive_reversal_idempotency_key(f.family, f.record.into_inner())
    );
    assert_eq!(reversal.occurred_at(), at(2026, 12, 5, 12, 0));
    assert_eq!(reversal.created_at(), now);
    assert_eq!(
        events,
        vec![DomainEvent::Ledger(
            LedgerEvent::RecurringPaymentReversalLedgerized {
                family_id: f.family,
                recurring_payment_id: f.item,
                record_id: f.record,
                reversal_transaction_id: reversal.id(),
                amendment_of_id: original.id(),
                source_account_id: None,
                destination_account_id: Some(f.account.account_id),
                amount: mdl("1250.00"),
                original_occurred_at: at(2026, 12, 5, 12, 0),
                reversed_by: f.m1,
                occurred_at: now,
            }
        )]
    );
}

#[test]
fn ld_38_record_reversal_refuses_amended_foreign_or_mismatched_rows() {
    let f = fixture();
    let original = f.expense_row();
    let now = at(2026, 12, 9, 8, 0);
    assert_eq!(
        Transaction::reverse_recurring_expense_at(&original, true, f.item, f.record, f.m1, now)
            .map(|_| ()),
        Err(DomainError::Ledger(
            LedgerError::TransactionAlreadyAmended {
                transaction_id: original.id()
            }
        ))
    );

    let actor = FamilyActor::new(f.m1, Role::Member, &[]);
    let (plain, _) = Transaction::record_expense_at(
        RecordExpenseParams {
            family_id: f.family,
            actor,
            source_account: &f.account,
            category: Some(&f.category),
            amount: mdl("10.00"),
            tags: Vec::new(),
            description: None,
            occurred_at: at(2026, 12, 5, 12, 0),
            idempotency_key: Uuid::new_v4(),
        },
        now,
    )
    .unwrap();
    // (b) a `LoanPayment` row, even one carrying the record's key.
    let loan_payment = Transaction::reconstitute(TransactionParams {
        id: original.id(),
        family_id: f.family,
        recorded_by: f.m1,
        kind: TransactionKind::LoanPayment,
        amount: mdl("1250.00"),
        destination_amount: None,
        source_account_id: Some(f.account.account_id),
        destination_account_id: None,
        category_id: None,
        amendment_of_id: None,
        tags: Vec::new(),
        description: None,
        occurred_at: original.occurred_at(),
        created_at: original.created_at(),
        idempotency_key: original.idempotency_key(),
        deleted_at: None,
        source: None,
    });
    assert!(matches!(
        Transaction::reverse_recurring_expense_at(
            &loan_payment,
            false,
            f.item,
            f.record,
            f.m1,
            now
        ),
        Err(DomainError::InvariantViolation { .. })
    ));
    // (c) an expense row whose key belongs to another record.
    assert!(matches!(
        Transaction::reverse_recurring_expense_at(&plain, false, f.item, f.record, f.m1, now),
        Err(DomainError::InvariantViolation { .. })
    ));
    let other_record = RecurringPaymentRecordId::now_v7();
    assert!(matches!(
        Transaction::reverse_recurring_expense_at(
            &original,
            false,
            f.item,
            other_record,
            f.m1,
            now
        ),
        Err(DomainError::InvariantViolation { .. })
    ));
}

// ─── LD-48..50 ────────────────────────────────────────────────────────────────

#[test]
fn ld_48_rows_carry_their_source_and_api_rows_have_none() {
    let f = fixture();
    let row = f.expense_row();
    let source = row.source();
    assert_eq!(source, Some(TransactionSource::RecurringRecord(f.record)));
    let stored = source.unwrap();
    assert_eq!(stored.type_str(), "recurring_record");
    assert_eq!(
        TransactionSource::from_stored(stored.type_str(), stored.id()),
        Some(stored)
    );
    let goal = TransactionSource::GoalContribution(GoalContributionId::now_v7());
    assert_eq!(goal.type_str(), "goal_contribution");
    assert_eq!(
        TransactionSource::from_stored("goal_contribution", goal.id()),
        Some(goal)
    );
    assert_eq!(TransactionSource::from_stored("other", goal.id()), None);

    // (c) rows of the transactions API have no source, amendments included.
    let actor = FamilyActor::new(f.m1, Role::Member, &[]);
    let (plain, _) = Transaction::record_expense_at(
        RecordExpenseParams {
            family_id: f.family,
            actor,
            source_account: &f.account,
            category: Some(&f.category),
            amount: mdl("10.00"),
            tags: Vec::new(),
            description: None,
            occurred_at: at(2026, 12, 5, 12, 0),
            idempotency_key: Uuid::new_v4(),
        },
        at(2026, 12, 5, 13, 0),
    )
    .unwrap();
    assert_eq!(plain.source(), None);
    let (pair, _) = Transaction::amend_at(
        AmendTransactionParams {
            original: &plain,
            is_already_amended: false,
            original_accounts: std::slice::from_ref(&f.account),
            actor,
            corrected_kind: TransactionKind::Expense,
            source_account: Some(&f.account),
            destination_account: None,
            category: Some(&f.category),
            amount: mdl("12.00"),
            destination_amount: None,
            tags: Vec::new(),
            description: None,
            occurred_at: at(2026, 12, 5, 12, 0),
            idempotency_key: Uuid::new_v4(),
        },
        at(2026, 12, 6, 9, 0),
    )
    .unwrap();
    assert_eq!(pair.reversal.source(), None);
    assert_eq!(pair.corrected.source(), None);
}

#[test]
fn ld_49_sourced_rows_refuse_amend_and_delete_for_every_caller() {
    let f = fixture();
    let goal_row = with_source(
        &f.expense_row(),
        Some(TransactionSource::GoalContribution(
            GoalContributionId::now_v7(),
        )),
    );
    let callers = [
        FamilyActor::new(f.m1, Role::Owner, &[]),
        FamilyActor::new(f.m1, Role::Member, &[]),
        FamilyActor::new(f.m1, Role::Guest, &[GuestPermission::RecordAnyTransaction]),
    ];
    for row in [f.expense_row(), goal_row] {
        for actor in callers {
            let mut target = row.clone();
            assert_eq!(
                target.soft_delete_at(
                    actor,
                    false,
                    std::slice::from_ref(&f.account),
                    at(2026, 12, 9, 8, 0)
                ),
                Err(DomainError::Ledger(
                    LedgerError::CannotMutateSourcedTransaction
                ))
            );
            assert_eq!(target.deleted_at(), None);
            let amended = Transaction::amend_at(
                AmendTransactionParams {
                    original: &row,
                    is_already_amended: false,
                    original_accounts: std::slice::from_ref(&f.account),
                    actor,
                    corrected_kind: TransactionKind::Expense,
                    source_account: Some(&f.account),
                    destination_account: None,
                    category: Some(&f.category),
                    amount: mdl("1300.00"),
                    destination_amount: None,
                    tags: Vec::new(),
                    description: None,
                    occurred_at: at(2026, 12, 5, 12, 0),
                    idempotency_key: Uuid::new_v4(),
                },
                at(2026, 12, 9, 8, 0),
            );
            assert_eq!(
                amended.map(|_| ()),
                Err(DomainError::Ledger(
                    LedgerError::CannotMutateSourcedTransaction
                ))
            );
        }
    }
    // The guard runs before the deleted / amended checks.
    let mut deleted_and_amended = f.expense_row();
    assert_eq!(
        deleted_and_amended.soft_delete_at(
            callers[0],
            true,
            std::slice::from_ref(&f.account),
            at(2026, 12, 9, 8, 0)
        ),
        Err(DomainError::Ledger(
            LedgerError::CannotMutateSourcedTransaction
        ))
    );
}

#[test]
fn ld_50_capabilities_of_sourced_rows_are_false_and_their_reversal_has_no_source() {
    let f = fixture();
    let sourced = f.expense_row();
    let unsourced = with_source(&sourced, None);
    for role in [Role::Owner, Role::Member] {
        let actor = FamilyActor::new(f.m1, role, &[]);
        let caps = sourced.capabilities_for(false, std::slice::from_ref(&f.account), actor);
        assert!(!caps.can_amend && !caps.can_delete);
        let caps = unsourced.capabilities_for(false, std::slice::from_ref(&f.account), actor);
        assert!(caps.can_amend && caps.can_delete);
    }
    let (reversal, _) = Transaction::reverse_recurring_expense_at(
        &sourced,
        false,
        f.item,
        f.record,
        f.m1,
        at(2026, 12, 9, 8, 0),
    )
    .unwrap();
    assert_eq!(reversal.source(), None);
    let mut target = reversal;
    assert_eq!(
        target.soft_delete_at(
            FamilyActor::new(f.m1, Role::Owner, &[]),
            false,
            std::slice::from_ref(&f.account),
            at(2026, 12, 9, 9, 0)
        ),
        Err(DomainError::Ledger(LedgerError::CannotAmendReversal))
    );
}
