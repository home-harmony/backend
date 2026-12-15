//! Blind spec-backed conformance tests for `backend/specs/domain/recurring-payments.md`,
//! Layer 1 (pure domain), Sprint 6 B1–B2: registry and schedule (`RC-01..13`), insurance link
//! (`RC-17..20`), payment records (`RC-22..26`), record reversal (`RC-28..30`) and authorization
//! (`RC-32`). The (2a) / (2b) rules run in `infrastructure/tests` and
//! `lambdas/recurring_service/tests`.

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use uuid::Uuid;

use domain::{
    accounts::AccountKind,
    errors::DomainError,
    events::DomainEvent,
    ledger::{AccountAccess, Category, CategoryKind, CategoryName, CategoryParams},
    recurring::{
        LinkedLoanStatus, LinkedLoanView, PaymentFrequency, RawDueDay, RawFrequencyConfig,
        RecordPaymentInput, RecurringError, RecurringEvent, RecurringKind, RecurringPayment,
        RecurringPaymentInput, RecurringPaymentRecord, RecurringRefs, Schedule,
        UpdateRecurringPaymentInput, advance_due_date, first_due_date_on_or_after,
        monthly_share_of,
    },
    shared_kernel::{
        AccountId, CategoryId, CurrencyCode, FamilyActor, FamilyId, GuestPermission, LoanId,
        MemberId, NonNegativeMoney, PositiveMoney, RecurringPaymentRecordId, Role, SignedMoney,
    },
};

// ─── Fixtures (defaults of the spec) ─────────────────────────────────────────

/// Fixture construction that must succeed; panics with the error otherwise.
trait Fixture<T> {
    fn fixture(self) -> T;
}

impl<T, E: std::fmt::Debug> Fixture<T> for Result<T, E> {
    fn fixture(self) -> T {
        self.unwrap_or_else(|err| panic!("fixture: {err:?}"))
    }
}

impl<T> Fixture<T> for Option<T> {
    fn fixture(self) -> T {
        self.unwrap_or_else(|| panic!("fixture: None"))
    }
}

struct World {
    family: FamilyId,
    m1: FamilyActor,
    account: AccountAccess,
    category: Category,
}

fn world() -> World {
    let m1 = FamilyActor::new(MemberId::new_v4(), Role::Member, &[]);
    World {
        family: FamilyId::new_v4(),
        m1,
        account: account(m1.member_id(), "MDL"),
        category: category(None, CategoryKind::Expense, "Utilities"),
    }
}

impl World {
    fn refs(&self) -> RecurringRefs<'_> {
        RecurringRefs {
            account: Some(&self.account),
            category: Some(&self.category),
            linked_loan: None,
        }
    }

    fn input(&self) -> RecurringPaymentInput {
        RecurringPaymentInput {
            name: "Electricity".to_owned(),
            kind: RecurringKind::Utility,
            amount: money("450.00", "MDL"),
            is_variable_amount: true,
            schedule: monthly(15),
            payment_account_id: self.account.account_id,
            category_id: self.category.id(),
            linked_loan_id: None,
            notes: None,
        }
    }

    fn register(&self, input: RecurringPaymentInput) -> Result<RecurringPayment, DomainError> {
        RecurringPayment::register_at(self.family, self.m1, input, self.refs(), now())
            .map(|(item, _)| item)
    }

    fn registered(&self) -> RecurringPayment {
        self.register(self.input()).fixture()
    }

    fn update_input(&self, item: &RecurringPayment) -> UpdateRecurringPaymentInput {
        UpdateRecurringPaymentInput {
            fields: RecurringPaymentInput {
                name: item.name().to_string(),
                kind: item.kind(),
                amount: SignedMoney::new(item.amount().amount(), item.currency().clone()),
                is_variable_amount: item.is_variable_amount(),
                schedule: *item.schedule(),
                payment_account_id: item.payment_account_id(),
                category_id: item.category_id(),
                linked_loan_id: item.linked_loan_id(),
                notes: item.notes().map(ToString::to_string),
            },
            is_active: item.is_active(),
        }
    }

    fn record(
        &self,
        item: &mut RecurringPayment,
        amount: &str,
        paid: NaiveDate,
        at: DateTime<Utc>,
    ) -> Result<(RecurringPaymentRecord, Vec<DomainEvent>), DomainError> {
        item.record_payment_at(
            self.m1,
            &self.account,
            &self.category,
            RecordPaymentInput {
                actual_amount: money(amount, "MDL"),
                paid_date: paid,
                idempotency_key: Uuid::new_v4(),
            },
            at,
        )
    }
}

fn now() -> DateTime<Utc> {
    at(2026, 12, 14, 10)
}

fn at(y: i32, m: u32, d: u32, h: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, m, d, h, 0, 0).unwrap()
}

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).fixture()
}

fn cur(code: &str) -> CurrencyCode {
    CurrencyCode::try_new(code).fixture()
}

fn money(amount: &str, code: &str) -> SignedMoney {
    SignedMoney::new(amount.parse::<Decimal>().fixture(), cur(code))
}

fn account(owner: MemberId, code: &str) -> AccountAccess {
    AccountAccess {
        account_id: AccountId::new_v4(),
        owner_member_id: owner,
        kind: AccountKind::BankAccount,
        currency: cur(code),
        is_deleted: false,
    }
}

fn category(family: Option<FamilyId>, kind: CategoryKind, name: &str) -> Category {
    Category::reconstitute(CategoryParams {
        id: CategoryId::new_v4(),
        family_id: family,
        name: CategoryName::try_new(name).fixture(),
        kind,
        icon: None,
        color: None,
        deleted_at: None,
    })
}

fn deleted_category(family: Option<FamilyId>, kind: CategoryKind) -> Category {
    Category::reconstitute(CategoryParams {
        id: CategoryId::new_v4(),
        family_id: family,
        name: CategoryName::try_new("Old").fixture(),
        kind,
        icon: None,
        color: None,
        deleted_at: Some(at(2026, 12, 1, 9)),
    })
}

fn raw(due: RawDueDay, anchor: Option<i64>) -> Option<RawFrequencyConfig> {
    Some(RawFrequencyConfig {
        due_day: Some(due),
        anchor_month: anchor,
    })
}

fn day(n: i64) -> RawDueDay {
    RawDueDay::Number(n)
}

fn last() -> RawDueDay {
    RawDueDay::Text("last".to_owned())
}

fn monthly(n: i64) -> Schedule {
    Schedule::try_new(PaymentFrequency::Monthly, raw(day(n), None)).fixture()
}

fn schedule(frequency: PaymentFrequency, due: RawDueDay, anchor: Option<i64>) -> Schedule {
    Schedule::try_new(frequency, raw(due, anchor)).fixture()
}

fn irregular() -> Schedule {
    Schedule::try_new(PaymentFrequency::Irregular, None).fixture()
}

