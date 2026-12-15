//! Blind spec-backed conformance tests for `backend/specs/domain/loan-repayment.md`
//! (`LN-03`..`LN-08`, `LN-10`..`LN-11`, `LN-13`..`LN-20`, `LN-28`..`LN-30`, `LN-32`..`LN-43`,
//! `LN-46`, `LN-49`, `LN-50`).

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, NaiveDate, Utc};
use proptest::prelude::{ProptestConfig, prop, prop_assert, prop_assert_eq, prop_oneof, proptest};
use proptest::strategy::Strategy as PropStrategy;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use uuid::Uuid;

use domain::{
    accounts::AccountKind,
    debt::{
        AnnualInterestRate, DebtError, DebtEvent, ExcludedLoan, Loan, LoanKind, LoanKindName,
        LoanKindParams, LoanName, LoanStatus, PaymentPurpose, PlanLoanInput, PlanLoanStatus,
        PlanResult, RecordLoanPaymentParams, RegisterLoanParams, RepaymentPlanCalculator,
        RepaymentPlanInput, Strategy, UpdateLoanParams, plan_loan_input_from_loan,
    },
    errors::DomainError,
    events::DomainEvent,
    ledger::AccountAccess,
    shared_kernel::{
        AccountId, CurrencyCode, FamilyActor, FamilyId, GuestPermission, LoanId, LoanKindId,
        MemberId, NonNegativeMoney, PositiveMoney, Role, YearMonth,
    },
};

#[test]
fn ln_03_system_loan_kind_rejects_rename_and_soft_delete() {
    let mut kind = system_kind().unwrap();
    let owner = actor(Role::Owner);
    let new_name = LoanKindName::try_new("Renamed").unwrap();

    assert_eq!(
        kind.rename_at(owner, new_name, base_time()),
        Err(DomainError::Debt(DebtError::CannotModifySystemLoanKind {
            loan_kind_id: kind.id(),
        }))
    );
    assert_eq!(
        kind.soft_delete_at(owner, base_time()),
        Err(DomainError::Debt(DebtError::CannotModifySystemLoanKind {
            loan_kind_id: kind.id(),
        }))
    );
    assert_eq!(kind.name().as_str(), "Mortgage");
    assert!(!kind.is_deleted());
}

#[test]
fn ln_04_create_custom_loan_kind_generates_code_and_emits_event() {
    let family_id = FamilyId::new_v4();
    let name = LoanKindName::try_new("Credit Prima Casa").unwrap();
    let now = base_time();
    let (kind, events) =
        LoanKind::create_custom_at(family_id, actor(Role::Member), name.clone(), now).unwrap();

    assert_eq!(kind.family_id(), Some(family_id));
    assert!(!kind.is_system());
    assert!(!kind.is_deleted());
    assert!(kind.code().starts_with("custom_") && kind.code().len() == 19);
    assert!(
        kind.code()[7..]
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    );
    assert!(matches!(
        events.as_slice(),
        [DomainEvent::Debt(DebtEvent::LoanKindCreated { family_id: f, loan_kind_id, code, name: n, occurred_at })]
            if *f == family_id && *loan_kind_id == kind.id() && code == kind.code() && n == &name && *occurred_at == now
    ));
    assert_eq!(
        LoanKind::create_custom_at(family_id, actor(Role::Guest), name, now),
        Err(DomainError::InsufficientRole { role: Role::Guest })
    );
}

#[test]
fn ln_05_soft_deleted_loan_kind_preserves_loan_ref_blocks_new_uses_and_allows_unchanged_kind_edits()
{
    let family_id = FamilyId::new_v4();
    let owner = actor(Role::Owner);
    let now = base_time();
    let (mut kind, _) = LoanKind::create_custom_at(
        family_id,
        owner,
        LoanKindName::try_new("Prima Casa").unwrap(),
        now,
    )
    .unwrap();
    let (k1, _) = LoanKind::create_custom_at(
        family_id,
        owner,
        LoanKindName::try_new("Other").unwrap(),
        now,
    )
    .unwrap();
    let (mut loan, _) =
        Loan::register_at(sample_loan_params(family_id, owner).unwrap(), &kind, now).unwrap();
    let (mut loan2, _) =
        Loan::register_at(sample_loan_params(family_id, owner).unwrap(), &k1, now).unwrap();

    let events = kind
        .soft_delete_at(owner, now + Duration::minutes(1))
        .unwrap();
    assert!(events.is_empty());
    assert_eq!(kind.deleted_at(), Some(now + Duration::minutes(1)));
    assert_eq!(loan.loan_kind_id(), kind.id());
    assert_eq!(
        Loan::register_at(sample_loan_params(family_id, owner).unwrap(), &kind, now),
        Err(DomainError::Debt(DebtError::LoanKindDeleted {
            loan_kind_id: kind.id(),
        }))
    );
    assert_eq!(
        kind.rename_at(owner, LoanKindName::try_new("Renamed").unwrap(), now),
        Err(DomainError::Debt(DebtError::LoanKindDeleted {
            loan_kind_id: kind.id(),
        }))
    );

    // (d) loan_kind_id unchanged: the deleted kind is not re-validated.
    let events = loan
        .update_at(update_status_params(owner, LoanStatus::Paused), &kind, now)
        .unwrap();
    assert!(events.is_empty());
    assert_eq!(loan.status(), LoanStatus::Paused);
    assert_eq!(loan.name().as_str(), "Apartment");
    assert_eq!(loan.loan_kind_id(), kind.id());

    // (e) switching another loan to the deleted kind is rejected.
    assert_eq!(
        loan2.update_at(update_status_params(owner, LoanStatus::Active), &kind, now),
        Err(DomainError::Debt(DebtError::LoanKindDeleted {
            loan_kind_id: kind.id(),
        }))
    );
    assert_eq!(loan2.loan_kind_id(), k1.id());
}

#[test]
fn ln_06_register_loan_validates_currency_positive_balance_and_allows_capitalized_balance() {
    let family_id = FamilyId::new_v4();
    let owner = actor(Role::Owner);
    let kind = system_kind().unwrap();
    let eur = CurrencyCode::try_new("EUR").unwrap();
    let mdl = CurrencyCode::try_new("MDL").unwrap();
    let now = base_time();

    let mut params = sample_loan_params(family_id, owner).unwrap();
    params.current_balance = Some(PositiveMoney::new(dec!(7500.00), eur.clone()).unwrap());
    params.next_payment_date = d(2026, 12, 15);
    params.opened_date = d(2025, 3, 1);
    let (loan, events) = Loan::register_at(params, &kind, now).unwrap();
    assert_eq!(loan.status(), LoanStatus::Active);
    assert_eq!(loan.id().into_inner().get_version_num(), 4);
    assert_eq!(loan.payment_due_day(), 15);
    assert!(matches!(
        events.as_slice(),
        [DomainEvent::Debt(DebtEvent::LoanRegistered { family_id: f, loan_id, loan_kind_id, principal, occurred_at, .. })]
            if *f == family_id && *loan_id == loan.id() && *loan_kind_id == kind.id()
                && principal.amount() == dec!(10000.00) && *occurred_at == now
    ));

    let mut capitalized = sample_loan_params(family_id, owner).unwrap();
    capitalized.current_balance = Some(PositiveMoney::new(dec!(10500.00), eur.clone()).unwrap());
    let (cap_loan, _) = Loan::register_at(capitalized, &kind, now).unwrap();
    assert_eq!(cap_loan.current_balance().amount(), dec!(10500.00));

    let mut bad_bal_currency = sample_loan_params(family_id, owner).unwrap();
    bad_bal_currency.current_balance =
        Some(PositiveMoney::new(dec!(7500.00), mdl.clone()).unwrap());
    assert_eq!(
        Loan::register_at(bad_bal_currency, &kind, now),
        Err(DomainError::CurrencyMismatch {
            expected: eur.clone(),
            actual: mdl.clone(),
        })
    );

    let mut bad_monthly_currency = sample_loan_params(family_id, owner).unwrap();
    bad_monthly_currency.monthly_payment = PositiveMoney::new(dec!(250.00), mdl.clone()).unwrap();
    assert_eq!(
        Loan::register_at(bad_monthly_currency, &kind, now),
        Err(DomainError::CurrencyMismatch {
            expected: eur.clone(),
            actual: mdl,
        })
    );

    assert!(matches!(
        PositiveMoney::new(dec!(0.00), eur),
        Err(DomainError::NonPositiveAmount { .. })
    ));
}

#[test]
fn ln_07_update_loan_mutates_allowed_fields_and_preserves_immutables() {
    let family_id = FamilyId::new_v4();
    let owner = actor(Role::Owner);
    let k1 = system_kind().unwrap();
    let (k2, _) = LoanKind::create_custom_at(
        family_id,
        owner,
        LoanKindName::try_new("Custom").unwrap(),
        base_time(),
    )
    .unwrap();
    let eur = CurrencyCode::try_new("EUR").unwrap();
    let mdl = CurrencyCode::try_new("USD").unwrap();
    let now = base_time();

    let mut params = sample_loan_params(family_id, owner).unwrap();
    params.opened_date = d(2025, 3, 1);
    let (mut loan, _) = Loan::register_at(params, &k1, now).unwrap();
    let original_balance = loan.current_balance().clone();

    let upd = UpdateLoanParams {
        actor: owner,
        name: LoanName::try_new("Refinanced").unwrap(),
        lender: None,
        annual_interest_rate: AnnualInterestRate::from_percent_str("6.25").unwrap(),
        monthly_payment: PositiveMoney::new(dec!(300.00), eur).unwrap(),
        next_payment_date: d(2027, 1, 20),
        payment_due_day: Some(20),
        expected_payoff_date: Some(d(2029, 1, 20)),
        status: LoanStatus::Active,
        current_balance: None,
    };
    let events = loan.update_at(upd, &k2, now).unwrap();
    assert!(events.is_empty());
    assert_eq!(loan.name().as_str(), "Refinanced");
    assert_eq!(loan.loan_kind_id(), k2.id());
    assert_eq!(loan.principal().amount(), dec!(10000.00));
    assert_eq!(loan.opened_date(), d(2025, 3, 1));
    assert_eq!(loan.current_balance(), &original_balance);
    assert_eq!(loan.payment_due_day(), 20);

    let bad_curr_upd = UpdateLoanParams {
        actor: owner,
        name: LoanName::try_new("Bad").unwrap(),
        lender: None,
        annual_interest_rate: AnnualInterestRate::from_percent_str("6.25").unwrap(),
        monthly_payment: PositiveMoney::new(dec!(300.00), mdl).unwrap(),
        next_payment_date: d(2027, 1, 20),
        payment_due_day: None,
        expected_payoff_date: None,
        status: LoanStatus::Active,
        current_balance: None,
    };
    assert!(matches!(
        loan.update_at(bad_curr_upd, &k2, now),
        Err(DomainError::CurrencyMismatch { .. })
    ));
    assert_eq!(loan.name().as_str(), "Refinanced");
    assert_eq!(loan.monthly_payment().amount(), dec!(300.00));
}

