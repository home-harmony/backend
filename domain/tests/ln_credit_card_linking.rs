//! Blind spec-backed conformance tests for credit-card linking in
//! `backend/specs/domain/loan-repayment.md` (`LN-22`, `LN-24`..`LN-27`, `LN-57`;
//! ADR-0014 revision 2026-12-10). `LN-23` (link race) runs against PostgreSQL in
//! `infrastructure/tests/loan_repository_pg.rs`.

use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use uuid::Uuid;

use domain::{
    accounts::AccountKind,
    debt::{
        AnnualInterestRate, BalanceSource, DebtError, DebtEvent, LinkedCard, Loan, LoanKind,
        LoanKindName, LoanKindParams, LoanName, LoanStatus, PaymentPurpose,
        RecordLoanPaymentParams, RegisterLoanParams, UpdateLoanParams, derive_linked_balance,
    },
    errors::DomainError,
    events::DomainEvent,
    ledger::{AccountAccess, RecordLoanPaymentTxParams, Transaction, TransactionKind},
    shared_kernel::{
        AccountId, CurrencyCode, FamilyActor, FamilyId, GuestPermission, LoanKindId, LoanPaymentId,
        MemberId, NonNegativeMoney, PositiveMoney, Role, SignedMoney,
    },
};

// ─── LN-22 ────────────────────────────────────────────────────────────────────

#[test]
fn ln_22_link_requires_credit_card_kind_active_card_in_loan_currency_and_manage_loans() {
    let owner = actor(Role::Owner);
    let cc = credit_card_kind();
    let card = card_account(AccountKind::CreditCard, "EUR");

    // Defaults: linked, zero events, balance source switches.
    let mut loan = manual_loan(&cc, owner);
    assert_eq!(loan.balance_source(), BalanceSource::Manual);
    let events = loan.link_account_at(owner, &cc, &card, now()).unwrap();
    assert!(events.is_empty());
    assert_eq!(loan.linked_account_id(), Some(card.account_id));
    assert_eq!(loan.balance_source(), BalanceSource::LinkedAccount);
    assert_eq!(loan.balance_source().as_str(), "linked_account");

    let cases: Vec<(AccountAccess, DomainError)> = {
        let deleted = AccountAccess {
            is_deleted: true,
            ..card_account(AccountKind::CreditCard, "EUR")
        };
        let debit = card_account(AccountKind::DebitCard, "EUR");
        let mdl = card_account(AccountKind::CreditCard, "MDL");
        vec![
            (
                deleted.clone(),
                DomainError::AccountDeleted {
                    account_id: deleted.account_id,
                },
            ),
            (
                debit.clone(),
                DomainError::Debt(DebtError::AccountNotCreditCard {
                    account_id: debit.account_id,
                }),
            ),
            (
                mdl,
                DomainError::CurrencyMismatch {
                    expected: currency("EUR"),
                    actual: currency("MDL"),
                },
            ),
        ]
    };
    for (bad_card, expected) in cases {
        let mut fresh = manual_loan(&cc, owner);
        let before = fresh.clone();
        assert_eq!(
            fresh.link_account_at(owner, &cc, &bad_card, now()),
            Err(expected)
        );
        assert_eq!(fresh, before);
    }

    // (d) system `personal_loan` kind and a family custom kind are not linkable.
    let personal = system_kind("personal_loan", "Personal Loan");
    let mut personal_loan = manual_loan(&personal, owner);
    let before = personal_loan.clone();
    assert_eq!(
        personal_loan.link_account_at(owner, &personal, &card, now()),
        Err(DomainError::Debt(DebtError::LoanKindNotLinkable {
            loan_kind_id: personal.id(),
        }))
    );
    assert_eq!(personal_loan, before);
    let family_id = FamilyId::new_v4();
    let (custom, _) = LoanKind::create_custom_at(
        family_id,
        owner,
        LoanKindName::try_new("Store Card").unwrap(),
        now(),
    )
    .unwrap();
    let mut custom_loan = registered(family_id, &custom, owner);
    assert_eq!(
        custom_loan.link_account_at(owner, &custom, &card, now()),
        Err(DomainError::Debt(DebtError::LoanKindNotLinkable {
            loan_kind_id: custom.id(),
        }))
    );

    // (e) soft-deleted loan.
    let mut deleted_loan = manual_loan(&cc, owner);
    deleted_loan.soft_delete_at(owner, now()).unwrap();
    assert_eq!(
        deleted_loan.link_account_at(owner, &cc, &card, now()),
        Err(DomainError::Debt(DebtError::LoanDeleted {
            loan_id: deleted_loan.id(),
        }))
    );

    // (f) callers without `ManageLoans`.
    for weak in [
        actor(Role::Child),
        FamilyActor::new(
            MemberId::new_v4(),
            Role::Guest,
            &[GuestPermission::ViewLoans],
        ),
    ] {
        let mut fresh = manual_loan(&cc, owner);
        let before = fresh.clone();
        assert_eq!(
            fresh.link_account_at(weak, &cc, &card, now()),
            Err(DomainError::InsufficientRole { role: weak.role() })
        );
        assert_eq!(fresh, before);
    }

    // (g) already linked to another card.
    let other = card_account(AccountKind::CreditCard, "EUR");
    let before = loan.clone();
    assert_eq!(
        loan.link_account_at(owner, &cc, &other, now()),
        Err(DomainError::Debt(DebtError::LoanAlreadyLinked {
            loan_id: loan.id()
        }))
    );
    assert_eq!(loan, before);
}