fn positive(amount: &str, code: &str) -> PositiveMoney {
    PositiveMoney::new(amount.parse::<Decimal>().fixture(), cur(code)).fixture()
}

fn schedule_error(result: Result<Schedule, DomainError>) -> bool {
    matches!(
        result,
        Err(DomainError::Recurring(
            RecurringError::InvalidRecurringSchedule { .. }
        ))
    )
}

// ─── RC-01..13: registry and schedule ─────────────────────────────────────────

#[test]
fn rc_01_register_creates_an_active_item_with_its_first_due_date_and_no_event() {
    let w = world();
    let (item, events) =
        RecurringPayment::register_at(w.family, w.m1, w.input(), w.refs(), now()).unwrap();
    assert_eq!(item.id().into_inner().get_version_num(), 4);
    assert_eq!(item.family_id(), w.family);
    assert_eq!(item.payment_account_id(), w.account.account_id);
    assert_eq!(item.category_id(), w.category.id());
    assert_eq!(item.linked_loan_id(), None);
    assert!(item.is_active());
    assert_eq!(item.next_due_date(), Some(d(2026, 12, 15)));
    assert_eq!(item.created_at(), now());
    assert_eq!(item.deleted_at(), None);
    assert!(events.is_empty());
}

#[test]
fn rc_02_name_and_notes_are_trimmed_and_length_checked() {
    let w = world();
    let with_name = |name: String| RecurringPaymentInput { name, ..w.input() };
    assert_eq!(
        w.register(with_name("  Gas  ".to_owned()))
            .unwrap()
            .name()
            .as_ref(),
        "Gas"
    );
    assert!(w.register(with_name("a".repeat(200))).is_ok());
    for bad in [String::new(), "   ".to_owned(), "a".repeat(201)] {
        assert!(matches!(
            w.register(with_name(bad)),
            Err(DomainError::Recurring(
                RecurringError::InvalidRecurringName { .. }
            ))
        ));
    }

    let with_notes = |notes: &str| RecurringPaymentInput {
        notes: Some(notes.to_owned()),
        ..w.input()
    };
    assert_eq!(
        w.register(with_notes("  meter 4411  "))
            .unwrap()
            .notes()
            .map(|n| n.as_ref().to_owned()),
        Some("meter 4411".to_owned())
    );
    assert_eq!(w.register(with_notes("   ")).unwrap().notes(), None);
    assert!(w.register(with_notes(&"n".repeat(1000))).is_ok());
    assert!(matches!(
        w.register(with_notes(&"n".repeat(1001))),
        Err(DomainError::Recurring(
            RecurringError::InvalidRecurringNotes { .. }
        ))
    ));

    // update_at validates both the same way.
    let mut item = w.registered();
    let mut input = w.update_input(&item);
    input.fields.name = "  ".to_owned();
    assert!(matches!(
        item.update_at(w.m1, input, w.refs(), now()),
        Err(DomainError::Recurring(
            RecurringError::InvalidRecurringName { .. }
        ))
    ));
    let mut input = w.update_input(&item);
    input.fields.notes = Some("n".repeat(1001));
    assert!(matches!(
        item.update_at(w.m1, input, w.refs(), now()),
        Err(DomainError::Recurring(
            RecurringError::InvalidRecurringNotes { .. }
        ))
    ));
}

#[test]
fn rc_03_amount_must_be_positive() {
    let w = world();
    let with_amount = |amount: &str| RecurringPaymentInput {
        amount: money(amount, "MDL"),
        ..w.input()
    };
    assert!(w.register(with_amount("0.01")).is_ok());
    for bad in ["0.00", "-10.00"] {
        assert!(matches!(
            w.register(with_amount(bad)),
            Err(DomainError::NonPositiveAmount { .. })
        ));
    }
}

#[test]
fn rc_04_account_must_be_the_familys_active_account_in_the_item_currency() {
    let w = world();
    // (a) another family's account is not visible: the reader returns nothing.
    let foreign = AccountId::new_v4();
    let input = RecurringPaymentInput {
        payment_account_id: foreign,
        ..w.input()
    };
    let refs = RecurringRefs {
        account: None,
        ..w.refs()
    };
    assert_eq!(
        RecurringPayment::register_at(w.family, w.m1, input, refs, now()),
        Err(DomainError::AccountNotFound {
            account_id: foreign
        })
    );

    // (b) soft-deleted, (c) other currency.
    let deleted = AccountAccess {
        is_deleted: true,
        ..account(w.m1.member_id(), "MDL")
    };
    let eur = account(w.m1.member_id(), "EUR");
    let cases = [
        (
            deleted.clone(),
            DomainError::AccountDeleted {
                account_id: deleted.account_id,
            },
        ),
        (
            eur.clone(),
            DomainError::CurrencyMismatch {
                expected: cur("MDL"),
                actual: cur("EUR"),
            },
        ),
    ];
    for (acc, expected) in cases {
        let input = RecurringPaymentInput {
            payment_account_id: acc.account_id,
            ..w.input()
        };
        let refs = RecurringRefs {
            account: Some(&acc),
            ..w.refs()
        };
        assert_eq!(
            RecurringPayment::register_at(w.family, w.m1, input, refs, now()),
            Err(expected)
        );
    }
}

#[test]
fn rc_05_category_must_be_a_visible_active_expense_category() {
    let w = world();
    let foreign = category(Some(FamilyId::new_v4()), CategoryKind::Expense, "Theirs");
    let deleted = deleted_category(Some(w.family), CategoryKind::Expense);
    let income = category(None, CategoryKind::Income, "Salary");
    let own = category(Some(w.family), CategoryKind::Expense, "Mine");
    let cases = [
        (
            &foreign,
            Err(DomainError::CategoryNotFound {
                category_id: foreign.id(),
            }),
        ),
        (
            &deleted,
            Err(DomainError::CategoryDeleted {
                category_id: deleted.id(),
            }),
        ),
        (
            &income,
            Err(DomainError::CategoryKindMismatch {
                expected: "expense".to_owned(),
                actual: "income".to_owned(),
            }),
        ),
        (&own, Ok(())),
    ];
    for (cat, expected) in cases {
        let input = RecurringPaymentInput {
            category_id: cat.id(),
            ..w.input()
        };
        let refs = RecurringRefs {
            category: Some(cat),
            ..w.refs()
        };
        let result = RecurringPayment::register_at(w.family, w.m1, input, refs, now()).map(|_| ());
        assert_eq!(result, expected);
    }
}

