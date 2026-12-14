//! Blind spec-backed conformance tests for stored repayment plans in
//! `backend/specs/domain/loan-repayment.md` (`LN-53`; Sprint 5 B2). `LN-52` and `LN-54` are
//! HTTP rules, tested in `lambdas/debt_planner_service/tests/stored_plans_api.rs`.

use chrono::{DateTime, NaiveDate, Utc};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use uuid::Uuid;

use domain::{
    accounts::AccountKind,
    debt::{
        AnnualInterestRate, LenderName, Loan, LoanKind, LoanKindName, LoanKindParams, LoanName,
        LoanStatus, PaymentPurpose, PortfolioHash, PortfolioHashInput, PortfolioLoan,
        RecordLoanPaymentParams, RegisterLoanParams, Strategy, UpdateLoanParams, portfolio_hash,
    },
    ledger::AccountAccess,
    shared_kernel::{
        AccountId, CurrencyCode, FamilyActor, FamilyId, LoanKindId, MemberId, NonNegativeMoney,
        PositiveMoney, Role, SignedMoney,
    },
};

#[test]
fn ln_53_portfolio_hash_covers_non_derived_inputs_only_and_ignores_loan_order() {
    let owner = FamilyActor::new(MemberId::new_v4(), Role::Owner, &[]);
    let personal = system_kind("personal_loan", "Personal Loan");
    let cc = system_kind("credit_card", "Credit Card");
    let family = FamilyId::new_v4();
    let card = account(AccountKind::CreditCard);

    let a = manual(family, owner, &personal, "Car");
    let b = manual(family, owner, &personal, "Bank");
    let mut linked =
        Loan::register_linked_at(params(family, owner, "Visa", None), &cc, &card, now())
            .unwrap_or_else(|_| unreachable!())
            .0;
    let budget = money(dec!(200.00));
    let base = Scenario {
        strategy: Strategy::Avalanche,
        budget: budget.clone(),
        plan_currency: eur(),
        loans: vec![a.clone(), b.clone(), linked.clone()],
    };
    let h0 = base.hash();

    // Deterministic, 64 lowercase hex, independent of loan order and decimal scale.
    assert_eq!(h0, base.hash());
    assert_eq!(h0.as_str().len(), 64);
    assert!(PortfolioHash::try_from_hex(h0.as_str()).is_ok());
    let reordered = Scenario {
        loans: vec![linked.clone(), b.clone(), a.clone()],
        ..base.clone()
    };
    assert_eq!(reordered.hash(), h0);
    let rescaled = Scenario {
        budget: money(dec!(200.0000)),
        ..base.clone()
    };
    assert_eq!(
        rescaled.hash(),
        h0,
        "200.00 and 200.0000 are the same budget"
    );

    // Changes: a loan added or deleted.
    let c = manual(family, owner, &personal, "Extra");
    let mut added = base.clone();
    added.loans.push(c);
    assert_ne!(added.hash(), h0, "loan added");
    let mut deleted = base.clone();
    deleted.loans.retain(|l| l.id() != b.id());
    assert_ne!(
        deleted.hash(),
        h0,
        "loan deleted (left out of the non-deleted set)"
    );

    // Changes: paused, then resumed (back to the original hash).
    let mut paused_loan = a.clone();
    edit(&mut paused_loan, owner, &personal, |p| {
        p.status = LoanStatus::Paused
    });
    let paused = base.with_loan(&paused_loan);
    assert_ne!(paused.hash(), h0, "loan paused");
    let mut resumed_loan = paused_loan.clone();
    edit(&mut resumed_loan, owner, &personal, |p| {
        p.status = LoanStatus::Active
    });
    let resumed = base.with_loan(&resumed_loan);
    assert_ne!(resumed.hash(), paused.hash(), "loan resumed");
    assert_eq!(resumed.hash(), h0);

    // Changes: an unlinked loan's balance, rate or minimum.
    let mut paid = a.clone();
    paid.record_payment_at(
        payment(owner),
        &account(AccountKind::BankAccount),
        None,
        now(),
    )
    .unwrap_or_else(|_| unreachable!());
    assert_ne!(base.with_loan(&paid).hash(), h0, "unlinked balance changed");
    let mut rate = a.clone();
    edit(&mut rate, owner, &personal, |p| {
        p.annual_interest_rate =
            AnnualInterestRate::from_percent_str("9.99").unwrap_or_else(|_| unreachable!());
    });
    assert_ne!(base.with_loan(&rate).hash(), h0, "rate changed");
    let mut minimum = a.clone();
    edit(&mut minimum, owner, &personal, |p| {
        p.monthly_payment = positive(dec!(175.00));
    });
    assert_ne!(base.with_loan(&minimum).hash(), h0, "minimum changed");
    let more_obligations = ScenarioWithObligations {
        extra_minimum: dec!(25.00),
        ..ScenarioWithObligations::from(&base)
    };
    assert_ne!(more_obligations.hash(), h0, "DebtServiceCost changed");

    // Changes: strategy, extra budget, plan currency.
    let snowball = Scenario {
        strategy: Strategy::Snowball,
        ..base.clone()
    };
    assert_ne!(snowball.hash(), h0, "strategy changed");
    let bigger = Scenario {
        budget: money(dec!(250.00)),
        ..base.clone()
    };
    assert_ne!(bigger.hash(), h0, "extra budget changed");
    let mdl = Scenario {
        plan_currency: CurrencyCode::try_new("MDL").unwrap_or_else(|_| unreachable!()),
        ..base.clone()
    };
    assert_ne!(mdl.hash(), h0, "plan currency changed");

    // Unchanged: a linked loan's derived balance (a card purchase).
    linked
        .apply_linked_card_balance(&SignedMoney::new(dec!(-640.00), eur()))
        .unwrap_or_else(|_| unreachable!());
    assert_eq!(
        base.with_loan(&linked).hash(),
        h0,
        "derived balance ignored"
    );

    // Unchanged: rename and lender change.
    let mut renamed = a.clone();
    edit(&mut renamed, owner, &personal, |p| {
        p.name = LoanName::try_new("Family Car").unwrap_or_else(|_| unreachable!());
        p.lender = Some(LenderName::try_new("Other Bank").unwrap_or_else(|_| unreachable!()));
    });
    assert_eq!(
        base.with_loan(&renamed).hash(),
        h0,
        "rename and lender ignored"
    );

    // Unchanged: FX rates are not an input. Each loan contributes its amounts in its own
    // currency, unconverted, so a new exchange rate cannot reach the hash.
    let input = PortfolioLoan::from_loan(&a, dec!(150.00));
    assert_eq!(input.currency, a.currency().clone());
    assert_eq!(input.balance, Some(a.current_balance().amount()));
    assert_eq!(input.minimum, dec!(150.00));
}