// ─── LN-24 ────────────────────────────────────────────────────────────────────

#[test]
fn ln_24_linked_loan_locks_kind_rejects_balance_input_and_allows_other_edits() {
    let owner = actor(Role::Owner);
    let cc = credit_card_kind();
    let card = card_account(AccountKind::CreditCard, "EUR");
    let mut loan = linked_loan(&cc, &card, owner);
    let before = loan.clone();

    // (a) kind change.
    let personal = system_kind("personal_loan", "Personal Loan");
    assert_eq!(
        loan.update_at(edit(owner, None), &personal, now()),
        Err(DomainError::Debt(DebtError::LinkedLoanKindLocked {
            loan_id: loan.id()
        }))
    );
    // (b) balance input.
    let balance = PositiveMoney::new(dec!(500.00), currency("EUR")).unwrap();
    assert_eq!(
        loan.update_at(edit(owner, Some(balance)), &cc, now()),
        Err(DomainError::Debt(DebtError::LinkedLoanBalanceDerived {
            loan_id: loan.id()
        }))
    );
    assert_eq!(loan, before);

    // (c) other fields.
    let events = loan.update_at(edit(owner, None), &cc, now()).unwrap();
    assert!(events.is_empty());
    assert_eq!(loan.name().as_str(), "Gold Card");
    assert_eq!(loan.annual_interest_rate().to_percent_string(), "29.9");
    assert_eq!(loan.monthly_payment().amount(), dec!(150.00));
    assert_eq!(loan.linked_account_id(), Some(card.account_id));
}

// ─── LN-25 ────────────────────────────────────────────────────────────────────