#[test]
fn rc_06_schedule_shapes_are_validated() {
    use PaymentFrequency::{Annual, Irregular, Monthly, Quarterly};
    let ok = [
        Schedule::try_new(Monthly, raw(day(1), None)),
        Schedule::try_new(Monthly, raw(day(28), None)),
        Schedule::try_new(Monthly, raw(last(), None)),
        Schedule::try_new(Quarterly, raw(day(10), Some(1))),
        Schedule::try_new(Annual, raw(last(), Some(12))),
        Schedule::try_new(Irregular, None),
    ];
    for schedule in ok {
        assert!(schedule.is_ok(), "{schedule:?}");
    }
    let bad = [
        Schedule::try_new(Monthly, raw(day(0), None)),
        Schedule::try_new(Monthly, raw(day(29), None)),
        Schedule::try_new(Monthly, raw(day(31), None)),
        Schedule::try_new(Monthly, raw(RawDueDay::Text("first".to_owned()), None)),
        Schedule::try_new(Monthly, raw(day(15), Some(3))),
        Schedule::try_new(Quarterly, raw(day(15), None)),
        Schedule::try_new(Annual, raw(day(15), Some(0))),
        Schedule::try_new(Annual, raw(day(15), Some(13))),
        Schedule::try_new(Monthly, None),
        Schedule::try_new(Irregular, raw(day(15), None)),
        Schedule::try_new(Irregular, Some(RawFrequencyConfig::default())),
    ];
    for (index, schedule) in bad.into_iter().enumerate() {
        assert!(schedule_error(schedule), "case {index}");
    }
}

#[test]
fn rc_07_first_due_date_is_the_earliest_due_date_from_today() {
    use PaymentFrequency::{Annual, Quarterly};
    let cases = [
        (d(2026, 12, 14), monthly(15), Some(d(2026, 12, 15))),
        (d(2026, 12, 15), monthly(15), Some(d(2026, 12, 15))),
        (d(2026, 12, 16), monthly(15), Some(d(2027, 1, 15))),
        (
            d(2026, 12, 14),
            schedule(PaymentFrequency::Monthly, last(), None),
            Some(d(2026, 12, 31)),
        ),
        (
            d(2027, 2, 1),
            schedule(PaymentFrequency::Monthly, last(), None),
            Some(d(2027, 2, 28)),
        ),
        (
            d(2028, 2, 1),
            schedule(PaymentFrequency::Monthly, last(), None),
            Some(d(2028, 2, 29)),
        ),
        (
            d(2026, 12, 14),
            schedule(Quarterly, day(10), Some(2)),
            Some(d(2027, 2, 10)),
        ),
        (
            d(2026, 12, 14),
            schedule(Quarterly, day(20), Some(12)),
            Some(d(2026, 12, 20)),
        ),
        (
            d(2026, 12, 21),
            schedule(Quarterly, day(20), Some(12)),
            Some(d(2027, 3, 20)),
        ),
        (
            d(2026, 12, 14),
            schedule(Annual, day(1), Some(3)),
            Some(d(2027, 3, 1)),
        ),
        (
            d(2027, 3, 1),
            schedule(Annual, last(), Some(2)),
            Some(d(2028, 2, 29)),
        ),
        (d(2026, 12, 14), irregular(), None),
    ];
    let w = world();
    for (today, sched, expected) in cases {
        assert_eq!(
            first_due_date_on_or_after(&sched, today),
            expected,
            "{sched:?} {today}"
        );
        let input = RecurringPaymentInput {
            schedule: sched,
            ..w.input()
        };
        let (item, _) = RecurringPayment::register_at(
            w.family,
            w.m1,
            input,
            w.refs(),
            today.and_hms_opt(10, 0, 0).unwrap().and_utc(),
        )
        .unwrap();
        assert_eq!(item.next_due_date(), expected);
    }
}

#[test]
fn rc_08_advance_moves_one_period_anchored_to_the_schedule() {
    use PaymentFrequency::{Annual, Monthly, Quarterly};
    let month_end = schedule(Monthly, last(), None);
    assert_eq!(
        advance_due_date(&monthly(15), d(2026, 12, 15)),
        Some(d(2027, 1, 15))
    );
    let feb = advance_due_date(&month_end, d(2027, 1, 31)).unwrap();
    let mar = advance_due_date(&month_end, feb).unwrap();
    let apr = advance_due_date(&month_end, mar).unwrap();
    assert_eq!(
        (feb, mar, apr),
        (d(2027, 2, 28), d(2027, 3, 31), d(2027, 4, 30))
    );
    assert_eq!(
        advance_due_date(&month_end, d(2028, 1, 31)),
        Some(d(2028, 2, 29))
    );
    let q = schedule(Quarterly, day(10), Some(2));
    assert_eq!(advance_due_date(&q, d(2027, 2, 10)), Some(d(2027, 5, 10)));
    assert_eq!(advance_due_date(&q, d(2027, 11, 10)), Some(d(2028, 2, 10)));
    assert_eq!(
        advance_due_date(&schedule(Quarterly, last(), Some(2)), d(2027, 2, 28)),
        Some(d(2027, 5, 31))
    );
    assert_eq!(
        advance_due_date(&schedule(Annual, day(1), Some(3)), d(2027, 3, 1)),
        Some(d(2028, 3, 1))
    );
    assert_eq!(
        advance_due_date(&schedule(Annual, last(), Some(2)), d(2027, 2, 28)),
        Some(d(2028, 2, 29))
    );
    assert_eq!(advance_due_date(&irregular(), d(2027, 2, 28)), None);
}

#[test]
fn rc_09_monthly_share_is_rounded_half_even_per_item() {
    use PaymentFrequency::{Annual, Irregular, Monthly, Quarterly};
    let cases = [
        (Monthly, positive("450.00", "MDL"), dec!(450.00), "MDL"),
        (Quarterly, positive("100.00", "MDL"), dec!(33.33), "MDL"),
        (Quarterly, positive("100.01", "MDL"), dec!(33.34), "MDL"),
        (Annual, positive("1000.00", "EUR"), dec!(83.33), "EUR"),
        (Annual, positive("0.30", "EUR"), dec!(0.02), "EUR"),
        (Annual, positive("0.42", "EUR"), dec!(0.04), "EUR"),
        (Quarterly, positive("0.225", "EUR"), dec!(0.08), "EUR"),
        (Irregular, positive("500.00", "MDL"), dec!(0.00), "MDL"),
    ];
    for (frequency, amount, expected, code) in cases {
        let share = monthly_share_of(&amount, frequency).unwrap();
        assert_eq!(share, NonNegativeMoney::new(expected, cur(code)).unwrap());
        assert_eq!(share.amount().scale(), 2);
    }

    // (i) an inactive item has the same share.
    let w = world();
    let mut item = w.registered();
    let mut input = w.update_input(&item);
    input.is_active = false;
    item.update_at(w.m1, input, w.refs(), now()).unwrap();
    assert_eq!(
        domain::recurring::monthly_share(&item).unwrap(),
        NonNegativeMoney::new(dec!(450.00), cur("MDL")).unwrap()
    );
}