#[test]
fn ln_08_status_transitions_allow_active_paused_and_paidoff_field_edits_only() {
    let family_id = FamilyId::new_v4();
    let owner = actor(Role::Owner);
    let kind = system_kind().unwrap();
    let now = base_time();
    let (mut loan, _) =
        Loan::register_at(sample_loan_params(family_id, owner).unwrap(), &kind, now).unwrap();

    assert!(
        loan.update_at(update_status_params(owner, LoanStatus::Paused), &kind, now)
            .unwrap()
            .is_empty()
    );
    assert_eq!(loan.status(), LoanStatus::Paused);
    assert!(
        loan.update_at(update_status_params(owner, LoanStatus::Active), &kind, now)
            .unwrap()
            .is_empty()
    );
    assert_eq!(loan.status(), LoanStatus::Active);

    assert_eq!(
        loan.update_at(update_status_params(owner, LoanStatus::PaidOff), &kind, now),
        Err(DomainError::Debt(DebtError::InvalidStatusTransition {
            from: LoanStatus::Active,
            to: LoanStatus::PaidOff,
        }))
    );
    loan.update_at(update_status_params(owner, LoanStatus::Paused), &kind, now)
        .unwrap();
    assert_eq!(
        loan.update_at(update_status_params(owner, LoanStatus::PaidOff), &kind, now),
        Err(DomainError::Debt(DebtError::InvalidStatusTransition {
            from: LoanStatus::Paused,
            to: LoanStatus::PaidOff,
        }))
    );

    // Pay off legitimately, then verify PaidOff cannot transition via update_at.
    let account = active_eur_account(owner.member_id());
    let eur = CurrencyCode::try_new("EUR").unwrap();
    loan.update_at(update_status_params(owner, LoanStatus::Active), &kind, now)
        .unwrap();
    loan.record_payment_at(
        payment_params(
            owner,
            d(2026, 12, 15),
            dec!(9000.00),
            dec!(9000.00),
            dec!(0.00),
            &eur,
        ),
        &account,
        None,
        now,
    )
    .unwrap();
    assert_eq!(loan.status(), LoanStatus::PaidOff);

    for target in [LoanStatus::Active, LoanStatus::Paused] {
        let before = loan.clone();
        assert_eq!(
            loan.update_at(update_status_params(owner, target), &kind, now),
            Err(DomainError::Debt(DebtError::InvalidStatusTransition {
                from: LoanStatus::PaidOff,
                to: target,
            }))
        );
        assert_eq!(loan, before);
    }

    // PaidOff -> PaidOff: editable fields change, status stays, 0 events (`IMP-6`).
    let (other_kind, _) = LoanKind::create_custom_at(
        family_id,
        owner,
        LoanKindName::try_new("Closed").unwrap(),
        now,
    )
    .unwrap();
    let mut rename = update_status_params(owner, LoanStatus::PaidOff);
    rename.name = LoanName::try_new("Old car loan").unwrap();
    let events = loan.update_at(rename, &other_kind, now).unwrap();
    assert!(events.is_empty());
    assert_eq!(loan.status(), LoanStatus::PaidOff);
    assert_eq!(loan.name().as_str(), "Old car loan");
    assert_eq!(loan.loan_kind_id(), other_kind.id());
    assert_eq!(loan.current_balance().amount(), dec!(0.00));
}

#[test]
fn ln_10_soft_deleted_loan_rejects_subsequent_lifecycle_mutations() {
    let family_id = FamilyId::new_v4();
    let owner = actor(Role::Owner);
    let kind = system_kind().unwrap();
    let now = base_time();
    let (mut loan, _) =
        Loan::register_at(sample_loan_params(family_id, owner).unwrap(), &kind, now).unwrap();

    let events = loan.soft_delete_at(owner, now).unwrap();
    assert!(events.is_empty());
    assert_eq!(loan.deleted_at(), Some(now));

    assert_eq!(
        loan.update_at(update_status_params(owner, LoanStatus::Paused), &kind, now),
        Err(DomainError::Debt(DebtError::LoanDeleted {
            loan_id: loan.id()
        }))
    );
    assert_eq!(
        loan.soft_delete_at(owner, now),
        Err(DomainError::Debt(DebtError::LoanDeleted {
            loan_id: loan.id()
        }))
    );
}

#[test]
fn ln_11_foreign_loan_kind_rejected_on_register_and_update() {
    let f1 = FamilyId::new_v4();
    let f2 = FamilyId::new_v4();
    let owner = actor(Role::Owner);
    let (k2, _) = LoanKind::create_custom_at(
        f2,
        owner,
        LoanKindName::try_new("Foreign").unwrap(),
        base_time(),
    )
    .unwrap();
    let sys = system_kind().unwrap();
    let now = base_time();

    assert_eq!(
        Loan::register_at(sample_loan_params(f1, owner).unwrap(), &k2, now),
        Err(DomainError::Debt(DebtError::LoanKindNotFound {
            loan_kind_id: k2.id(),
        }))
    );

    let (mut loan, _) =
        Loan::register_at(sample_loan_params(f1, owner).unwrap(), &sys, now).unwrap();
    assert_eq!(
        loan.update_at(update_status_params(owner, LoanStatus::Paused), &k2, now),
        Err(DomainError::Debt(DebtError::LoanKindNotFound {
            loan_kind_id: k2.id(),
        }))
    );
}

#[test]
fn ln_49_register_validates_explicit_payment_due_day_against_next_payment_date() {
    let owner = actor(Role::Owner);
    let kind = system_kind().unwrap();
    let register = |due_day: Option<u8>, next: NaiveDate| {
        let mut params = sample_loan_params(FamilyId::new_v4(), owner).unwrap();
        params.payment_due_day = due_day;
        params.next_payment_date = next;
        Loan::register_at(params, &kind, base_time()).map(|(loan, _)| loan.payment_due_day())
    };

    assert_eq!(register(None, d(2026, 12, 15)), Ok(15));
    assert_eq!(register(Some(31), d(2027, 2, 28)), Ok(31));
    assert_eq!(register(Some(31), d(2027, 4, 30)), Ok(31));
    assert_eq!(register(Some(29), d(2027, 2, 28)), Ok(29));
    assert_eq!(
        register(Some(31), d(2026, 12, 15)),
        Err(DomainError::Debt(DebtError::InvalidPaymentDueDay {
            payment_due_day: 31,
            next_payment_date: d(2026, 12, 15),
        }))
    );
    for out_of_range in [0_u8, 32] {
        assert_eq!(
            register(Some(out_of_range), d(2026, 12, 15)),
            Err(DomainError::Debt(DebtError::InvalidPaymentDueDay {
                payment_due_day: out_of_range,
                next_payment_date: d(2026, 12, 15),
            }))
        );
    }
}

#[test]
fn ln_49_update_keeps_derives_or_validates_payment_due_day() {
    let owner = actor(Role::Owner);
    let kind = system_kind().unwrap();
    let now = base_time();
    let mut params = sample_loan_params(FamilyId::new_v4(), owner).unwrap();
    params.next_payment_date = d(2027, 1, 31);
    params.payment_due_day = Some(31);
    let (base_loan, _) = Loan::register_at(params, &kind, now).unwrap();
    let update = |due_day: Option<u8>, next: NaiveDate| {
        let mut loan = base_loan.clone();
        let mut upd = update_status_params(owner, LoanStatus::Active);
        upd.payment_due_day = due_day;
        upd.next_payment_date = next;
        loan.update_at(upd, &kind, now)
            .map(|_| loan.payment_due_day())
    };

    // (g) omitted, date unchanged -> stays 31.
    assert_eq!(update(None, d(2027, 1, 31)), Ok(31));
    // (h) omitted, date changed -> derived 10.
    assert_eq!(update(None, d(2027, 2, 10)), Ok(10));
    // (i) explicit 31 with a February date -> stays 31 (no downgrade to 28).
    assert_eq!(update(Some(31), d(2027, 2, 28)), Ok(31));
    // Explicit day inconsistent with the date -> rejected, loan unchanged.
    let mut loan = base_loan.clone();
    let mut bad = update_status_params(owner, LoanStatus::Active);
    bad.payment_due_day = Some(15);
    bad.next_payment_date = d(2027, 2, 28);
    assert_eq!(
        loan.update_at(bad, &kind, now),
        Err(DomainError::Debt(DebtError::InvalidPaymentDueDay {
            payment_due_day: 15,
            next_payment_date: d(2027, 2, 28),
        }))
    );
    assert_eq!(loan, base_loan);
}

#[test]
fn ln_13_payment_split_invariant_rejects_mismatched_sums_and_accepts_exact() {
    let mut loan = default_b3_loan();
    let m1 = actor(Role::Member);
    let account = active_eur_account(m1.member_id());
    let eur = CurrencyCode::try_new("EUR").unwrap();
    let now = base_time();

    assert_eq!(
        loan.record_payment_at(
            payment_params(
                m1,
                d(2026, 12, 10),
                dec!(500.00),
                dec!(400.00),
                dec!(99.99),
                &eur
            ),
            &account,
            None,
            now
        ),
        Err(DomainError::Debt(DebtError::InvalidPaymentSplit {
            principal: dec!(400.00),
            interest: dec!(99.99),
            total: dec!(500.00),
        }))
    );
    assert_eq!(
        loan.record_payment_at(
            payment_params(
                m1,
                d(2026, 12, 10),
                dec!(500.00),
                dec!(400.00),
                dec!(100.01),
                &eur
            ),
            &account,
            None,
            now
        ),
        Err(DomainError::Debt(DebtError::InvalidPaymentSplit {
            principal: dec!(400.00),
            interest: dec!(100.01),
            total: dec!(500.00),
        }))
    );
    assert_eq!(loan.current_balance().amount(), dec!(1000.00));

    let (payment, _) = loan
        .record_payment_at(
            payment_params(
                m1,
                d(2026, 12, 10),
                dec!(500.00),
                dec!(400.00),
                dec!(100.00),
                &eur,
            ),
            &account,
            None,
            now,
        )
        .unwrap();
    assert_eq!(payment.remaining_balance().amount(), dec!(600.00));
}