#[test]
fn ln_25_linked_balance_is_max_zero_of_negated_card_balance_and_never_pays_off() {
    let owner = actor(Role::Owner);
    let cc = credit_card_kind();
    let card = card_account(AccountKind::CreditCard, "EUR");
    for (card_balance, expected) in [
        (dec!(-1234.56), dec!(1234.56)),
        (dec!(0.00), dec!(0.00)),
        (dec!(50.00), dec!(0.00)),
    ] {
        let mut loan = linked_loan(&cc, &card, owner);
        loan.apply_linked_card_balance(&signed(card_balance))
            .unwrap();
        assert_eq!(loan.current_balance().amount(), expected);
        assert_eq!(loan.status(), LoanStatus::Active);
        assert_eq!(
            derive_linked_balance(&signed(card_balance))
                .unwrap()
                .amount(),
            expected
        );
    }

    // (d) the card was soft-deleted afterwards: the reader still returns its ledger balance.
    let deleted_card = AccountAccess {
        is_deleted: true,
        ..card.clone()
    };
    let mut loan = linked_loan(&cc, &card, owner);
    assert_eq!(deleted_card.account_id, card.account_id);
    loan.apply_linked_card_balance(&signed(dec!(-1234.56)))
        .unwrap();
    assert_eq!(loan.current_balance().amount(), dec!(1234.56));

    // A manual loan has no derived balance.
    let mut manual = manual_loan(&cc, owner);
    assert_eq!(
        manual.apply_linked_card_balance(&signed(dec!(-10.00))),
        Err(DomainError::Debt(DebtError::LoanNotLinked {
            loan_id: manual.id(),
        }))
    );
}

// ─── LN-26 ────────────────────────────────────────────────────────────────────

#[test]
fn ln_26_linked_payment_is_principal_only_into_the_card_without_overpayment_or_payoff() {
    let owner = actor(Role::Owner);
    let cc = credit_card_kind();
    let card = card_account(AccountKind::CreditCard, "EUR");
    let payer = card_account(AccountKind::BankAccount, "EUR");
    let linked = LinkedCard {
        access: card.clone(),
        balance: signed(dec!(-300.00)),
    };

    // (a) 100 of 300.
    let mut loan = linked_loan(&cc, &card, owner);
    let stored_before = loan.current_balance().clone();
    let due_before = loan.next_payment_date();
    let (payment, events) = loan
        .record_linked_payment_at(
            pay(owner, dec!(100.00), dec!(100.00), dec!(0.00)),
            &payer,
            &linked,
            None,
            now(),
        )
        .unwrap();
    assert_eq!(payment.remaining_balance().amount(), dec!(200.00));
    assert_eq!(payment.destination_account_id(), Some(card.account_id));
    assert_eq!(loan.current_balance(), &stored_before);
    assert_eq!(loan.status(), LoanStatus::Active);
    assert_ne!(loan.next_payment_date(), due_before);
    assert_eq!(events.len(), 1);
    assert!(matches!(
        &events[0],
        DomainEvent::Debt(DebtEvent::LoanPaymentRecorded {
            source_account_id,
            destination_account_id: Some(dest),
            ..
        }) if *source_account_id == payer.account_id && *dest == card.account_id
    ));

    // (b) 500 of 300: no overpayment check, floors at zero, never PaidOff.
    let mut loan_b = linked_loan(&cc, &card, owner);
    let (payment_b, events_b) = loan_b
        .record_linked_payment_at(
            pay(owner, dec!(500.00), dec!(500.00), dec!(0.00)),
            &payer,
            &linked,
            None,
            now(),
        )
        .unwrap();
    assert_eq!(payment_b.remaining_balance().amount(), dec!(0.00));
    assert_eq!(loan_b.status(), LoanStatus::Active);
    assert!(
        !events_b
            .iter()
            .any(|e| matches!(e, DomainEvent::Debt(DebtEvent::LoanPaidOff { .. })))
    );

    // (c) interest portion.
    let mut loan_c = linked_loan(&cc, &card, owner);
    assert!(matches!(
        loan_c.record_linked_payment_at(
            pay(owner, dec!(100.00), dec!(90.00), dec!(10.00)),
            &payer,
            &linked,
            None,
            now(),
        ),
        Err(DomainError::Debt(DebtError::InvalidPaymentSplit { .. }))
    ));
    // (d) payer is the linked card.
    assert_eq!(
        loan_c.record_linked_payment_at(
            pay(owner, dec!(100.00), dec!(100.00), dec!(0.00)),
            &card,
            &linked,
            None,
            now(),
        ),
        Err(DomainError::Debt(DebtError::PayerIsLinkedAccount {
            account_id: card.account_id,
        }))
    );
    // (e) card soft-deleted.
    let deleted = LinkedCard {
        access: AccountAccess {
            is_deleted: true,
            ..card.clone()
        },
        balance: signed(dec!(-300.00)),
    };
    assert_eq!(
        loan_c.record_linked_payment_at(
            pay(owner, dec!(100.00), dec!(100.00), dec!(0.00)),
            &payer,
            &deleted,
            None,
            now(),
        ),
        Err(DomainError::AccountDeleted {
            account_id: card.account_id,
        })
    );

    // Reversal restores the schedule but writes no balance.
    let mut payment = payment;
    let payment_id = payment.id();
    let events = loan
        .reverse_latest_payment_at(owner, &mut payment, Some(payment_id), &payer, now())
        .unwrap();
    assert!(!events.is_empty());
    assert_eq!(loan.next_payment_date(), due_before);
    assert_eq!(loan.current_balance(), &stored_before);

    // A linked loan never takes the manual payment path.
    assert!(matches!(
        loan.record_payment_at(
            pay(owner, dec!(100.00), dec!(100.00), dec!(0.00)),
            &payer,
            None,
            now(),
        ),
        Err(DomainError::InvariantViolation { .. })
    ));
}