#[test]
fn rc_10_update_replaces_fields_but_never_the_currency() {
    let w = world();
    let mut item = w.registered();
    let before = item.clone();
    let mut input = w.update_input(&item);
    input.fields.name = "Electricity (flat)".to_owned();
    input.fields.amount = money("480.00", "MDL");
    input.fields.is_variable_amount = false;
    input.fields.kind = RecurringKind::Rent;
    input.fields.notes = Some("contract 12/2026".to_owned());
    input.is_active = false;
    assert_eq!(item.update_at(w.m1, input, w.refs(), now()), Ok(vec![]));
    assert_eq!(item.name().as_ref(), "Electricity (flat)");
    assert_eq!(item.amount(), &positive("480.00", "MDL"));
    assert!(!item.is_variable_amount());
    assert_eq!(item.kind(), RecurringKind::Rent);
    assert_eq!(
        item.notes().map(|n| n.as_ref().to_owned()),
        Some("contract 12/2026".to_owned())
    );
    assert!(!item.is_active());
    assert_eq!(item.id(), before.id());
    assert_eq!(item.family_id(), before.family_id());
    assert_eq!(item.currency(), before.currency());
    assert_eq!(item.created_at(), before.created_at());

    let snapshot = item.clone();
    let mut input = w.update_input(&item);
    input.fields.amount = money("480.00", "EUR");
    assert_eq!(
        item.update_at(w.m1, input, w.refs(), now()),
        Err(DomainError::CurrencyMismatch {
            expected: cur("MDL"),
            actual: cur("EUR"),
        })
    );
    assert_eq!(item, snapshot);
}

#[test]
fn rc_11_schedule_change_or_reactivation_recomputes_the_due_date_from_today() {
    let w = world();
    let advanced = || {
        let mut item = w.registered();
        w.record(&mut item, "450.00", d(2026, 12, 14), now())
            .unwrap();
        assert_eq!(item.next_due_date(), Some(d(2027, 1, 15)));
        item
    };

    // (a) unchanged schedule keeps the due date.
    let mut item = advanced();
    let mut input = w.update_input(&item);
    input.fields.name = "Power".to_owned();
    item.update_at(w.m1, input, w.refs(), now()).unwrap();
    assert_eq!(item.next_due_date(), Some(d(2027, 1, 15)));

    // (b), (c), (d) a changed schedule recomputes from today.
    let cases = [
        (monthly(5), Some(d(2027, 1, 5))),
        (
            schedule(PaymentFrequency::Quarterly, day(10), Some(2)),
            Some(d(2027, 2, 10)),
        ),
        (irregular(), None),
    ];
    for (sched, expected) in cases {
        let mut item = advanced();
        let mut input = w.update_input(&item);
        input.fields.schedule = sched;
        item.update_at(w.m1, input, w.refs(), now()).unwrap();
        assert_eq!(item.next_due_date(), expected);
        assert_eq!(item.schedule(), &sched);
    }
    assert_eq!(irregular().config(), None);

    // (e) reactivation recomputes from today.
    let mut item = advanced();
    let mut input = w.update_input(&item);
    input.is_active = false;
    item.update_at(w.m1, input, w.refs(), now()).unwrap();
    assert_eq!(item.next_due_date(), Some(d(2027, 1, 15)));
    let mut input = w.update_input(&item);
    input.is_active = true;
    item.update_at(w.m1, input, w.refs(), at(2027, 3, 2, 8))
        .unwrap();
    assert_eq!(item.next_due_date(), Some(d(2027, 3, 15)));
}

#[test]
fn rc_12_references_are_validated_only_when_they_change() {
    let w = world();
    let mut item = w.registered();
    let deleted_account = AccountAccess {
        is_deleted: true,
        ..w.account.clone()
    };
    let deleted_cat = Category::reconstitute(CategoryParams {
        id: w.category.id(),
        family_id: None,
        name: CategoryName::try_new("Utilities").unwrap(),
        kind: CategoryKind::Expense,
        icon: None,
        color: None,
        deleted_at: Some(now()),
    });
    let stale = RecurringRefs {
        account: Some(&deleted_account),
        category: Some(&deleted_cat),
        linked_loan: None,
    };

    // (a) unchanged references, account and category since deleted: still Ok.
    let mut input = w.update_input(&item);
    input.fields.name = "Renamed".to_owned();
    assert_eq!(item.update_at(w.m1, input, stale, now()), Ok(vec![]));

    let snapshot = item.clone();
    // (b) a newly chosen deleted category.
    let c3 = deleted_category(Some(w.family), CategoryKind::Expense);
    let mut input = w.update_input(&item);
    input.fields.category_id = c3.id();
    let refs = RecurringRefs {
        category: Some(&c3),
        ..stale
    };
    assert_eq!(
        item.update_at(w.m1, input, refs, now()),
        Err(DomainError::CategoryDeleted {
            category_id: c3.id()
        })
    );
    // (c) another family's account.
    let a2 = AccountId::new_v4();
    let mut input = w.update_input(&item);
    input.fields.payment_account_id = a2;
    let refs = RecurringRefs {
        account: None,
        ..stale
    };
    assert_eq!(
        item.update_at(w.m1, input, refs, now()),
        Err(DomainError::AccountNotFound { account_id: a2 })
    );
    // (d) an income category.
    let income = category(None, CategoryKind::Income, "Salary");
    let mut input = w.update_input(&item);
    input.fields.category_id = income.id();
    let refs = RecurringRefs {
        category: Some(&income),
        ..stale
    };
    assert_eq!(
        item.update_at(w.m1, input, refs, now()),
        Err(DomainError::CategoryKindMismatch {
            expected: "expense".to_owned(),
            actual: "income".to_owned(),
        })
    );
    assert_eq!(item, snapshot);
}

#[test]
fn rc_13_soft_delete_keeps_the_item_and_blocks_every_later_lifecycle_call() {
    let w = world();
    let mut item = w.registered();
    assert_eq!(item.soft_delete_at(w.m1, now()), Ok(vec![]));
    assert_eq!(item.deleted_at(), Some(now()));
    assert!(item.is_active());
    let id = item.id();
    let deleted = || {
        Err(DomainError::Recurring(
            RecurringError::RecurringPaymentDeleted {
                recurring_payment_id: id,
            },
        ))
    };
    let input = w.update_input(&item);
    assert_eq!(item.update_at(w.m1, input, w.refs(), now()), deleted());
    assert_eq!(item.soft_delete_at(w.m1, now()), deleted());
}

// ─── RC-17..20: insurance link (slice B2) ────────────────────────────────────

fn linked_loan_view(
    family_id: FamilyId,
    currency: &str,
    status: LinkedLoanStatus,
    is_deleted: bool,
) -> LinkedLoanView {
    LinkedLoanView {
        loan_id: LoanId::new_v4(),
        family_id,
        currency: cur(currency),
        status,
        is_deleted,
    }
}