#[test]
fn ln_14_payment_rejects_principal_overpayment_and_accepts_exact_balance() {
    let mut loan = default_b3_loan();
    let m1 = actor(Role::Member);
    let account = active_eur_account(m1.member_id());
    let eur = CurrencyCode::try_new("EUR").unwrap();
    let now = base_time();

    assert_eq!(
        loan.record_payment_at(
            payment_params(
                m1,
                d(2026, 12, 10),
                dec!(1010.01),
                dec!(1000.01),
                dec!(10.00),
                &eur
            ),
            &account,
            None,
            now,
        ),
        Err(DomainError::Debt(DebtError::LoanOverpayment {
            principal: dec!(1000.01),
            balance: dec!(1000.00),
        }))
    );
    let (_, events) = loan
        .record_payment_at(
            payment_params(
                m1,
                d(2026, 12, 10),
                dec!(1010.00),
                dec!(1000.00),
                dec!(10.00),
                &eur,
            ),
            &account,
            None,
            now,
        )
        .unwrap();
    assert_eq!(events.len(), 2);
}

#[test]
fn ln_15_payment_rejects_currency_mismatch_in_amount_and_portions() {
    let mut loan = default_b3_loan();
    let m1 = actor(Role::Member);
    let eur = CurrencyCode::try_new("EUR").unwrap();
    let usd = CurrencyCode::try_new("USD").unwrap();
    let eur_acct = active_eur_account(m1.member_id());
    let now = base_time();

    let bad_amount = RecordLoanPaymentParams {
        actor: m1,
        paid_date: d(2026, 12, 10),
        amount: PositiveMoney::new(dec!(250.00), usd.clone()).unwrap(),
        principal_portion: NonNegativeMoney::new(dec!(240.00), eur.clone()).unwrap(),
        interest_portion: NonNegativeMoney::new(dec!(10.00), eur.clone()).unwrap(),
        purpose: PaymentPurpose::Installment,
        idempotency_key: Uuid::new_v4(),
        source_amount: None,
    };
    assert_eq!(
        loan.record_payment_at(bad_amount, &eur_acct, None, now),
        Err(DomainError::CurrencyMismatch {
            expected: eur.clone(),
            actual: usd.clone(),
        })
    );

    let bad_principal = RecordLoanPaymentParams {
        actor: m1,
        paid_date: d(2026, 12, 10),
        amount: PositiveMoney::new(dec!(250.00), eur.clone()).unwrap(),
        principal_portion: NonNegativeMoney::new(dec!(240.00), usd.clone()).unwrap(),
        interest_portion: NonNegativeMoney::new(dec!(10.00), eur.clone()).unwrap(),
        purpose: PaymentPurpose::Installment,
        idempotency_key: Uuid::new_v4(),
        source_amount: None,
    };
    assert_eq!(
        loan.record_payment_at(bad_principal, &eur_acct, None, now),
        Err(DomainError::CurrencyMismatch {
            expected: eur.clone(),
            actual: usd.clone(),
        })
    );

    let bad_interest = RecordLoanPaymentParams {
        actor: m1,
        paid_date: d(2026, 12, 10),
        amount: PositiveMoney::new(dec!(250.00), eur.clone()).unwrap(),
        principal_portion: NonNegativeMoney::new(dec!(240.00), eur.clone()).unwrap(),
        interest_portion: NonNegativeMoney::new(dec!(10.00), usd.clone()).unwrap(),
        purpose: PaymentPurpose::Installment,
        idempotency_key: Uuid::new_v4(),
        source_amount: None,
    };
    assert_eq!(
        loan.record_payment_at(bad_interest, &eur_acct, None, now),
        Err(DomainError::CurrencyMismatch {
            expected: eur,
            actual: usd,
        })
    );
}

#[test]
fn ln_55_cross_currency_payment_requires_source_amount_in_payer_currency() {
    let m1 = actor(Role::Member);
    let eur = CurrencyCode::try_new("EUR").unwrap();
    let usd = CurrencyCode::try_new("USD").unwrap();
    let mdl = CurrencyCode::try_new("MDL").unwrap();
    let eur_acct = active_eur_account(m1.member_id());
    let mdl_acct = AccountAccess {
        currency: mdl.clone(),
        ..active_eur_account(m1.member_id())
    };
    let now = base_time();
    let with_source = |source: Option<PositiveMoney>| RecordLoanPaymentParams {
        source_amount: source,
        ..payment_params(
            m1,
            d(2026, 12, 10),
            dec!(250.00),
            dec!(240.00),
            dec!(10.00),
            &eur,
        )
    };
    let money = |amount, currency: &CurrencyCode| {
        PositiveMoney::new(amount, currency.clone()).unwrap_or_else(|_| unreachable!())
    };

    // (a) MDL payer with source_amount in MDL: the loan moves in EUR only.
    let mut loan = default_b3_loan();
    let (payment, events) = loan
        .record_payment_at(
            with_source(Some(money(dec!(4875.00), &mdl))),
            &mdl_acct,
            None,
            now,
        )
        .unwrap();
    assert_eq!(loan.current_balance().amount(), dec!(760.00));
    assert_eq!(loan.current_balance().currency(), &eur);
    assert_eq!(payment.amount(), &money(dec!(250.00), &eur));
    assert_eq!(payment.source_amount(), Some(&money(dec!(4875.00), &mdl)));
    assert!(matches!(
        events.first(),
        Some(DomainEvent::Debt(DebtEvent::LoanPaymentRecorded { source_amount: Some(source), .. }))
            if source == &money(dec!(4875.00), &mdl)
    ));

    // (b) MDL payer without source_amount.
    let mut loan = default_b3_loan();
    assert_eq!(
        loan.record_payment_at(with_source(None), &mdl_acct, None, now),
        Err(DomainError::Debt(
            DebtError::CrossCurrencySourceAmountRequired
        ))
    );

    // (c) source_amount not in the payer's currency.
    assert_eq!(
        loan.record_payment_at(
            with_source(Some(money(dec!(4875.00), &usd))),
            &mdl_acct,
            None,
            now
        ),
        Err(DomainError::CurrencyMismatch {
            expected: mdl,
            actual: usd,
        })
    );

    // (d) EUR payer with a source_amount.
    assert_eq!(
        loan.record_payment_at(
            with_source(Some(money(dec!(250.00), &eur))),
            &eur_acct,
            None,
            now
        ),
        Err(DomainError::SameCurrencySourceAmountForbidden)
    );
    assert_eq!(loan.current_balance().amount(), dec!(1000.00));

    // A same-currency payment without source_amount is unchanged (`LN-16`).
    let (payment, events) = loan
        .record_payment_at(with_source(None), &eur_acct, None, now)
        .unwrap();
    assert_eq!(payment.source_amount(), None);
    assert!(matches!(
        events.first(),
        Some(DomainEvent::Debt(DebtEvent::LoanPaymentRecorded {
            source_amount: None,
            ..
        }))
    ));
}

#[test]
fn ln_16_record_payment_reduces_balance_builds_v7_child_and_emits_event() {
    let mut loan = default_b3_loan();
    let m1 = actor(Role::Member);
    let account = active_eur_account(m1.member_id());
    let eur = CurrencyCode::try_new("EUR").unwrap();
    let now = base_time();
    let key = Uuid::new_v4();

    let params = RecordLoanPaymentParams {
        actor: m1,
        paid_date: d(2026, 12, 10),
        amount: PositiveMoney::new(dec!(250.00), eur.clone()).unwrap(),
        principal_portion: NonNegativeMoney::new(dec!(240.00), eur.clone()).unwrap(),
        interest_portion: NonNegativeMoney::new(dec!(10.00), eur).unwrap(),
        purpose: PaymentPurpose::Installment,
        idempotency_key: key,
        source_amount: None,
    };
    let (payment, events) = loan.record_payment_at(params, &account, None, now).unwrap();

    assert_eq!(loan.current_balance().amount(), dec!(760.00));
    assert_eq!(payment.id().into_inner().get_version_num(), 7);
    assert_eq!(payment.remaining_balance().amount(), dec!(760.00));
    assert_eq!(payment.source_account_id(), account.account_id);
    assert_eq!(payment.recorded_by(), m1.member_id());
    assert_eq!(payment.purpose(), PaymentPurpose::Installment);
    assert_eq!(payment.prev_next_payment_date(), d(2026, 12, 15));
    assert_eq!(payment.prev_payment_due_day(), 15);
    assert_eq!(payment.ledger_attempts(), 0);
    assert_eq!(payment.ledger_failed_at(), None);
    assert_eq!(payment.linked_transaction_id(), None);
    assert_eq!(payment.ledger_status(), "pending");
    assert_eq!(payment.created_at(), now);
    assert_eq!(payment.idempotency_key(), key);
    assert!(matches!(
        events.as_slice(),
        [DomainEvent::Debt(DebtEvent::LoanPaymentRecorded {
            family_id,
            loan_id,
            loan_name,
            payment_id,
            recorded_by,
            source_account_id,
            destination_account_id: None,
            paid_date,
            amount,
            source_amount: None,
            principal_portion,
            interest_portion,
            remaining_balance,
            occurred_at,
        })] if *family_id == loan.family_id()
            && *loan_id == loan.id()
            && loan_name == loan.name()
            && *payment_id == payment.id()
            && *recorded_by == m1.member_id()
            && *source_account_id == account.account_id
            && *paid_date == d(2026, 12, 10)
            && amount.amount() == dec!(250.00)
            && principal_portion.amount() == dec!(240.00)
            && interest_portion.amount() == dec!(10.00)
            && remaining_balance.amount() == dec!(760.00)
            && *occurred_at == now
    ));
}

#[test]
fn ln_17_final_payment_transitions_to_paidoff_and_emits_events_in_order() {
    let mut loan = default_b3_loan();
    let m1 = actor(Role::Member);
    let account = active_eur_account(m1.member_id());
    let eur = CurrencyCode::try_new("EUR").unwrap();
    let now = base_time();

    let (payment, events) = loan
        .record_payment_at(
            payment_params(
                m1,
                d(2026, 12, 15),
                dec!(1010.00),
                dec!(1000.00),
                dec!(10.00),
                &eur,
            ),
            &account,
            None,
            now,
        )
        .unwrap();

    assert_eq!(loan.current_balance().amount(), dec!(0.00));
    assert_eq!(loan.status(), LoanStatus::PaidOff);
    assert_eq!(payment.remaining_balance().amount(), dec!(0.00));
    assert!(matches!(
        events.as_slice(),
        [
            DomainEvent::Debt(DebtEvent::LoanPaymentRecorded { payment_id, .. }),
            DomainEvent::Debt(DebtEvent::LoanPaidOff { family_id, loan_id, occurred_at }),
        ] if *payment_id == payment.id()
            && *family_id == loan.family_id()
            && *loan_id == loan.id()
            && *occurred_at == now
    ));
}