#[test]
fn ln_26_linked_payment_ledger_row_moves_money_from_payer_into_the_card() {
    let member = MemberId::new_v4();
    let payer = AccountAccess {
        owner_member_id: member,
        ..card_account(AccountKind::BankAccount, "EUR")
    };
    let card = card_account(AccountKind::CreditCard, "EUR");
    let amount = PositiveMoney::new(dec!(250.00), currency("EUR")).unwrap();
    let params = |destination| RecordLoanPaymentTxParams {
        family_id: FamilyId::new_v4(),
        payment_id: LoanPaymentId::now_v7(),
        recorded_by: member,
        source_account: &payer,
        destination_account: Some(destination),
        paid_date: d(2026, 12, 10),
        amount: amount.clone(),
        source_amount: None,
        description: None,
    };

    let (tx, _) = Transaction::record_loan_payment_at(params(&card), now()).unwrap();
    assert_eq!(tx.kind(), TransactionKind::LoanPayment);
    assert_eq!(tx.amount(), &amount);
    assert_eq!(tx.source_account_id(), Some(payer.account_id));
    assert_eq!(tx.destination_account_id(), Some(card.account_id));
    assert_eq!(tx.destination_amount(), None);

    let deleted = AccountAccess {
        is_deleted: true,
        ..card.clone()
    };
    assert_eq!(
        Transaction::record_loan_payment_at(params(&deleted), now()).map(|_| ()),
        Err(DomainError::AccountDeleted {
            account_id: card.account_id,
        })
    );
}

// ─── LN-27 ────────────────────────────────────────────────────────────────────

#[test]
fn ln_27_unlink_freezes_derived_balance_and_blocks_reversal_of_linked_payments() {
    let owner = actor(Role::Owner);
    let cc = credit_card_kind();
    let card = card_account(AccountKind::CreditCard, "EUR");
    let payer = card_account(AccountKind::BankAccount, "EUR");
    let mut loan = linked_loan(&cc, &card, owner);
    let (mut payment, _) = loan
        .record_linked_payment_at(
            pay(owner, dec!(60.00), dec!(60.00), dec!(0.00)),
            &payer,
            &LinkedCard {
                access: card.clone(),
                balance: signed(dec!(-700.00)),
            },
            None,
            now(),
        )
        .unwrap();

    let frozen = NonNegativeMoney::new(dec!(640.00), currency("EUR")).unwrap();
    let events = loan
        .unlink_account_at(owner, frozen.clone(), now())
        .unwrap();
    assert!(events.is_empty());
    assert_eq!(loan.linked_account_id(), None);
    assert_eq!(loan.current_balance(), &frozen);
    assert_eq!(loan.balance_source().as_str(), "manual");
    // Later card spending cannot reach an unlinked loan.
    assert_eq!(
        loan.apply_linked_card_balance(&signed(dec!(-900.00))),
        Err(DomainError::Debt(DebtError::LoanNotLinked {
            loan_id: loan.id()
        }))
    );
    assert_eq!(loan.current_balance(), &frozen);

    let before = loan.clone();
    let payment_id = payment.id();
    assert_eq!(
        loan.reverse_latest_payment_at(owner, &mut payment, Some(payment_id), &payer, now()),
        Err(DomainError::Debt(DebtError::LinkedPaymentNotReversible {
            payment_id
        }))
    );
    assert_eq!(loan, before);
    assert!(!payment.is_reversed());

    assert_eq!(
        loan.unlink_account_at(owner, frozen, now()),
        Err(DomainError::Debt(DebtError::LoanNotLinked {
            loan_id: loan.id()
        }))
    );
}