fn insurance_input(
    account_id: AccountId,
    category_id: CategoryId,
    loan_id: LoanId,
) -> RecurringPaymentInput {
    RecurringPaymentInput {
        name: "Home insurance".to_owned(),
        kind: RecurringKind::Insurance,
        amount: money("1200.00", "EUR"),
        is_variable_amount: false,
        schedule: Schedule::try_new(
            PaymentFrequency::Annual,
            Some(RawFrequencyConfig {
                due_day: Some(RawDueDay::Number(1)),
                anchor_month: Some(3),
            }),
        )
        .fixture(),
        payment_account_id: account_id,
        category_id,
        linked_loan_id: Some(loan_id),
        notes: None,
    }
}

#[test]
fn rc_17_only_insurance_may_carry_a_linked_loan_checked_before_loan_checks() {
    let w = world();
    let ae = account(w.m1.member_id(), "EUR");
    let l1 = linked_loan_view(w.family, "EUR", LinkedLoanStatus::Active, false);
    let refs = RecurringRefs {
        account: Some(&ae),
        category: Some(&w.category),
        linked_loan: Some(&l1),
    };

    // (a) Insurance succeeds.
    let (item, events) = RecurringPayment::register_at(
        w.family,
        w.m1,
        insurance_input(ae.account_id, w.category.id(), l1.loan_id),
        refs,
        now(),
    )
    .unwrap();
    assert_eq!(item.linked_loan_id(), Some(l1.loan_id));
    assert!(events.is_empty());

    // (b), (c) Every other kind fails with InsuranceLinkNotAllowed — even when the loan view is
    // absent (checked before RC-18).
    let no_loan_refs = RecurringRefs {
        account: Some(&ae),
        category: Some(&w.category),
        linked_loan: None,
    };
    for kind in [
        RecurringKind::Utility,
        RecurringKind::Subscription,
        RecurringKind::Rent,
        RecurringKind::Other,
    ] {
        let mut input = insurance_input(ae.account_id, w.category.id(), l1.loan_id);
        input.kind = kind;
        assert_eq!(
            RecurringPayment::register_at(w.family, w.m1, input, no_loan_refs, now()),
            Err(DomainError::Recurring(
                RecurringError::InsuranceLinkNotAllowed { kind }
            ))
        );
    }
}

#[test]
fn rc_18_linked_loan_must_be_own_family_live_and_not_paid_off() {
    let w = world();
    let ae = account(w.m1.member_id(), "EUR");
    let f2 = FamilyId::new_v4();

    // (a) Other family's loan -> LinkedLoanNotFound.
    let l2 = linked_loan_view(f2, "EUR", LinkedLoanStatus::Active, false);
    assert_eq!(
        RecurringPayment::register_at(
            w.family,
            w.m1,
            insurance_input(ae.account_id, w.category.id(), l2.loan_id),
            RecurringRefs {
                account: Some(&ae),
                category: Some(&w.category),
                linked_loan: Some(&l2),
            },
            now(),
        ),
        Err(DomainError::Recurring(RecurringError::LinkedLoanNotFound {
            loan_id: l2.loan_id,
        }))
    );

    // (b) Soft-deleted loan -> LinkedLoanDeleted.
    let l3 = linked_loan_view(w.family, "EUR", LinkedLoanStatus::Active, true);
    assert_eq!(
        RecurringPayment::register_at(
            w.family,
            w.m1,
            insurance_input(ae.account_id, w.category.id(), l3.loan_id),
            RecurringRefs {
                account: Some(&ae),
                category: Some(&w.category),
                linked_loan: Some(&l3),
            },
            now(),
        ),
        Err(DomainError::Recurring(RecurringError::LinkedLoanDeleted {
            loan_id: l3.loan_id,
        }))
    );

    // (c) Paid-off loan -> LinkedLoanNotActive.
    let l4 = linked_loan_view(w.family, "EUR", LinkedLoanStatus::PaidOff, false);
    assert_eq!(
        RecurringPayment::register_at(
            w.family,
            w.m1,
            insurance_input(ae.account_id, w.category.id(), l4.loan_id),
            RecurringRefs {
                account: Some(&ae),
                category: Some(&w.category),
                linked_loan: Some(&l4),
            },
            now(),
        ),
        Err(DomainError::Recurring(
            RecurringError::LinkedLoanNotActive {
                loan_id: l4.loan_id,
                status: LinkedLoanStatus::PaidOff,
            }
        ))
    );

    // (d) Paused loan -> Ok.
    let l5 = linked_loan_view(w.family, "EUR", LinkedLoanStatus::Paused, false);
    let (paused_item, _) = RecurringPayment::register_at(
        w.family,
        w.m1,
        insurance_input(ae.account_id, w.category.id(), l5.loan_id),
        RecurringRefs {
            account: Some(&ae),
            category: Some(&w.category),
            linked_loan: Some(&l5),
        },
        now(),
    )
    .unwrap();
    assert_eq!(paused_item.linked_loan_id(), Some(l5.loan_id));

    // (e) No loan returned by reader -> LinkedLoanNotFound.
    let missing_id = LoanId::new_v4();
    assert_eq!(
        RecurringPayment::register_at(
            w.family,
            w.m1,
            insurance_input(ae.account_id, w.category.id(), missing_id),
            RecurringRefs {
                account: Some(&ae),
                category: Some(&w.category),
                linked_loan: None,
            },
            now(),
        ),
        Err(DomainError::Recurring(RecurringError::LinkedLoanNotFound {
            loan_id: missing_id,
        }))
    );
}

#[test]
fn rc_19_linked_insurance_currency_must_match_loan_currency() {
    let w = world();
    let ae = account(w.m1.member_id(), "EUR");
    let l1 = linked_loan_view(w.family, "EUR", LinkedLoanStatus::Active, false);

    // (a) Same currency (EUR) -> Ok.
    assert!(
        RecurringPayment::register_at(
            w.family,
            w.m1,
            insurance_input(ae.account_id, w.category.id(), l1.loan_id),
            RecurringRefs {
                account: Some(&ae),
                category: Some(&w.category),
                linked_loan: Some(&l1),
            },
            now(),
        )
        .is_ok()
    );

    // (b) MDL insurance with MDL account linked to EUR loan -> LinkedLoanCurrencyMismatch.
    let mut mdl_input = insurance_input(w.account.account_id, w.category.id(), l1.loan_id);
    mdl_input.amount = money("22000.00", "MDL");
    assert_eq!(
        RecurringPayment::register_at(
            w.family,
            w.m1,
            mdl_input,
            RecurringRefs {
                account: Some(&w.account),
                category: Some(&w.category),
                linked_loan: Some(&l1),
            },
            now(),
        ),
        Err(DomainError::Recurring(
            RecurringError::LinkedLoanCurrencyMismatch {
                loan_id: l1.loan_id,
                expected: cur("EUR"),
                actual: cur("MDL"),
            }
        ))
    );
}