#[test]
fn ln_18_installment_covers_one_due_date_extra_never_moves_schedule_paid_date_ignored() {
    use PaymentPurpose::{Extra, Installment};
    let m1 = actor(Role::Member);
    let account = active_eur_account(m1.member_id());
    let now = base_time();

    // (a) early, (b) on time, (c) late with a missed instalment, (d) extra on any date.
    for (purpose, paid_date, expected_next) in [
        (Installment, d(2026, 12, 10), d(2027, 1, 15)),
        (Installment, d(2026, 12, 15), d(2027, 1, 15)),
        (Installment, d(2027, 1, 20), d(2027, 1, 15)),
        (Extra, d(2026, 12, 3), d(2026, 12, 15)),
        (Extra, d(2027, 3, 1), d(2026, 12, 15)),
    ] {
        let mut loan = default_b3_loan();
        let (p, _) = loan
            .record_payment_at(purpose_params(m1, paid_date, purpose), &account, None, now)
            .unwrap();
        assert_eq!(p.purpose(), purpose);
        assert_eq!(p.prev_next_payment_date(), d(2026, 12, 15));
        assert_eq!(p.prev_payment_due_day(), 15);
        assert_eq!(loan.next_payment_date(), expected_next);
        assert_eq!(loan.payment_due_day(), 15);
    }

    // (e) two instalments on the same day cover two due dates.
    let mut twice = default_b3_loan();
    for _ in 0..2 {
        twice
            .record_payment_at(
                purpose_params(m1, d(2026, 12, 10), Installment),
                &account,
                Some(d(2026, 12, 10)),
                now,
            )
            .unwrap();
    }
    assert_eq!(twice.next_payment_date(), d(2027, 2, 15));

    // Anchor day 31 across short and leap months; anchor day 28 stays on the 28th.
    assert_installment_sequence(
        (d(2027, 1, 31), 31),
        &[
            d(2027, 2, 28),
            d(2027, 3, 31),
            d(2027, 4, 30),
            d(2027, 5, 31),
        ],
    );
    assert_installment_sequence((d(2028, 2, 29), 31), &[d(2028, 3, 31)]);
    assert_installment_sequence((d(2027, 1, 28), 28), &[d(2027, 2, 28), d(2027, 3, 28)]);
}

fn assert_installment_sequence(start: (NaiveDate, u8), expected: &[NaiveDate]) {
    let m1 = actor(Role::Member);
    let account = active_eur_account(m1.member_id());
    let mut loan = loan_with_schedule(start.0, start.1);
    for expected_next in expected {
        let result = loan.record_payment_at(
            purpose_params(m1, d(2026, 12, 10), PaymentPurpose::Installment),
            &account,
            Some(d(2026, 12, 10)),
            base_time(),
        );
        assert!(result.is_ok(), "instalment rejected: {result:?}");
        assert_eq!(loan.next_payment_date(), *expected_next);
        assert_eq!(loan.payment_due_day(), start.1);
    }
}

#[test]
fn ln_19_payment_rejects_paused_paidoff_and_soft_deleted_loans() {
    let m1 = actor(Role::Member);
    let owner = actor(Role::Owner);
    let kind = system_kind().unwrap();
    let account = active_eur_account(m1.member_id());
    let eur = CurrencyCode::try_new("EUR").unwrap();
    let now = base_time();

    let mut paused = default_b3_loan();
    paused
        .update_at(update_status_params(owner, LoanStatus::Paused), &kind, now)
        .unwrap();
    assert_eq!(
        paused.record_payment_at(
            payment_params(
                m1,
                d(2026, 12, 10),
                dec!(100.00),
                dec!(90.00),
                dec!(10.00),
                &eur
            ),
            &account,
            None,
            now,
        ),
        Err(DomainError::Debt(DebtError::LoanNotActive {
            loan_id: paused.id(),
            status: LoanStatus::Paused,
        }))
    );

    let mut paid_off = default_b3_loan();
    paid_off
        .record_payment_at(
            payment_params(
                m1,
                d(2026, 12, 10),
                dec!(1010.00),
                dec!(1000.00),
                dec!(10.00),
                &eur,
            ),
            &account,
            None,
            now,
        )
        .unwrap();
    assert_eq!(
        paid_off.record_payment_at(
            payment_params(
                m1,
                d(2026, 12, 11),
                dec!(10.00),
                dec!(10.00),
                dec!(0.00),
                &eur
            ),
            &account,
            None,
            now,
        ),
        Err(DomainError::Debt(DebtError::LoanNotActive {
            loan_id: paid_off.id(),
            status: LoanStatus::PaidOff,
        }))
    );

    let mut deleted = default_b3_loan();
    deleted.soft_delete_at(owner, now).unwrap();
    assert_eq!(
        deleted.record_payment_at(
            payment_params(
                m1,
                d(2026, 12, 10),
                dec!(100.00),
                dec!(90.00),
                dec!(10.00),
                &eur
            ),
            &account,
            None,
            now,
        ),
        Err(DomainError::Debt(DebtError::LoanDeleted {
            loan_id: deleted.id(),
        }))
    );
}

#[test]
fn ln_20_payment_authorization_runs_before_state_and_supports_guest_helpers() {
    let eur = CurrencyCode::try_new("EUR").unwrap();
    let now = base_time();
    let m2_id = MemberId::new_v4();
    let m2_active = active_eur_account(m2_id);
    let m2_deleted = AccountAccess {
        is_deleted: true,
        ..active_eur_account(m2_id)
    };

    // (a) Active member with soft-deleted payer account.
    let m1 = actor(Role::Member);
    let mut loan_a = default_b3_loan();
    assert_eq!(
        loan_a.record_payment_at(
            payment_params(
                m1,
                d(2026, 12, 10),
                dec!(100.00),
                dec!(90.00),
                dec!(10.00),
                &eur
            ),
            &m2_deleted,
            None,
            now,
        ),
        Err(DomainError::AccountDeleted {
            account_id: m2_deleted.account_id,
        })
    );

    // (b) Guest([ViewLoans, RecordAnyTransaction]) paying from M2's active account.
    let guest_helper = FamilyActor::new(
        MemberId::new_v4(),
        Role::Guest,
        &[
            GuestPermission::ViewLoans,
            GuestPermission::RecordAnyTransaction,
        ],
    );
    let mut loan_b = default_b3_loan();
    assert!(
        loan_b
            .record_payment_at(
                payment_params(
                    guest_helper,
                    d(2026, 12, 10),
                    dec!(100.00),
                    dec!(90.00),
                    dec!(10.00),
                    &eur
                ),
                &m2_active,
                None,
                now,
            )
            .is_ok()
    );

    // (c) Guest([ViewLoans, RecordOwnTransactions]) own vs M2's account.
    let guest_own_id = MemberId::new_v4();
    let guest_own = FamilyActor::new(
        guest_own_id,
        Role::Guest,
        &[
            GuestPermission::ViewLoans,
            GuestPermission::RecordOwnTransactions,
        ],
    );
    let guest_own_acct = active_eur_account(guest_own_id);
    let mut loan_c = default_b3_loan();
    assert!(
        loan_c
            .record_payment_at(
                payment_params(
                    guest_own,
                    d(2026, 12, 10),
                    dec!(100.00),
                    dec!(90.00),
                    dec!(10.00),
                    &eur
                ),
                &guest_own_acct,
                None,
                now,
            )
            .is_ok()
    );
    assert_eq!(
        loan_c.record_payment_at(
            payment_params(
                guest_own,
                d(2026, 12, 10),
                dec!(100.00),
                dec!(90.00),
                dec!(10.00),
                &eur
            ),
            &m2_active,
            None,
            now,
        ),
        Err(DomainError::InsufficientRole { role: Role::Guest })
    );

    // (d) Denied roles even on deleted loan (auth runs before loan state).
    let mut deleted_loan = default_b3_loan();
    deleted_loan
        .soft_delete_at(actor(Role::Owner), now)
        .unwrap();
    let child_id = MemberId::new_v4();
    let child_acct = active_eur_account(child_id);
    let denied_cases = [
        (
            FamilyActor::new(
                MemberId::new_v4(),
                Role::Guest,
                &[GuestPermission::ViewLoans],
            ),
            &m2_active,
            Role::Guest,
        ),
        (
            FamilyActor::new(
                MemberId::new_v4(),
                Role::Guest,
                &[GuestPermission::RecordAnyTransaction],
            ),
            &m2_active,
            Role::Guest,
        ),
        (
            FamilyActor::new(child_id, Role::Child, &GuestPermission::all()),
            &child_acct,
            Role::Child,
        ),
    ];
    for (denied_actor, acct, expected_role) in denied_cases {
        assert_eq!(
            deleted_loan.record_payment_at(
                payment_params(
                    denied_actor,
                    d(2026, 12, 10),
                    dec!(100.00),
                    dec!(90.00),
                    dec!(10.00),
                    &eur
                ),
                acct,
                None,
                now,
            ),
            Err(DomainError::InsufficientRole {
                role: expected_role,
            })
        );
    }

    // (e) Member paying from M2's active account.
    let mut loan_e = default_b3_loan();
    assert!(
        loan_e
            .record_payment_at(
                payment_params(
                    m1,
                    d(2026, 12, 10),
                    dec!(100.00),
                    dec!(90.00),
                    dec!(10.00),
                    &eur
                ),
                &m2_active,
                None,
                now,
            )
            .is_ok()
    );
}

#[test]
fn ln_50_paid_date_must_lie_between_opened_or_latest_non_reversed_payment_and_tomorrow() {
    let owner = actor(Role::Owner);
    let kind = system_kind().unwrap();
    let account = active_eur_account(owner.member_id());
    let now = d(2026, 12, 10).and_hms_opt(10, 0, 0).unwrap().and_utc();
    let mut params = sample_loan_params(FamilyId::new_v4(), owner).unwrap();
    params.opened_date = d(2025, 3, 1);
    let (base_loan, _) = Loan::register_at(params, &kind, now).unwrap();
    // Latest non-reversed payment 2026-11-15; the later reversed one (2026-12-01) is ignored,
    // so the repository passes `Some(2026-11-15)`.
    let latest_non_reversed = Some(d(2026, 11, 15));
    let pay = |paid_date: NaiveDate, latest: Option<NaiveDate>| {
        let mut loan = base_loan.clone();
        let params = purpose_params(owner, paid_date, PaymentPurpose::Installment);
        let result = loan.record_payment_at(params, &account, latest, now);
        (result.map(|(payment, _)| payment.paid_date()), loan)
    };

    for ok_date in [d(2026, 11, 15), d(2026, 12, 11)] {
        assert_eq!(pay(ok_date, latest_non_reversed).0, Ok(ok_date));
    }
    // (f) first payment of a loan with no payments, on `opened_date`.
    assert_eq!(pay(d(2025, 3, 1), None).0, Ok(d(2025, 3, 1)));

    for bad_date in [d(2026, 12, 12), d(2025, 2, 28), d(2026, 11, 14)] {
        let (result, loan_after) = pay(bad_date, latest_non_reversed);
        assert_eq!(
            result,
            Err(DomainError::Debt(DebtError::InvalidPaymentDate {
                paid_date: bad_date,
                earliest: d(2026, 11, 15),
                latest: d(2026, 12, 11),
            }))
        );
        assert_eq!(loan_after, base_loan);
    }

    // Order: after loan-state checks, before currency checks.
    let mut paused = base_loan.clone();
    paused
        .update_at(update_status_params(owner, LoanStatus::Paused), &kind, now)
        .unwrap();
    assert!(matches!(
        paused.record_payment_at(
            purpose_params(owner, d(2030, 1, 1), PaymentPurpose::Extra),
            &account,
            None,
            now
        ),
        Err(DomainError::Debt(DebtError::LoanNotActive { .. }))
    ));
    let usd = CurrencyCode::try_new("USD").unwrap();
    let mut loan = base_loan.clone();
    assert!(matches!(
        loan.record_payment_at(
            payment_params(
                owner,
                d(2030, 1, 1),
                dec!(10.00),
                dec!(10.00),
                dec!(0.00),
                &usd
            ),
            &account,
            None,
            now
        ),
        Err(DomainError::Debt(DebtError::InvalidPaymentDate { .. }))
    ));
}