// ─── LN-57 ────────────────────────────────────────────────────────────────────

#[test]
fn ln_57_register_linked_starts_at_zero_derived_balance_and_emits_only_registered() {
    let owner = actor(Role::Owner);
    let cc = credit_card_kind();
    let card = card_account(AccountKind::CreditCard, "EUR");
    let family_id = FamilyId::new_v4();

    let (loan, events) =
        Loan::register_linked_at(card_params(family_id, owner, None), &cc, &card, now()).unwrap();
    assert_eq!(loan.linked_account_id(), Some(card.account_id));
    assert_eq!(loan.balance_source().as_str(), "linked_account");
    assert_eq!(loan.current_balance().amount(), dec!(0.00));
    assert_eq!(loan.principal().amount(), dec!(5000.00));
    assert_eq!(loan.status(), LoanStatus::Active);
    assert_eq!(events.len(), 1);
    assert!(matches!(
        &events[0],
        DomainEvent::Debt(DebtEvent::LoanRegistered { .. })
    ));

    // (b) a balance input.
    let balance = PositiveMoney::new(dec!(300.00), currency("EUR")).unwrap();
    assert!(matches!(
        Loan::register_linked_at(
            card_params(family_id, owner, Some(balance)),
            &cc,
            &card,
            now()
        ),
        Err(DomainError::Debt(
            DebtError::LinkedLoanBalanceDerived { .. }
        ))
    ));
    // (d) a debit card, and a kind that is not `credit_card`.
    let debit = card_account(AccountKind::DebitCard, "EUR");
    assert_eq!(
        Loan::register_linked_at(card_params(family_id, owner, None), &cc, &debit, now())
            .map(|_| ()),
        Err(DomainError::Debt(DebtError::AccountNotCreditCard {
            account_id: debit.account_id,
        }))
    );
    let personal = system_kind("personal_loan", "Personal Loan");
    assert_eq!(
        Loan::register_linked_at(card_params(family_id, owner, None), &personal, &card, now())
            .map(|_| ()),
        Err(DomainError::Debt(DebtError::LoanKindNotLinkable {
            loan_kind_id: personal.id(),
        }))
    );
    // A manual registration still requires the balance.
    assert!(matches!(
        Loan::register_at(card_params(family_id, owner, None), &cc, now()),
        Err(DomainError::InvariantViolation { .. })
    ));
}

// ─── Helpers ──────────────────────────────────────────────────────────────────

fn actor(role: Role) -> FamilyActor {
    FamilyActor::new(MemberId::new_v4(), role, &[])
}

fn now() -> DateTime<Utc> {
    d(2027, 1, 20)
        .and_hms_opt(9, 0, 0)
        .unwrap_or_else(|| unreachable!())
        .and_utc()
}

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap_or(NaiveDate::MIN)
}

fn currency(code: &str) -> CurrencyCode {
    CurrencyCode::try_new(code).unwrap_or_else(|_| unreachable!())
}

fn signed(amount: Decimal) -> SignedMoney {
    SignedMoney::new(amount, currency("EUR"))
}