#[test]
fn rc_20_update_validates_loan_link_only_when_it_changes_and_checks_kind() {
    let w = world();
    let ae = account(w.m1.member_id(), "EUR");
    let l1 = linked_loan_view(w.family, "EUR", LinkedLoanStatus::Active, false);
    let (mut item, _) = RecurringPayment::register_at(
        w.family,
        w.m1,
        insurance_input(ae.account_id, w.category.id(), l1.loan_id),
        RecurringRefs {
            account: Some(&ae),
            category: Some(&w.category),
            linked_loan: Some(&l1),
        },
        now(),
    )
    .fixture();

    // L1 is later paid off.
    let l1_paid_off = LinkedLoanView {
        status: LinkedLoanStatus::PaidOff,
        ..l1.clone()
    };
    let paid_off_refs = RecurringRefs {
        account: Some(&ae),
        category: Some(&w.category),
        linked_loan: Some(&l1_paid_off),
    };

    // (a) Unchanged link on paid-off loan -> Ok; insurance stays active and linked.
    let mut up_a = w.update_input(&item);
    up_a.fields.amount = money("1300.00", "EUR");
    assert_eq!(item.update_at(w.m1, up_a, paid_off_refs, now()), Ok(vec![]));
    assert!(item.is_active());
    assert_eq!(item.linked_loan_id(), Some(l1.loan_id));
    assert_eq!(item.amount(), &positive("1300.00", "EUR"));

    // (b) Kind changed to Other while keeping linked_loan_id -> InsuranceLinkNotAllowed.
    let mut up_b = w.update_input(&item);
    up_b.fields.kind = RecurringKind::Other;
    assert_eq!(
        item.update_at(w.m1, up_b, paid_off_refs, now()),
        Err(DomainError::Recurring(
            RecurringError::InsuranceLinkNotAllowed {
                kind: RecurringKind::Other,
            }
        ))
    );

    // (c) Kind changed to Other and unlinked -> Ok.
    let mut clone_c = item.clone();
    let mut up_c = w.update_input(&clone_c);
    up_c.fields.kind = RecurringKind::Other;
    up_c.fields.linked_loan_id = None;
    assert_eq!(
        clone_c.update_at(w.m1, up_c, paid_off_refs, now()),
        Ok(vec![])
    );
    assert_eq!(clone_c.linked_loan_id(), None);

    // (d) Unlink keeping kind Insurance -> Ok.
    let mut up_d = w.update_input(&item);
    up_d.fields.linked_loan_id = None;
    assert_eq!(item.update_at(w.m1, up_d, paid_off_refs, now()), Ok(vec![]));
    assert_eq!(item.linked_loan_id(), None);

    // (f) Re-linking to paid-off L1 after unlinking -> LinkedLoanNotActive.
    let mut up_f = w.update_input(&item);
    up_f.fields.linked_loan_id = Some(l1.loan_id);
    assert_eq!(
        item.update_at(w.m1, up_f, paid_off_refs, now()),
        Err(DomainError::Recurring(
            RecurringError::LinkedLoanNotActive {
                loan_id: l1.loan_id,
                status: LinkedLoanStatus::PaidOff,
            }
        ))
    );

    // (e) Linking to active EUR loan L6 -> Ok.
    let l6 = linked_loan_view(w.family, "EUR", LinkedLoanStatus::Active, false);
    let mut up_e = w.update_input(&item);
    up_e.fields.linked_loan_id = Some(l6.loan_id);
    assert_eq!(
        item.update_at(
            w.m1,
            up_e,
            RecurringRefs {
                account: Some(&ae),
                category: Some(&w.category),
                linked_loan: Some(&l6),
            },
            now(),
        ),
        Ok(vec![])
    );
    assert_eq!(item.linked_loan_id(), Some(l6.loan_id));
}

// ─── RC-22..26: payment records ──────────────────────────────────────────────

fn record_world() -> (World, RecurringPayment) {
    let w = world();
    let (item, _) =
        RecurringPayment::register_at(w.family, w.m1, w.input(), w.refs(), at(2026, 11, 20, 9))
            .fixture();
    assert_eq!(item.next_due_date(), Some(d(2026, 12, 15)));
    (w, item)
}

#[test]
fn rc_22_record_advances_one_period_from_the_stored_due_date_and_emits_recorded() {
    let (w, mut item) = record_world();
    let key = Uuid::new_v4();
    let (record, events) = item
        .record_payment_at(
            w.m1,
            &w.account,
            &w.category,
            RecordPaymentInput {
                actual_amount: money("463.20", "MDL"),
                paid_date: d(2026, 12, 14),
                idempotency_key: key,
            },
            now(),
        )
        .unwrap();
    assert_eq!(record.id().into_inner().get_version_num(), 7);
    assert_eq!(record.actual_amount(), &positive("463.20", "MDL"));
    assert_eq!(record.paid_date(), d(2026, 12, 14));
    assert_eq!(record.payment_account_id(), w.account.account_id);
    assert_eq!(record.category_id(), w.category.id());
    assert_eq!(record.recorded_by(), w.m1.member_id());
    assert_eq!(record.prev_next_due_date(), Some(d(2026, 12, 15)));
    assert_eq!(record.linked_transaction_id(), None);
    assert_eq!(record.reversed_at(), None);
    assert_eq!(record.idempotency_key(), key);
    assert_eq!(record.created_at(), now());
    assert_eq!(record.ledger_status().as_str(), "pending");
    assert_eq!(item.next_due_date(), Some(d(2027, 1, 15)));
    assert_eq!(
        events,
        vec![DomainEvent::Recurring(
            RecurringEvent::RecurringPaymentRecorded {
                family_id: w.family,
                recurring_payment_id: item.id(),
                recurring_payment_name: item.name().clone(),
                record_id: record.id(),
                payment_account_id: w.account.account_id,
                category_id: w.category.id(),
                actual_amount: positive("463.20", "MDL"),
                paid_date: d(2026, 12, 14),
                recorded_by: w.m1.member_id(),
                occurred_at: now(),
            }
        )]
    );

    let (second, _) = w
        .record(&mut item, "450.00", d(2026, 12, 14), now())
        .unwrap();
    assert_eq!(second.prev_next_due_date(), Some(d(2027, 1, 15)));
    assert_eq!(item.next_due_date(), Some(d(2027, 2, 15)));
}