#[test]
fn ln_46_suggested_split_computes_half_even_interest_excess_and_currency_check() {
    let loan = default_b3_loan();
    let eur = CurrencyCode::try_new("EUR").unwrap();
    let usd = CurrencyCode::try_new("USD").unwrap();

    for (amt, exp_prin, exp_int, exp_excess) in [
        (dec!(250.00), dec!(240.00), dec!(10.00), dec!(0.00)),
        (dec!(10.00), dec!(0.00), dec!(10.00), dec!(0.00)),
        (dec!(5.00), dec!(0.00), dec!(5.00), dec!(0.00)),
        (dec!(1100.00), dec!(1000.00), dec!(10.00), dec!(90.00)),
    ] {
        let split = loan
            .suggested_split(&PositiveMoney::new(amt, eur.clone()).unwrap())
            .unwrap();
        assert_eq!(split.principal_portion.amount(), exp_prin);
        assert_eq!(split.interest_portion.amount(), exp_int);
        assert_eq!(split.excess.amount(), exp_excess);
    }

    assert_eq!(
        loan.suggested_split(&PositiveMoney::new(dec!(100.00), usd.clone()).unwrap()),
        Err(DomainError::CurrencyMismatch {
            expected: eur.clone(),
            actual: usd,
        })
    );

    // Half-even check: 333.33 @ 10% -> 333.33 * 0.10 / 12 = 2.77775 -> 2.78.
    let kind = system_kind().unwrap();
    let owner = actor(Role::Owner);
    let mut odd_params = sample_loan_params(FamilyId::new_v4(), owner).unwrap();
    odd_params.current_balance = Some(PositiveMoney::new(dec!(333.33), eur.clone()).unwrap());
    odd_params.annual_interest_rate = AnnualInterestRate::from_percent_str("10").unwrap();
    let (odd_loan, _) = Loan::register_at(odd_params, &kind, base_time()).unwrap();
    let odd_split = odd_loan
        .suggested_split(&PositiveMoney::new(dec!(50.00), eur.clone()).unwrap())
        .unwrap();
    assert_eq!(odd_split.interest_portion.amount(), dec!(2.78));
    assert_eq!(odd_split.principal_portion.amount(), dec!(47.22));

    // True half-even ties at 6 %: 1.00 -> 0.005 -> 0.00; 3.00 -> 0.015 -> 0.02.
    for (balance, exp_int, exp_prin, exp_excess) in [
        (dec!(1.00), dec!(0.00), dec!(1.00), dec!(9.00)),
        (dec!(3.00), dec!(0.02), dec!(3.00), dec!(6.98)),
    ] {
        let mut tie_params = sample_loan_params(FamilyId::new_v4(), owner).unwrap();
        tie_params.current_balance = Some(PositiveMoney::new(balance, eur.clone()).unwrap());
        tie_params.annual_interest_rate = AnnualInterestRate::from_percent_str("6").unwrap();
        let (tie_loan, _) = Loan::register_at(tie_params, &kind, base_time()).unwrap();
        let split = tie_loan
            .suggested_split(&PositiveMoney::new(dec!(10.00), eur.clone()).unwrap())
            .unwrap();
        assert_eq!(split.interest_portion.amount(), exp_int);
        assert_eq!(split.principal_portion.amount(), exp_prin);
        assert_eq!(split.excess.amount(), exp_excess);
    }
}

#[test]
fn ln_28_reverse_latest_payment_restores_balance_schedule_and_requires_payment_source_account() {
    let eur = CurrencyCode::try_new("EUR").unwrap();
    let kind = system_kind().unwrap();
    let owner = actor(Role::Owner);
    let m1 = FamilyActor::new(
        MemberId::new_v4(),
        Role::Guest,
        &[
            GuestPermission::ViewLoans,
            GuestPermission::RecordOwnTransactions,
        ],
    );
    let m1_acct = active_eur_account(m1.member_id());
    let deleted_m1_acct = AccountAccess {
        is_deleted: true,
        ..m1_acct.clone()
    };
    let other_acct_b = active_eur_account(m1.member_id());
    let t1 = base_time();
    let t2 = t1 + Duration::minutes(5);
    let t_rev = t2 + Duration::minutes(10);

    let mut params = sample_loan_params(FamilyId::new_v4(), owner).unwrap();
    params.current_balance = Some(PositiveMoney::new(dec!(1240.00), eur.clone()).unwrap());
    params.next_payment_date = d(2026, 11, 15);
    params.opened_date = d(2025, 3, 1);
    let (mut loan, _) = Loan::register_at(params, &kind, t1).unwrap();

    let (p1, _) = loan
        .record_payment_at(
            payment_params(
                owner,
                d(2026, 11, 15),
                dec!(250.00),
                dec!(240.00),
                dec!(10.00),
                &eur,
            ),
            &m1_acct,
            None,
            t1,
        )
        .unwrap();
    assert_eq!(loan.current_balance().amount(), dec!(1000.00));
    assert_eq!(loan.next_payment_date(), d(2026, 12, 15));

    let (mut p2, _) = loan
        .record_payment_at(
            payment_params(
                owner,
                d(2026, 12, 10),
                dec!(250.00),
                dec!(240.00),
                dec!(10.00),
                &eur,
            ),
            &m1_acct,
            Some(d(2026, 11, 15)),
            t2,
        )
        .unwrap();
    assert_eq!(loan.current_balance().amount(), dec!(760.00));
    assert_eq!(loan.next_payment_date(), d(2027, 1, 15));
    assert_eq!(p2.prev_payment_due_day(), 15);

    // A PUT after P2 moves the schedule to the 31st; the reversal restores date and anchor.
    let mut moved = update_status_params(owner, LoanStatus::Active);
    moved.next_payment_date = d(2027, 1, 31);
    moved.payment_due_day = Some(31);
    loan.update_at(moved, &kind, t2).unwrap();
    assert_eq!(loan.payment_due_day(), 31);

    // Payer account B is not P2's source account: invariant violation, state unchanged.
    let p2_id = p2.id();
    let before = (loan.clone(), p2.clone());
    assert!(matches!(
        loan.reverse_latest_payment_at(m1, &mut p2, Some(p2_id), &other_acct_b, t_rev),
        Err(DomainError::InvariantViolation { .. })
    ));
    assert_eq!((loan.clone(), p2.clone()), before);

    // Reversing P2 even after its payer account was soft-deleted succeeds for authorized M1.
    let events = loan
        .reverse_latest_payment_at(m1, &mut p2, Some(p2_id), &deleted_m1_acct, t_rev)
        .unwrap();
    assert_eq!(loan.current_balance().amount(), dec!(1000.00));
    assert_eq!(loan.next_payment_date(), d(2026, 12, 15));
    assert_eq!(loan.payment_due_day(), p2.prev_payment_due_day());
    assert_eq!(loan.payment_due_day(), 15);
    assert_eq!(p2.reversed_at(), Some(t_rev));
    assert_eq!(p2.reversed_by(), Some(m1.member_id()));
    assert_eq!(
        events,
        vec![DomainEvent::Debt(DebtEvent::LoanPaymentReversed {
            family_id: loan.family_id(),
            loan_id: loan.id(),
            payment_id: p2.id(),
            source_account_id: p2.source_account_id(),
            amount: p2.amount().clone(),
            principal_portion: p2.principal_portion().clone(),
            reversed_by: m1.member_id(),
            occurred_at: t_rev,
        })]
    );

    // P1 is now the latest non-reversed payment and can be reversed next.
    let mut p1_mut = p1;
    let p1_id = p1_mut.id();
    loan.reverse_latest_payment_at(owner, &mut p1_mut, Some(p1_id), &m1_acct, t_rev)
        .unwrap();
    assert_eq!(loan.current_balance().amount(), dec!(1240.00));
    assert_eq!(loan.next_payment_date(), d(2026, 11, 15));
}

#[test]
fn ln_29_reverse_rejects_non_latest_and_already_reversed_payments() {
    let eur = CurrencyCode::try_new("EUR").unwrap();
    let owner = actor(Role::Owner);
    let acct = active_eur_account(owner.member_id());
    let mut loan = default_b3_loan();
    let t1 = base_time();
    let t2 = t1 + Duration::minutes(5);
    let t_rev = t2 + Duration::minutes(10);

    let (mut p1, _) = loan
        .record_payment_at(
            payment_params(
                owner,
                d(2026, 12, 15),
                dec!(250.00),
                dec!(240.00),
                dec!(10.00),
                &eur,
            ),
            &acct,
            None,
            t1,
        )
        .unwrap();
    let (mut p2, _) = loan
        .record_payment_at(
            payment_params(
                owner,
                d(2027, 1, 15),
                dec!(250.00),
                dec!(240.00),
                dec!(10.00),
                &eur,
            ),
            &acct,
            Some(d(2026, 12, 15)),
            t2,
        )
        .unwrap();
    let bal_before = loan.current_balance().clone();
    let date_before = loan.next_payment_date();

    assert_eq!(
        loan.reverse_latest_payment_at(owner, &mut p1, Some(p2.id()), &acct, t_rev),
        Err(DomainError::Debt(DebtError::PaymentNotLatest {
            payment_id: p1.id()
        }))
    );
    assert_eq!(loan.current_balance(), &bal_before);
    assert_eq!(loan.next_payment_date(), date_before);
    assert!(p1.reversed_at().is_none());

    let p2_id = p2.id();
    loan.reverse_latest_payment_at(owner, &mut p2, Some(p2_id), &acct, t_rev)
        .unwrap();
    let bal_after_p2 = loan.current_balance().clone();
    assert_eq!(
        loan.reverse_latest_payment_at(owner, &mut p2, Some(p1.id()), &acct, t_rev),
        Err(DomainError::Debt(DebtError::PaymentAlreadyReversed {
            payment_id: p2.id()
        }))
    );
    assert_eq!(loan.current_balance(), &bal_after_p2);
}