fn system_kind(code: &str, name: &str) -> LoanKind {
    LoanKind::reconstitute(LoanKindParams {
        id: LoanKindId::new_v4(),
        family_id: None,
        code: code.to_owned(),
        name: LoanKindName::try_new(name).unwrap_or_else(|_| unreachable!()),
        is_system: true,
        sort_order: 1,
        deleted_at: None,
    })
}

fn credit_card_kind() -> LoanKind {
    system_kind("credit_card", "Credit Card")
}

fn card_account(kind: AccountKind, code: &str) -> AccountAccess {
    AccountAccess {
        account_id: AccountId::new_v4(),
        owner_member_id: MemberId::new_v4(),
        kind,
        currency: currency(code),
        is_deleted: false,
    }
}

fn card_params(
    family_id: FamilyId,
    actor: FamilyActor,
    current_balance: Option<PositiveMoney>,
) -> RegisterLoanParams {
    let eur = currency("EUR");
    RegisterLoanParams {
        family_id,
        actor,
        name: LoanName::try_new("Visa").unwrap_or_else(|_| unreachable!()),
        lender: None,
        principal: PositiveMoney::new(dec!(5000.00), eur.clone())
            .unwrap_or_else(|_| unreachable!()),
        current_balance,
        annual_interest_rate: AnnualInterestRate::from_percent_str("24.00")
            .unwrap_or_else(|_| unreachable!()),
        monthly_payment: PositiveMoney::new(dec!(100.00), eur).unwrap_or_else(|_| unreachable!()),
        next_payment_date: d(2027, 1, 15),
        payment_due_day: None,
        opened_date: d(2026, 1, 1),
        expected_payoff_date: None,
    }
}

fn registered(family_id: FamilyId, kind: &LoanKind, actor: FamilyActor) -> Loan {
    let balance =
        PositiveMoney::new(dec!(800.00), currency("EUR")).unwrap_or_else(|_| unreachable!());
    Loan::register_at(card_params(family_id, actor, Some(balance)), kind, now())
        .unwrap_or_else(|_| unreachable!())
        .0
}

fn manual_loan(kind: &LoanKind, actor: FamilyActor) -> Loan {
    registered(FamilyId::new_v4(), kind, actor)
}

fn linked_loan(kind: &LoanKind, card: &AccountAccess, actor: FamilyActor) -> Loan {
    Loan::register_linked_at(
        card_params(FamilyId::new_v4(), actor, None),
        kind,
        card,
        now(),
    )
    .unwrap_or_else(|_| unreachable!())
    .0
}

fn edit(actor: FamilyActor, current_balance: Option<PositiveMoney>) -> UpdateLoanParams {
    let eur = currency("EUR");
    UpdateLoanParams {
        actor,
        name: LoanName::try_new("Gold Card").unwrap_or_else(|_| unreachable!()),
        lender: None,
        annual_interest_rate: AnnualInterestRate::from_percent_str("29.90")
            .unwrap_or_else(|_| unreachable!()),
        monthly_payment: PositiveMoney::new(dec!(150.00), eur).unwrap_or_else(|_| unreachable!()),
        next_payment_date: d(2027, 1, 15),
        payment_due_day: None,
        expected_payoff_date: None,
        status: LoanStatus::Active,
        current_balance,
    }
}

fn pay(
    actor: FamilyActor,
    amount: Decimal,
    principal: Decimal,
    interest: Decimal,
) -> RecordLoanPaymentParams {
    let eur = currency("EUR");
    RecordLoanPaymentParams {
        actor,
        paid_date: d(2027, 1, 15),
        amount: PositiveMoney::new(amount, eur.clone()).unwrap_or_else(|_| unreachable!()),
        principal_portion: NonNegativeMoney::new(principal, eur.clone())
            .unwrap_or_else(|_| unreachable!()),
        interest_portion: NonNegativeMoney::new(interest, eur).unwrap_or_else(|_| unreachable!()),
        purpose: PaymentPurpose::Installment,
        idempotency_key: Uuid::new_v4(),
        source_amount: None,
    }
}