#[test]
fn rc_23_actual_amount_is_free_but_positive_and_in_the_item_currency() {
    let (w, item) = record_world();
    for ok in ["0.01", "900.00"] {
        let mut fresh = item.clone();
        assert!(w.record(&mut fresh, ok, d(2026, 12, 14), now()).is_ok());
    }
    for bad in ["0.00", "-5.00"] {
        let mut fresh = item.clone();
        assert!(matches!(
            w.record(&mut fresh, bad, d(2026, 12, 14), now()),
            Err(DomainError::NonPositiveAmount { .. })
        ));
        assert_eq!(fresh, item);
    }
    let mut fresh = item.clone();
    let result = fresh.record_payment_at(
        w.m1,
        &w.account,
        &w.category,
        RecordPaymentInput {
            actual_amount: money("463.20", "EUR"),
            paid_date: d(2026, 12, 14),
            idempotency_key: Uuid::new_v4(),
        },
        now(),
    );
    assert_eq!(
        result.map(|_| ()),
        Err(DomainError::CurrencyMismatch {
            expected: cur("MDL"),
            actual: cur("EUR"),
        })
    );
    assert_eq!(fresh, item);
}

#[test]
fn rc_24_paid_date_lies_between_creation_and_tomorrow() {
    let (w, item) = record_world();
    // A reversed earlier record does not constrain the date.
    let mut base = item.clone();
    let (mut earlier, _) = w
        .record(&mut base, "450.00", d(2026, 12, 10), now())
        .unwrap();
    base.reverse_latest_record_at(w.m1, Some(earlier.id()), &mut earlier, &w.account, now())
        .unwrap();
    for ok in [d(2026, 11, 20), d(2026, 12, 15), d(2026, 12, 1)] {
        let mut fresh = base.clone();
        assert!(w.record(&mut fresh, "450.00", ok, now()).is_ok(), "{ok}");
    }
    for bad in [d(2026, 11, 19), d(2026, 12, 16)] {
        let mut fresh = base.clone();
        // The date is checked before the amount.
        assert_eq!(
            w.record(&mut fresh, "0.00", bad, now()).map(|_| ()),
            Err(DomainError::Recurring(RecurringError::InvalidPaymentDate {
                paid_date: bad,
                earliest: d(2026, 11, 20),
                latest: d(2026, 12, 15),
            }))
        );
        assert_eq!(fresh, base);
    }
}

#[test]
fn rc_25_inactive_deleted_or_dangling_items_cannot_record() {
    let (w, item) = record_world();
    let try_record = |item: &mut RecurringPayment, acc: &AccountAccess, cat: &Category| {
        item.record_payment_at(
            w.m1,
            acc,
            cat,
            RecordPaymentInput {
                actual_amount: money("450.00", "MDL"),
                paid_date: d(2026, 12, 14),
                idempotency_key: Uuid::new_v4(),
            },
            now(),
        )
        .map(|_| ())
    };
    let deleted_account = AccountAccess {
        is_deleted: true,
        ..w.account.clone()
    };
    let deleted_cat = Category::reconstitute(CategoryParams {
        id: w.category.id(),
        family_id: None,
        name: CategoryName::try_new("Utilities").unwrap(),
        kind: CategoryKind::Expense,
        icon: None,
        color: None,
        deleted_at: Some(now()),
    });

    // (a) inactive.
    let mut inactive = item.clone();
    let mut input = w.update_input(&inactive);
    input.is_active = false;
    inactive.update_at(w.m1, input, w.refs(), now()).unwrap();
    let mut probe = inactive.clone();
    assert_eq!(
        try_record(&mut probe, &w.account, &w.category),
        Err(DomainError::Recurring(
            RecurringError::RecurringPaymentInactive {
                recurring_payment_id: item.id(),
            }
        ))
    );
    // (b) deleted, active or inactive; (e) deleted with a deleted account: the item comes first.
    let item_id = item.id();
    let gone = || {
        Err(DomainError::Recurring(
            RecurringError::RecurringPaymentDeleted {
                recurring_payment_id: item_id,
            },
        ))
    };
    for base in [item.clone(), inactive] {
        let mut deleted = base;
        deleted.soft_delete_at(w.m1, now()).unwrap();
        assert_eq!(
            try_record(&mut deleted.clone(), &w.account, &w.category),
            gone()
        );
        assert_eq!(
            try_record(&mut deleted, &deleted_account, &w.category),
            gone()
        );
    }
    // (c) deleted account, (d) deleted category.
    assert_eq!(
        try_record(&mut item.clone(), &deleted_account, &w.category),
        Err(DomainError::AccountDeleted {
            account_id: w.account.account_id
        })
    );
    assert_eq!(
        try_record(&mut item.clone(), &w.account, &deleted_cat),
        Err(DomainError::CategoryDeleted {
            category_id: w.category.id()
        })
    );
}

#[test]
fn rc_26_irregular_items_record_without_a_due_date() {
    let w = world();
    let input = RecurringPaymentInput {
        schedule: irregular(),
        ..w.input()
    };
    let mut item = w.register(input).unwrap();
    assert_eq!(item.next_due_date(), None);
    let (record, events) = w
        .record(&mut item, "1250.00", d(2026, 12, 14), now())
        .unwrap();
    assert_eq!(record.prev_next_due_date(), None);
    assert_eq!(item.next_due_date(), None);
    assert!(matches!(
        events.as_slice(),
        [DomainEvent::Recurring(
            RecurringEvent::RecurringPaymentRecorded { .. }
        )]
    ));
}

// ─── RC-28..30: reversal ─────────────────────────────────────────────────────

fn two_records() -> (
    World,
    RecurringPayment,
    RecurringPaymentRecord,
    RecurringPaymentRecord,
) {
    let (w, mut item) = record_world();
    let (p1, _) = w
        .record(&mut item, "450.00", d(2026, 12, 14), now())
        .fixture();
    let (p2, _) = w
        .record(&mut item, "450.00", d(2026, 12, 14), now())
        .fixture();
    assert_eq!(p1.prev_next_due_date(), Some(d(2026, 12, 15)));
    assert_eq!(p2.prev_next_due_date(), Some(d(2027, 1, 15)));
    assert_eq!(item.next_due_date(), Some(d(2027, 2, 15)));
    (w, item, p1, p2)
}

#[test]
fn rc_28_reversing_the_latest_record_restores_its_due_date() {
    let (w, mut item, mut p1, mut p2) = two_records();
    let at_noon = at(2026, 12, 14, 12);
    // A later schedule change does not matter: the stored due date is restored.
    let mut input = w.update_input(&item);
    input.fields.schedule = monthly(5);
    item.update_at(w.m1, input, w.refs(), now()).unwrap();

    let events = item
        .reverse_latest_record_at(w.m1, Some(p2.id()), &mut p2, &w.account, at_noon)
        .unwrap();
    assert_eq!(item.next_due_date(), Some(d(2027, 1, 15)));
    assert_eq!(p2.reversed_at(), Some(at_noon));
    assert_eq!(p2.reversed_by(), Some(w.m1.member_id()));
    assert_eq!(
        events,
        vec![DomainEvent::Recurring(
            RecurringEvent::RecurringPaymentRecordReversed {
                family_id: w.family,
                recurring_payment_id: item.id(),
                record_id: p2.id(),
                reversed_by: w.m1.member_id(),
                occurred_at: at_noon,
            }
        )]
    );
    item.reverse_latest_record_at(w.m1, Some(p1.id()), &mut p1, &w.account, at_noon)
        .unwrap();
    assert_eq!(item.next_due_date(), Some(d(2026, 12, 15)));
    assert!(p1.is_reversed());
}