#[test]
fn ln_30_reverse_handles_paid_off_reopen_paused_preserved_and_deleted_rejected() {
    let eur = CurrencyCode::try_new("EUR").unwrap();
    let kind = system_kind().unwrap();
    let owner = actor(Role::Owner);
    let acct = active_eur_account(owner.member_id());
    let now = base_time();

    // PaidOff -> Active, emitting [LoanPaymentReversed] only.
    let mut paid_off_loan = default_b3_loan();
    let (mut payoff, _) = paid_off_loan
        .record_payment_at(
            payment_params(
                owner,
                d(2026, 12, 15),
                dec!(1010.00),
                dec!(1000.00),
                dec!(10.00),
                &eur,
            ),
            &acct,
            None,
            now,
        )
        .unwrap();
    assert_eq!(paid_off_loan.status(), LoanStatus::PaidOff);
    let payoff_id = payoff.id();
    let rev_events = paid_off_loan
        .reverse_latest_payment_at(owner, &mut payoff, Some(payoff_id), &acct, now)
        .unwrap();
    assert_eq!(paid_off_loan.status(), LoanStatus::Active);
    assert_eq!(paid_off_loan.current_balance().amount(), dec!(1000.00));
    assert_eq!(rev_events.len(), 1);
    assert!(matches!(
        rev_events[0],
        DomainEvent::Debt(DebtEvent::LoanPaymentReversed { .. })
    ));

    // Paused loan -> reversal succeeds and status stays Paused.
    let mut paused_loan = default_b3_loan();
    let (mut p_paused, _) = paused_loan
        .record_payment_at(
            payment_params(
                owner,
                d(2026, 12, 15),
                dec!(250.00),
                dec!(240.00),
                dec!(10.00),
                &eur,
            ),
            &acct,
            None,
            now,
        )
        .unwrap();
    paused_loan
        .update_at(update_status_params(owner, LoanStatus::Paused), &kind, now)
        .unwrap();
    let p_paused_id = p_paused.id();
    paused_loan
        .reverse_latest_payment_at(owner, &mut p_paused, Some(p_paused_id), &acct, now)
        .unwrap();
    assert_eq!(paused_loan.status(), LoanStatus::Paused);
    assert_eq!(paused_loan.current_balance().amount(), dec!(1000.00));

    // Soft-deleted loan -> LoanDeleted.
    let mut deleted_loan = default_b3_loan();
    let (mut p_del, _) = deleted_loan
        .record_payment_at(
            payment_params(
                owner,
                d(2026, 12, 15),
                dec!(250.00),
                dec!(240.00),
                dec!(10.00),
                &eur,
            ),
            &acct,
            None,
            now,
        )
        .unwrap();
    deleted_loan.soft_delete_at(owner, now).unwrap();
    let p_del_id = p_del.id();
    assert_eq!(
        deleted_loan.reverse_latest_payment_at(owner, &mut p_del, Some(p_del_id), &acct, now),
        Err(DomainError::Debt(DebtError::LoanDeleted {
            loan_id: deleted_loan.id(),
        }))
    );
}

fn actor(role: Role) -> FamilyActor {
    let perms = if role == Role::Guest {
        &[GuestPermission::ViewLoans][..]
    } else {
        &[]
    };
    FamilyActor::new(MemberId::new_v4(), role, perms)
}

/// `2027-06-01T09:00:00Z` — after every `paid_date` used below, so `LN-50`'s upper bound
/// (`today + 1`) never interferes with rules that are not about payment dates.
fn base_time() -> DateTime<Utc> {
    d(2027, 6, 1)
        .and_hms_opt(9, 0, 0)
        .unwrap_or_else(|| unreachable!())
        .and_utc()
}

fn system_kind() -> Result<LoanKind, DomainError> {
    Ok(LoanKind::reconstitute(LoanKindParams {
        id: LoanKindId::new_v4(),
        family_id: None,
        code: "mortgage".to_owned(),
        name: LoanKindName::try_new("Mortgage")?,
        is_system: true,
        sort_order: 1,
        deleted_at: None,
    }))
}

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap_or(NaiveDate::MIN)
}

fn update_status_params(actor: FamilyActor, status: LoanStatus) -> UpdateLoanParams {
    let eur = CurrencyCode::try_new("EUR").unwrap_or_else(|_| unreachable!());
    UpdateLoanParams {
        actor,
        name: LoanName::try_new("Apartment").unwrap_or_else(|_| unreachable!()),
        lender: None,
        annual_interest_rate: AnnualInterestRate::from_percent_str("7.99")
            .unwrap_or_else(|_| unreachable!()),
        monthly_payment: PositiveMoney::new(dec!(300.00), eur).unwrap_or_else(|_| unreachable!()),
        next_payment_date: d(2026, 12, 15),
        payment_due_day: None,
        expected_payoff_date: None,
        status,
        current_balance: None,
    }
}

fn default_b3_loan() -> Loan {
    loan_with_schedule(d(2026, 12, 15), 15)
}

fn loan_with_schedule(next_payment_date: NaiveDate, payment_due_day: u8) -> Loan {
    let eur = CurrencyCode::try_new("EUR").unwrap_or_else(|_| unreachable!());
    Loan::reconstitute(domain::debt::LoanParams {
        id: domain::shared_kernel::LoanId::new_v4(),
        family_id: FamilyId::new_v4(),
        name: LoanName::try_new("Car Loan").unwrap_or_else(|_| unreachable!()),
        lender: None,
        loan_kind_id: LoanKindId::new_v4(),
        linked_account_id: None,
        principal: PositiveMoney::new(dec!(2000.00), eur.clone())
            .unwrap_or_else(|_| unreachable!()),
        current_balance: NonNegativeMoney::new(dec!(1000.00), eur.clone())
            .unwrap_or_else(|_| unreachable!()),
        annual_interest_rate: AnnualInterestRate::from_percent_str("12")
            .unwrap_or_else(|_| unreachable!()),
        monthly_payment: PositiveMoney::new(dec!(250.00), eur).unwrap_or_else(|_| unreachable!()),
        next_payment_date,
        payment_due_day,
        opened_date: d(2025, 1, 1),
        expected_payoff_date: None,
        status: LoanStatus::Active,
        created_at: base_time(),
        deleted_at: None,
    })
}

fn active_eur_account(owner_member_id: MemberId) -> AccountAccess {
    AccountAccess {
        account_id: AccountId::new_v4(),
        owner_member_id,
        kind: AccountKind::BankAccount,
        currency: CurrencyCode::try_new("EUR").unwrap_or_else(|_| unreachable!()),
        is_deleted: false,
    }
}

fn payment_params(
    actor: FamilyActor,
    paid_date: NaiveDate,
    amount: rust_decimal::Decimal,
    principal: rust_decimal::Decimal,
    interest: rust_decimal::Decimal,
    currency: &CurrencyCode,
) -> RecordLoanPaymentParams {
    RecordLoanPaymentParams {
        actor,
        paid_date,
        amount: PositiveMoney::new(amount, currency.clone()).unwrap_or_else(|_| unreachable!()),
        principal_portion: NonNegativeMoney::new(principal, currency.clone())
            .unwrap_or_else(|_| unreachable!()),
        interest_portion: NonNegativeMoney::new(interest, currency.clone())
            .unwrap_or_else(|_| unreachable!()),
        purpose: PaymentPurpose::Installment,
        idempotency_key: Uuid::new_v4(),
        source_amount: None,
    }
}

/// `250.00 = 240.00 + 10.00 EUR` payment with an explicit `purpose` (`LN-18`, `LN-50`).
fn purpose_params(
    actor: FamilyActor,
    paid_date: NaiveDate,
    purpose: PaymentPurpose,
) -> RecordLoanPaymentParams {
    RecordLoanPaymentParams {
        purpose,
        ..payment_params(
            actor,
            paid_date,
            dec!(250.00),
            dec!(240.00),
            dec!(10.00),
            &eur(),
        )
    }
}

fn sample_loan_params(
    family_id: FamilyId,
    actor: FamilyActor,
) -> Result<RegisterLoanParams, DomainError> {
    let eur = CurrencyCode::try_new("EUR")?;
    let date = NaiveDate::from_ymd_opt(2026, 12, 15).ok_or(DomainError::Internal {
        message: "invalid test date".to_owned(),
    })?;
    Ok(RegisterLoanParams {
        family_id,
        actor,
        name: LoanName::try_new("Apartment")?,
        lender: None,
        principal: PositiveMoney::new(dec!(10000.00), eur.clone())?,
        current_balance: Some(PositiveMoney::new(dec!(9000.00), eur.clone())?),
        annual_interest_rate: AnnualInterestRate::from_percent_str("7.99")?,
        monthly_payment: PositiveMoney::new(dec!(300.00), eur)?,
        next_payment_date: date,
        payment_due_day: None,
        opened_date: date,
        expected_payoff_date: None,
    })
}

// ─── Payoff Engine (Slice B7, LN-32..LN-43) ──────────────────────────────────

fn eur() -> CurrencyCode {
    CurrencyCode::try_new("EUR").unwrap_or_else(|_| unreachable!())
}

fn non_neg_eur(amount: Decimal) -> NonNegativeMoney {
    NonNegativeMoney::new(amount, eur()).unwrap_or_else(|_| unreachable!())
}

fn ym(year: i32, month: u32) -> YearMonth {
    YearMonth::from_ym(year, month).unwrap_or_else(|_| unreachable!())
}

fn active_plan_loan(
    loan_id: LoanId,
    balance: Decimal,
    rate_percent: &str,
    minimum: Decimal,
) -> PlanLoanInput {
    let rate = AnnualInterestRate::from_percent_str(rate_percent)
        .unwrap_or_else(|_| unreachable!())
        .as_fraction();
    PlanLoanInput {
        loan_id,
        balance: non_neg_eur(balance),
        annual_rate_fraction: rate,
        minimum: non_neg_eur(minimum),
        debt_service_cost: None,
        status: PlanLoanStatus::Active,
    }
}

fn run_plan(strategy: Strategy, extra: Decimal, loans: Vec<PlanLoanInput>) -> PlanResult {
    RepaymentPlanCalculator::simulate(&RepaymentPlanInput {
        strategy,
        plan_currency: eur(),
        start_month: ym(2026, 12),
        extra_budget: non_neg_eur(extra),
        loans,
    })
    .unwrap_or_else(|_| unreachable!())
}

#[test]
fn ln_32_monthly_interest_uses_round_half_even_at_two_decimals() {
    let cases = [
        (dec!(1000.00), "18", dec!(15.00)),
        (dec!(333.33), "10", dec!(2.78)),
        (dec!(1.00), "6", dec!(0.00)),
        (dec!(3.00), "6", dec!(0.02)),
    ];

    for (balance, rate_str, expected_interest) in cases {
        let loan = active_plan_loan(LoanId::new_v4(), balance, rate_str, dec!(50.00));
        let res = run_plan(Strategy::Avalanche, Decimal::ZERO, vec![loan]);
        assert_eq!(
            res.projections[0].loans[0].interest.amount(),
            expected_interest,
            "LN-32: balance={balance} rate={rate_str}%"
        );
    }
}