// ─── Helpers ──────────────────────────────────────────────────────────────────

#[derive(Clone)]
struct Scenario {
    strategy: Strategy,
    budget: NonNegativeMoney,
    plan_currency: CurrencyCode,
    loans: Vec<Loan>,
}

impl Scenario {
    fn hash(&self) -> PortfolioHash {
        ScenarioWithObligations::from(self).hash()
    }

    fn with_loan(&self, changed: &Loan) -> Self {
        let mut out = self.clone();
        for loan in &mut out.loans {
            if loan.id() == changed.id() {
                *loan = changed.clone();
            }
        }
        out
    }
}

/// A [`Scenario`] whose loans all carry `extra_minimum` of linked obligations on top of
/// `monthly_payment` (`DebtServiceCost`).
struct ScenarioWithObligations {
    strategy: Strategy,
    budget: NonNegativeMoney,
    plan_currency: CurrencyCode,
    loans: Vec<Loan>,
    extra_minimum: Decimal,
}

impl From<&Scenario> for ScenarioWithObligations {
    fn from(s: &Scenario) -> Self {
        Self {
            strategy: s.strategy,
            budget: s.budget.clone(),
            plan_currency: s.plan_currency.clone(),
            loans: s.loans.clone(),
            extra_minimum: Decimal::ZERO,
        }
    }
}