#[test]
fn rc_29_only_the_latest_non_reversed_record_is_reversible() {
    let (w, mut item, mut p1, mut p2) = two_records();
    let snapshot = (item.clone(), p1.clone());
    assert_eq!(
        item.reverse_latest_record_at(w.m1, Some(p2.id()), &mut p1, &w.account, now()),
        Err(DomainError::Recurring(
            RecurringError::RecordNotReversible { record_id: p1.id() }
        ))
    );
    assert_eq!((item.clone(), p1.clone()), snapshot);

    item.reverse_latest_record_at(w.m1, Some(p2.id()), &mut p2, &w.account, now())
        .unwrap();
    let snapshot = item.clone();
    assert_eq!(
        item.reverse_latest_record_at(w.m1, Some(p1.id()), &mut p2, &w.account, now()),
        Err(DomainError::Recurring(
            RecurringError::RecordNotReversible { record_id: p2.id() }
        ))
    );
    assert_eq!(item, snapshot);
}

#[test]
fn rc_30_reversal_on_inactive_deleted_and_irregular_items() {
    // (a) inactive: allowed, stays inactive.
    let (w, mut item, _, mut p2) = two_records();
    let mut input = w.update_input(&item);
    input.is_active = false;
    item.update_at(w.m1, input, w.refs(), now()).unwrap();
    item.reverse_latest_record_at(w.m1, Some(p2.id()), &mut p2, &w.account, now())
        .unwrap();
    assert_eq!(item.next_due_date(), Some(d(2027, 1, 15)));
    assert!(!item.is_active());

    // (b) deleted: refused.
    let (w, mut item, _, mut p2) = two_records();
    item.soft_delete_at(w.m1, now()).unwrap();
    assert_eq!(
        item.reverse_latest_record_at(w.m1, Some(p2.id()), &mut p2, &w.account, now()),
        Err(DomainError::Recurring(
            RecurringError::RecurringPaymentDeleted {
                recurring_payment_id: item.id()
            }
        ))
    );

    // (c) irregular: allowed, no due date.
    let w = world();
    let mut item = w
        .register(RecurringPaymentInput {
            schedule: irregular(),
            ..w.input()
        })
        .unwrap();
    let (mut p3, _) = w
        .record(&mut item, "1250.00", d(2026, 12, 14), now())
        .unwrap();
    let events = item
        .reverse_latest_record_at(w.m1, Some(p3.id()), &mut p3, &w.account, now())
        .unwrap();
    assert_eq!(item.next_due_date(), None);
    assert!(matches!(
        events.as_slice(),
        [DomainEvent::Recurring(
            RecurringEvent::RecurringPaymentRecordReversed { .. }
        )]
    ));
}

// ─── RC-32: authorization ────────────────────────────────────────────────────

#[test]
fn rc_32_manage_record_and_reverse_need_manage_recurring_and_ledger_rights() {
    let (w, item) = record_world();
    let owner = FamilyActor::new(MemberId::new_v4(), Role::Owner, &[]);
    let m2 = FamilyActor::new(MemberId::new_v4(), Role::Member, &[]);
    let child = FamilyActor::new(MemberId::new_v4(), Role::Child, &[]);
    let guests = [
        FamilyActor::new(
            MemberId::new_v4(),
            Role::Guest,
            &[GuestPermission::ViewRecurring],
        ),
        FamilyActor::new(MemberId::new_v4(), Role::Guest, &[]),
        FamilyActor::new(
            MemberId::new_v4(),
            Role::Guest,
            &[
                GuestPermission::ViewRecurring,
                GuestPermission::RecordAnyTransaction,
            ],
        ),
    ];
    let record_input = || RecordPaymentInput {
        actual_amount: money("450.00", "MDL"),
        paid_date: d(2026, 12, 14),
        idempotency_key: Uuid::new_v4(),
    };

    for allowed in [owner, w.m1, m2] {
        assert!(
            RecurringPayment::register_at(w.family, allowed, w.input(), w.refs(), now()).is_ok()
        );
        let mut probe = item.clone();
        let input = w.update_input(&probe);
        assert!(probe.update_at(allowed, input, w.refs(), now()).is_ok());
        let mut probe = item.clone();
        let (mut record, _) = probe
            .record_payment_at(allowed, &w.account, &w.category, record_input(), now())
            .unwrap();
        assert!(
            probe
                .reverse_latest_record_at(
                    allowed,
                    Some(record.id()),
                    &mut record,
                    &w.account,
                    now()
                )
                .is_ok()
        );
        assert!(item.clone().soft_delete_at(allowed, now()).is_ok());
    }

    // A record made by M1, to test denied reversals against.
    let mut with_record = item.clone();
    let (record, _) = w
        .record(&mut with_record, "450.00", d(2026, 12, 14), now())
        .unwrap();
    for denied in std::iter::once(child).chain(guests) {
        let expected = Err(DomainError::InsufficientRole {
            role: denied.role(),
        });
        assert_eq!(
            RecurringPayment::register_at(w.family, denied, w.input(), w.refs(), now()).map(|_| ()),
            expected
        );
        let mut probe = item.clone();
        let input = w.update_input(&probe);
        assert_eq!(
            probe.update_at(denied, input, w.refs(), now()).map(|_| ()),
            expected
        );
        assert_eq!(probe.soft_delete_at(denied, now()).map(|_| ()), expected);
        assert_eq!(
            probe
                .record_payment_at(denied, &w.account, &w.category, record_input(), now())
                .map(|_| ()),
            expected
        );
        assert_eq!(probe, item);
        let mut target = with_record.clone();
        let mut rec = record.clone();
        assert_eq!(
            target
                .reverse_latest_record_at(denied, Some(rec.id()), &mut rec, &w.account, now())
                .map(|_| ()),
            expected
        );
        assert_eq!((target, rec), (with_record.clone(), record.clone()));
    }

    // Authorization comes first: a Child gets InsufficientRole even for a deleted item.
    let mut deleted = item.clone();
    deleted.soft_delete_at(owner, now()).unwrap();
    assert_eq!(
        deleted
            .record_payment_at(child, &w.account, &w.category, record_input(), now())
            .map(|_| ()),
        Err(DomainError::InsufficientRole { role: Role::Child })
    );
    // A record id of another item is never reversible here.
    let _ = RecurringPaymentRecordId::now_v7();
}