#[test]
fn ln_33_over_minimum_caps_at_due_and_rolls_unspent_minimum() {
    let loan = active_plan_loan(LoanId::new_v4(), dec!(100.00), "12", dec!(250.00));
    for strategy in [Strategy::Avalanche, Strategy::Snowball] {
        let res = run_plan(strategy, Decimal::ZERO, vec![loan.clone()]);
        assert_eq!(res.summary.months, 1);
        assert_eq!(res.summary.payoff_month, Some(ym(2026, 12)));
        let entry = &res.projections[0].loans[0];
        assert_eq!(entry.payment.amount(), dec!(101.00));
        assert_eq!(entry.ending_balance.amount(), dec!(0.00));
    }

    // Two loans: unspent 149.00 minimum from A rolls same-month to B.
    let id_a = LoanId::new_v4();
    let id_b = LoanId::new_v4();
    let a = active_plan_loan(id_a, dec!(100.00), "12", dec!(250.00));
    let b = active_plan_loan(id_b, dec!(500.00), "0", dec!(50.00));
    let res = run_plan(Strategy::Avalanche, Decimal::ZERO, vec![a, b]);
    let b_month1 = res.projections[0]
        .loans
        .iter()
        .find(|e| e.loan_id == id_b)
        .unwrap();
    assert_eq!(b_month1.payment.amount(), dec!(199.00));
    assert_eq!(b_month1.ending_balance.amount(), dec!(301.00));
}

fn four_target_order_loans() -> (LoanId, LoanId, LoanId, LoanId, Vec<PlanLoanInput>) {
    let id_a = LoanId::new_v4();
    let id_c = LoanId::new_v4();
    let id_1 = LoanId::new_v4();
    let id_2 = LoanId::new_v4();
    let (id_b, id_d) = if id_1 < id_2 {
        (id_1, id_2)
    } else {
        (id_2, id_1)
    };
    let loans = vec![
        active_plan_loan(id_a, dec!(5000.00), "20", dec!(150.00)),
        active_plan_loan(id_b, dec!(2000.00), "20", dec!(100.00)),
        active_plan_loan(id_c, dec!(9000.00), "25", dec!(250.00)),
        active_plan_loan(id_d, dec!(2000.00), "20", dec!(100.00)),
    ];
    (id_a, id_b, id_c, id_d, loans)
}

#[test]
fn ln_34_avalanche_orders_rate_desc_balance_asc_loan_id_asc() {
    let (id_a, id_b, id_c, id_d, loans) = four_target_order_loans();
    let res = run_plan(Strategy::Avalanche, dec!(100.00), loans);
    let actual_order: Vec<LoanId> = res.projections[0]
        .loans
        .iter()
        .map(|entry| entry.loan_id)
        .collect();
    assert_eq!(actual_order, vec![id_c, id_b, id_d, id_a]);
}

#[test]
fn ln_35_snowball_orders_starting_balance_asc_rate_desc_loan_id_asc_fixed() {
    let (id_a, id_b, id_c, id_d, loans) = four_target_order_loans();
    let res = run_plan(Strategy::Snowball, dec!(100.00), loans);
    let actual_order: Vec<LoanId> = res.projections[0]
        .loans
        .iter()
        .map(|entry| entry.loan_id)
        .collect();
    assert_eq!(actual_order, vec![id_b, id_d, id_a, id_c]);

    // Fixed starting balance order: after month 1 balances cross (`next` 250 < `tiny` 370),
    // yet target priority remains `tiny` first in month 2 (unlike dynamic re-sorting).
    let tiny = LoanId::new_v4();
    let next = LoanId::new_v4();
    let res_fixed = run_plan(
        Strategy::Snowball,
        dec!(10.00),
        vec![
            active_plan_loan(next, dec!(500.00), "0", dec!(250.00)),
            active_plan_loan(tiny, dec!(400.00), "0", dec!(20.00)),
        ],
    );
    let tiny_m1 = res_fixed.projections[0]
        .loans
        .iter()
        .find(|e| e.loan_id == tiny)
        .unwrap();
    let next_m1 = res_fixed.projections[0]
        .loans
        .iter()
        .find(|e| e.loan_id == next)
        .unwrap();
    assert_eq!(tiny_m1.ending_balance.amount(), dec!(370.00));
    assert_eq!(next_m1.ending_balance.amount(), dec!(250.00));

    let tiny_m2 = res_fixed.projections[1]
        .loans
        .iter()
        .find(|e| e.loan_id == tiny)
        .unwrap();
    let next_m2 = res_fixed.projections[1]
        .loans
        .iter()
        .find(|e| e.loan_id == next)
        .unwrap();
    assert_eq!(tiny_m2.payment.amount(), dec!(30.00));
    assert_eq!(next_m2.payment.amount(), dec!(250.00));
}

#[test]
fn ln_36_snowflake_rollover_transfers_unspent_and_freed_minimums() {
    let id_a = LoanId::new_v4();
    let id_b = LoanId::new_v4();
    let loans = vec![
        active_plan_loan(id_a, dec!(250.00), "0", dec!(100.00)),
        active_plan_loan(id_b, dec!(1000.00), "0", dec!(100.00)),
    ];

    for strategy in [Strategy::Avalanche, Strategy::Snowball] {
        let res = run_plan(strategy, dec!(100.00), loans.clone());
        assert_eq!(res.summary.months, 5);
        assert_eq!(res.summary.payoff_month, Some(ym(2027, 4)));

        let by_id = |month: usize, id: LoanId| {
            res.projections[month]
                .loans
                .iter()
                .find(|e| e.loan_id == id)
                .unwrap()
                .clone()
        };

        assert_eq!(by_id(0, id_a).payment.amount(), dec!(200.00));
        assert_eq!(by_id(0, id_a).ending_balance.amount(), dec!(50.00));
        assert_eq!(by_id(0, id_b).payment.amount(), dec!(100.00));
        assert_eq!(by_id(0, id_b).ending_balance.amount(), dec!(900.00));

        assert_eq!(by_id(1, id_a).payment.amount(), dec!(50.00));
        assert_eq!(by_id(1, id_a).ending_balance.amount(), dec!(0.00));
        assert_eq!(by_id(1, id_b).payment.amount(), dec!(250.00));
        assert_eq!(by_id(1, id_b).ending_balance.amount(), dec!(650.00));

        assert_eq!(by_id(2, id_b).payment.amount(), dec!(300.00));
        assert_eq!(by_id(2, id_b).ending_balance.amount(), dec!(350.00));
        assert_eq!(by_id(3, id_b).payment.amount(), dec!(300.00));
        assert_eq!(by_id(3, id_b).ending_balance.amount(), dec!(50.00));
        assert_eq!(by_id(4, id_b).payment.amount(), dec!(50.00));
        assert_eq!(by_id(4, id_b).ending_balance.amount(), dec!(0.00));

        let sum_a = res
            .loan_summaries
            .iter()
            .find(|s| s.loan_id == id_a)
            .unwrap();
        let sum_b = res
            .loan_summaries
            .iter()
            .find(|s| s.loan_id == id_b)
            .unwrap();
        assert_eq!(sum_a.payoff_month_index, Some(2));
        assert_eq!(sum_b.payoff_month_index, Some(5));
    }
}

#[test]
fn ln_37_baseline_runs_minimums_only_without_rollover_and_computes_savings() {
    let a = active_plan_loan(LoanId::new_v4(), dec!(250.00), "12", dec!(100.00));
    let b = active_plan_loan(LoanId::new_v4(), dec!(1000.00), "18", dec!(100.00));
    let res = run_plan(Strategy::Avalanche, dec!(200.00), vec![a, b]);

    assert!(res.baseline.months > res.summary.months);
    assert!(res.baseline.total_interest.amount() > res.summary.total_interest.amount());
    assert_eq!(
        res.interest_saved.amount(),
        res.baseline.total_interest.amount() - res.summary.total_interest.amount()
    );
    assert_eq!(
        res.months_saved,
        i32::try_from(res.baseline.months).unwrap() - i32::try_from(res.summary.months).unwrap()
    );

    // Explicitly prove baseline disables freed-minimum rollover even with extra_budget = 0.00:
    // Loan A (200 @ 0%, min 100) finishes month 2; strategy rolls +100 into B (6 months total:
    // 100+100 on B in m1-2 leaves 800, then 200/mo in m3-6), while baseline pays B only
    // 100/mo for all 10 months (`months_saved == 4`).
    let no_extra = run_plan(
        Strategy::Snowball,
        Decimal::ZERO,
        vec![
            active_plan_loan(LoanId::new_v4(), dec!(200.00), "0", dec!(100.00)),
            active_plan_loan(LoanId::new_v4(), dec!(1000.00), "0", dec!(100.00)),
        ],
    );
    assert_eq!(no_extra.summary.months, 6);
    assert_eq!(no_extra.baseline.months, 10);
    assert_eq!(no_extra.months_saved, 4);
}

#[test]
fn ln_38_horizon_cap_returns_ok_with_unpaid_loans_even_when_nothing_pays_off() {
    // (a) one loan 10000.00 @ 36 % (interest 300.00), min 100.00: nothing ever pays off.
    let big_id = LoanId::new_v4();
    let big = active_plan_loan(big_id, dec!(10000.00), "36", dec!(100.00));
    for strategy in [Strategy::Avalanche, Strategy::Snowball] {
        let alone = run_plan(strategy, Decimal::ZERO, vec![big.clone()]);
        assert_eq!(alone.summary.months, 600);
        assert_eq!(alone.summary.payoff_month, None);
        let big_sum = &alone.loan_summaries[0];
        assert_eq!(big_sum.loan_id, big_id);
        assert_eq!(big_sum.payoff_month, None);
        assert!(big_sum.has_negative_amortization);
        assert!(big_sum.remaining_balance.amount() > Decimal::ZERO);
        let month_600 = alone.projections.last().unwrap();
        assert_eq!(month_600.month_index, 600);
        assert!(month_600.loans[0].ending_balance.amount() > Decimal::ZERO);
    }

    // (b) plus a 0 % loan 100.00 with min 50.00: it pays off in month 2, the big one never does.
    let small_id = LoanId::new_v4();
    let small = active_plan_loan(small_id, dec!(100.00), "0", dec!(50.00));
    let partial = run_plan(Strategy::Snowball, Decimal::ZERO, vec![big, small]);
    assert_eq!(partial.summary.months, 600);
    assert_eq!(partial.summary.payoff_month, None);

    let small_sum = partial
        .loan_summaries
        .iter()
        .find(|s| s.loan_id == small_id)
        .unwrap();
    let big_sum = partial
        .loan_summaries
        .iter()
        .find(|s| s.loan_id == big_id)
        .unwrap();
    assert_eq!(small_sum.payoff_month_index, Some(2));
    assert_eq!(small_sum.payoff_month, Some(ym(2027, 1)));
    assert_eq!(big_sum.payoff_month, None);
    assert!(big_sum.remaining_balance.amount() > Decimal::ZERO);
}