impl ScenarioWithObligations {
    fn hash(&self) -> PortfolioHash {
        let loans: Vec<PortfolioLoan> = self
            .loans
            .iter()
            .map(|loan| {
                PortfolioLoan::from_loan(loan, loan.monthly_payment().amount() + self.extra_minimum)
            })
            .collect();
        portfolio_hash(&PortfolioHashInput {
            strategy: self.strategy,
            extra_budget: &self.budget,
            plan_currency: &self.plan_currency,
            loans: &loans,
        })
    }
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

fn eur() -> CurrencyCode {
    CurrencyCode::try_new("EUR").unwrap_or_else(|_| unreachable!())
}

fn money(amount: Decimal) -> NonNegativeMoney {
    NonNegativeMoney::new(amount, eur()).unwrap_or_else(|_| unreachable!())
}

fn positive(amount: Decimal) -> PositiveMoney {
    PositiveMoney::new(amount, eur()).unwrap_or_else(|_| unreachable!())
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

fn account(kind: AccountKind) -> AccountAccess {
    AccountAccess {
        account_id: AccountId::new_v4(),
        owner_member_id: MemberId::new_v4(),
        kind,
        currency: eur(),
        is_deleted: false,
    }
}

fn params(
    family_id: FamilyId,
    actor: FamilyActor,
    name: &str,
    current_balance: Option<PositiveMoney>,
) -> RegisterLoanParams {
    RegisterLoanParams {
        family_id,
        actor,
        name: LoanName::try_new(name).unwrap_or_else(|_| unreachable!()),
        lender: None,
        principal: positive(dec!(5000.00)),
        current_balance,
        annual_interest_rate: AnnualInterestRate::from_percent_str("18.00")
            .unwrap_or_else(|_| unreachable!()),
        monthly_payment: positive(dec!(150.00)),
        next_payment_date: d(2027, 1, 15),
        payment_due_day: None,
        opened_date: d(2026, 1, 1),
        expected_payoff_date: None,
    }
}

fn manual(family_id: FamilyId, actor: FamilyActor, kind: &LoanKind, name: &str) -> Loan {
    let p = params(family_id, actor, name, Some(positive(dec!(1200.00))));
    Loan::register_at(p, kind, now())
        .unwrap_or_else(|_| unreachable!())
        .0
}

fn edit(
    loan: &mut Loan,
    actor: FamilyActor,
    kind: &LoanKind,
    change: impl FnOnce(&mut UpdateLoanParams),
) {
    let mut p = UpdateLoanParams {
        actor,
        name: loan.name().clone(),
        lender: loan.lender().cloned(),
        annual_interest_rate: loan.annual_interest_rate(),
        monthly_payment: loan.monthly_payment().clone(),
        next_payment_date: loan.next_payment_date(),
        payment_due_day: None,
        expected_payoff_date: loan.expected_payoff_date(),
        status: loan.status(),
        current_balance: None,
    };
    change(&mut p);
    loan.update_at(p, kind, now())
        .unwrap_or_else(|err| panic!("edit failed: {err:?}"));
}

fn payment(actor: FamilyActor) -> RecordLoanPaymentParams {
    RecordLoanPaymentParams {
        actor,
        paid_date: d(2027, 1, 15),
        amount: positive(dec!(200.00)),
        principal_portion: money(dec!(200.00)),
        interest_portion: money(dec!(0.00)),
        purpose: PaymentPurpose::Extra,
        idempotency_key: Uuid::new_v4(),
        source_amount: None,
    }
}