#[test]
fn ln_38_high_apr_payday_negative_amortization_does_not_overflow_decimal() {
    let payday_id = LoanId::new_v4();
    let payday = active_plan_loan(payday_id, dec!(1000.00), "999.9999", dec!(10.00));
    let alone = run_plan(Strategy::Avalanche, Decimal::ZERO, vec![payday.clone()]);
    assert_eq!(alone.summary.payoff_month, None);
    assert!(alone.loan_summaries[0].has_negative_amortization);

    let normal_id = LoanId::new_v4();
    let normal = active_plan_loan(normal_id, dec!(500.00), "10", dec!(250.00));
    let mixed = run_plan(Strategy::Avalanche, Decimal::ZERO, vec![normal, payday]);
    let normal_sum = mixed
        .loan_summaries
        .iter()
        .find(|s| s.loan_id == normal_id)
        .unwrap();
    let payday_sum = mixed
        .loan_summaries
        .iter()
        .find(|s| s.loan_id == payday_id)
        .unwrap();
    assert!(normal_sum.payoff_month.is_some());
    assert_eq!(payday_sum.payoff_month, None);
    assert!(payday_sum.has_negative_amortization);
}

#[test]
fn ln_39_negative_amortization_flag_set_when_payment_at_or_below_interest() {
    // 10000.00 @ 36 % -> interest 300.00; minimum 250.00.
    let id = LoanId::new_v4();
    let neg_loan = active_plan_loan(id, dec!(10000.00), "36", dec!(250.00));

    let no_extra = run_plan(Strategy::Avalanche, Decimal::ZERO, vec![neg_loan.clone()]);
    assert_eq!(no_extra.loan_summaries[0].loan_id, id);
    assert!(no_extra.loan_summaries[0].has_negative_amortization);
    assert_eq!(no_extra.loan_summaries[0].payoff_month, None);

    // extra 100.00 targets this loan: payment 350.00 > 300.00 interest.
    let with_extra = run_plan(Strategy::Avalanche, dec!(100.00), vec![neg_loan]);
    assert!(!with_extra.loan_summaries[0].has_negative_amortization);
    assert!(with_extra.loan_summaries[0].payoff_month.is_some());
}

#[test]
fn ln_40_excludes_paused_paid_off_and_deleted_loans_and_builds_from_aggregates() {
    let active_loan = default_b3_loan();
    let mut paused_loan = default_b3_loan();
    paused_loan
        .update_at(
            update_status_params(actor(Role::Owner), LoanStatus::Paused),
            &system_kind().unwrap(),
            base_time(),
        )
        .unwrap();

    let mut paid_off_loan = default_b3_loan();
    let payer = active_eur_account(actor(Role::Owner).member_id());
    paid_off_loan
        .record_payment_at(
            payment_params(
                actor(Role::Owner),
                d(2026, 12, 10),
                dec!(1000.00),
                dec!(1000.00),
                dec!(0.00),
                &eur(),
            ),
            &payer,
            None,
            base_time(),
        )
        .unwrap();

    let mut deleted_loan = default_b3_loan();
    deleted_loan
        .soft_delete_at(actor(Role::Owner), base_time())
        .unwrap();

    let inputs = vec![
        plan_loan_input_from_loan(&active_loan, non_neg_eur(dec!(250.00))),
        plan_loan_input_from_loan(&paused_loan, non_neg_eur(dec!(250.00))),
        plan_loan_input_from_loan(&paid_off_loan, non_neg_eur(dec!(250.00))),
        plan_loan_input_from_loan(&deleted_loan, non_neg_eur(dec!(250.00))),
    ];
    let res = run_plan(Strategy::Avalanche, Decimal::ZERO, inputs);
    assert_eq!(res.loan_summaries.len(), 1);
    assert_eq!(res.loan_summaries[0].loan_id, active_loan.id());

    let mut expected_excluded = vec![
        ExcludedLoan {
            loan_id: paused_loan.id(),
            status: PlanLoanStatus::Paused,
        },
        ExcludedLoan {
            loan_id: paid_off_loan.id(),
            status: PlanLoanStatus::PaidOff,
        },
        ExcludedLoan {
            loan_id: deleted_loan.id(),
            status: PlanLoanStatus::Deleted,
        },
    ];
    expected_excluded.sort_by_key(|e| e.loan_id);
    assert_eq!(res.excluded_loans, expected_excluded);

    // Empty active portfolio returns empty 0-month plan cleanly.
    let empty_only = run_plan(
        Strategy::Snowball,
        dec!(100.00),
        vec![plan_loan_input_from_loan(
            &paused_loan,
            non_neg_eur(dec!(250.00)),
        )],
    );
    assert_eq!(empty_only.summary.months, 0);
    assert_eq!(empty_only.summary.payoff_month, None);
    assert!(empty_only.projections.is_empty());
    assert_eq!(empty_only.excluded_loans.len(), 1);
}

fn arb_plan_loans() -> impl PropStrategy<Value = (Vec<PlanLoanInput>, Decimal)> {
    let extreme_loan = (1_i64..=100_000_000, 0_i64..=9_999_999, 1_i64..=5_000_000);
    let solvable_loan = (1_i64..=5_000_000, 0_i64..=360_000, 5_000_i64..=5_000_000);
    let loan_strat = prop_oneof![solvable_loan, extreme_loan];
    (prop::collection::vec(loan_strat, 1..=6), 0_i64..=5_000_000).prop_map(|(rows, extra_cents)| {
        let loans = rows
            .into_iter()
            .map(|(bal_cents, rate_micros, min_cents)| PlanLoanInput {
                loan_id: LoanId::new_v4(),
                balance: non_neg_eur(Decimal::new(bal_cents, 2)),
                annual_rate_fraction: Decimal::new(rate_micros, 6),
                minimum: non_neg_eur(Decimal::new(min_cents, 2)),
                debt_service_cost: None,
                status: PlanLoanStatus::Active,
            })
            .collect();
        (loans, Decimal::new(extra_cents, 2))
    })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn ln_41_prop_balances_non_negative_and_payments_capped((loans, extra) in arb_plan_loans()) {
        for strategy in [Strategy::Avalanche, Strategy::Snowball] {
            let plan = match RepaymentPlanCalculator::simulate(&RepaymentPlanInput {
                strategy,
                plan_currency: eur(),
                start_month: ym(2026, 12),
                extra_budget: non_neg_eur(extra),
                loans: loans.clone(),
            }) {
                Ok(plan) => plan,
                Err(other) => {
                    prop_assert!(false, "unexpected simulation error: {other}");
                    continue;
                }
            };

            let mut paid_off_ids = std::collections::BTreeSet::new();
            for month in &plan.projections {
                for entry in &month.loans {
                    let starting = entry.starting_balance.amount();
                    let interest = entry.interest.amount();
                    let payment = entry.payment.amount();
                    let ending = entry.ending_balance.amount();

                    prop_assert!(ending >= Decimal::ZERO);
                    prop_assert!(payment <= starting + interest);
                    if paid_off_ids.contains(&entry.loan_id) {
                        prop_assert_eq!(payment, Decimal::ZERO);
                        prop_assert_eq!(ending, Decimal::ZERO);
                    } else if ending == Decimal::ZERO {
                        paid_off_ids.insert(entry.loan_id);
                    }
                }
            }
        }
    }

    #[test]
    fn ln_42_prop_principal_paid_sums_to_starting_balance((loans, extra) in arb_plan_loans()) {
        let starting_by_id: BTreeMap<LoanId, Decimal> = loans
            .iter()
            .map(|l| (l.loan_id, l.balance.amount()))
            .collect();

        for strategy in [Strategy::Avalanche, Strategy::Snowball] {
            let plan = match RepaymentPlanCalculator::simulate(&RepaymentPlanInput {
                strategy,
                plan_currency: eur(),
                start_month: ym(2026, 12),
                extra_budget: non_neg_eur(extra),
                loans: loans.clone(),
            }) {
                Ok(plan) => plan,
                Err(other) => {
                    prop_assert!(false, "unexpected simulation error: {other}");
                    continue;
                }
            };

            for summary in &plan.loan_summaries {
                let Some(payoff_m) = summary.payoff_month_index else {
                    continue;
                };
                let mut principal_sum = Decimal::ZERO;
                let mut interest_sum = Decimal::ZERO;
                for month in plan.projections.iter().take(usize::try_from(payoff_m).unwrap_or(0)) {
                    for entry in month.loans.iter().filter(|e| e.loan_id == summary.loan_id) {
                        principal_sum += entry.payment.amount() - entry.interest.amount();
                        interest_sum += entry.interest.amount();
                    }
                }
                let starting = starting_by_id.get(&summary.loan_id).copied().unwrap_or(Decimal::ZERO);
                prop_assert_eq!(principal_sum, starting);
                prop_assert_eq!(interest_sum, summary.total_interest.amount());
            }
        }
    }

    #[test]
    fn ln_43_prop_deterministic_and_avalanche_beats_snowball((mut loans, extra) in arb_plan_loans()) {
        let run = |strategy: Strategy, list: Vec<PlanLoanInput>| {
            RepaymentPlanCalculator::simulate(&RepaymentPlanInput {
                strategy,
                plan_currency: eur(),
                start_month: ym(2026, 12),
                extra_budget: non_neg_eur(extra),
                loans: list,
            })
        };

        let ava_first = run(Strategy::Avalanche, loans.clone());
        let ava_second = run(Strategy::Avalanche, loans.clone());
        prop_assert_eq!(&ava_first, &ava_second);

        loans.rotate_left(1);
        loans.reverse();
        let ava_permuted = run(Strategy::Avalanche, loans.clone());
        prop_assert_eq!(&ava_first, &ava_permuted);

        let snow = run(Strategy::Snowball, loans.clone());
        match (ava_first, snow) {
            (Ok(a), Ok(s)) => {
                if a.summary.payoff_month.is_some() && s.summary.payoff_month.is_some() {
                    let max_months = a.summary.months.max(s.summary.months);
                    let tolerance = Decimal::new(1, 2)
                        * Decimal::from(max_months)
                        * Decimal::from(loans.len());
                    prop_assert!(
                        a.summary.total_interest.amount() <= s.summary.total_interest.amount() + tolerance
                    );
                }
            }
            (a_res, s_res) => {
                prop_assert!(
                    false,
                    "unexpected strategy error: avalanche={a_res:?} snowball={s_res:?}"
                );
            }
        }
    }
}
