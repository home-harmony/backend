//! Pure domain evaluation of monthly budget `spent`, `loan_payments`, and True Disposable Surplus
//! (`BG-07`, `BG-09..15`, `BG-36`, `BG-39`; ADR-0010, ADR-0013).
//!
//! Shared by `budget_service` (on every budget response) and `infrastructure`'s `DsqlSurplusReader`
//! implementation of `debt::SurplusReader`.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::NaiveDate;
use rust_decimal::{Decimal, RoundingStrategy};

use super::{
    monthly_budget::{BudgetEnvelope, MonthlyBudget},
    ports::{BudgetLoanCommitment, MonthlySpendingEntry, SpendingEntryKind},
    value_objects::EnvelopeKind,
};
use crate::{
    debt::LoanStatus,
    errors::DomainError,
    recurring::{PaymentFrequency, RecurringPayment},
    shared_kernel::{
        CategoryId, CurrencyCode, LoanId, NonNegativeMoney, PositiveMoney, SignedMoney,
    },
};

/// Inputs to [`compute_true_disposable_surplus`] (`BG-14`, `BG-15`, `BG-36`).
pub struct TdsInput<'a> {
    pub budget: &'a MonthlyBudget,
    pub recurring_payments: &'a [RecurringPayment],
    pub loans: &'a [BudgetLoanCommitment],
    /// Linked insurance monthly shares keyed by loan (from `LinkedObligationsReader`).
    pub linked_obligations: &'a HashMap<LoanId, NonNegativeMoney>,
    /// Read-day FX rates (`quote -> rate` where `1 quote = rate home_currency`).
    pub read_day_rates: &'a BTreeMap<CurrencyCode, Decimal>,
}

/// Evaluated True Disposable Surplus (`BG-14`, `BG-36`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TdsResult {
    /// `None` when any rate required for unlinked recurring shares or `DebtServiceCost` is missing.
    pub amount: Option<SignedMoney>,
    /// Sorted `"QUOTE/HOME"` labels for any rates missing on read.
    pub missing_pairs: Vec<String>,
}

/// Inputs to [`evaluate_budget`] (`BG-07`, `BG-09..15`, `BG-36`, `BG-39`).
pub struct BudgetEvaluationInput<'a> {
    pub budget: &'a MonthlyBudget,
    pub category_names: &'a HashMap<CategoryId, String>,
    pub recurring_payments: &'a [RecurringPayment],
    pub loans: &'a [BudgetLoanCommitment],
    pub linked_obligations: &'a HashMap<LoanId, NonNegativeMoney>,
    pub spending_entries: &'a [MonthlySpendingEntry],
    /// Read-day FX rates (`quote -> rate` where `1 quote = rate home_currency`).
    pub read_day_rates: &'a BTreeMap<CurrencyCode, Decimal>,
    /// Dated FX rates (`(quote, occurred_date) -> rate`) for ledger spending rows (`BG-10`).
    pub dated_rates: &'a BTreeMap<(CurrencyCode, NaiveDate), Decimal>,
}

/// Evaluated per-envelope projection returned inside [`BudgetEvaluation`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvaluatedEnvelope {
    pub envelope: BudgetEnvelope,
    pub spent: NonNegativeMoney,
    pub remaining: SignedMoney,
    pub alert_reached: bool,
    pub spent_incomplete: bool,
    pub missing_pairs: Vec<String>,
}

/// Complete read projection of a [`MonthlyBudget`] (`BG-07`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BudgetEvaluation {
    pub envelopes: Vec<EvaluatedEnvelope>,
    pub loan_payments_amount: NonNegativeMoney,
    pub loan_payments_spent: NonNegativeMoney,
    pub total_committed: NonNegativeMoney,
    pub total_discretionary_limit: NonNegativeMoney,
    pub total_spent: NonNegativeMoney,
    pub spent_incomplete: bool,
    pub missing_pairs: Vec<String>,
    pub tds: TdsResult,
}

/// Computes `true_disposable_surplus` for `input.budget` (`BG-14`, `BG-15`, `BG-36`, `BG-39`).
pub fn compute_true_disposable_surplus(input: &TdsInput<'_>) -> Result<TdsResult, DomainError> {
    let home = input.budget.currency();
    let mut missing = BTreeSet::new();

    let unlinked = sum_unlinked_recurring_shares(
        input.budget.family_id(),
        home,
        input.recurring_payments,
        input.read_day_rates,
        &mut missing,
    )?;
    let discretionary = sum_envelope_limits(input.budget, EnvelopeKind::Discretionary)?;
    let debt_service = sum_loan_debt_service_costs(
        input.budget.family_id(),
        home,
        input.loans,
        input.linked_obligations,
        input.read_day_rates,
        &mut missing,
    )?;

    if !missing.is_empty() {
        return Ok(TdsResult {
            amount: None,
            missing_pairs: missing.into_iter().collect(),
        });
    }

    let surplus = checked_sub(
        checked_sub(
            checked_sub(input.budget.total_income_expected().amount(), unlinked)?,
            discretionary,
        )?,
        debt_service,
    )?;
    Ok(TdsResult {
        amount: Some(SignedMoney::new(normalize_min_2dp(surplus), home.clone())),
        missing_pairs: Vec::new(),
    })
}

/// Evaluates all envelopes, `loan_payments`, totals, and TDS for `input.budget` (`BG-07`,
/// `BG-09..15`, `BG-36`, `BG-39`).
pub fn evaluate_budget(input: &BudgetEvaluationInput<'_>) -> Result<BudgetEvaluation, DomainError> {
    let home = input.budget.currency();
    let ordered = input.budget.envelopes_ordered(input.category_names);
    let mut all_missing = BTreeSet::new();
    let mut any_incomplete = false;
    let mut envelopes_spent_sum = Decimal::ZERO;
    let mut envelopes = Vec::with_capacity(ordered.len());

    for env in ordered {
        let evaluated = evaluate_envelope(env, home, input.spending_entries, input.dated_rates)?;
        envelopes_spent_sum = checked_add(envelopes_spent_sum, evaluated.spent.amount())?;
        any_incomplete |= evaluated.spent_incomplete;
        all_missing.extend(evaluated.missing_pairs.iter().cloned());
        envelopes.push(evaluated);
    }

    let loan_payments_amount = sum_loan_minimums(
        input.budget.family_id(),
        home,
        input.loans,
        input.read_day_rates,
    )?;
    let (loan_payments_spent_val, loan_incomplete) = sum_loan_payment_spending(
        home,
        input.spending_entries,
        input.dated_rates,
        &mut all_missing,
    )?;
    any_incomplete |= loan_incomplete;

    let total_committed_val = checked_add(
        sum_envelope_limits(input.budget, EnvelopeKind::Committed)?,
        loan_payments_amount.amount(),
    )?;
    let total_discretionary_val = sum_envelope_limits(input.budget, EnvelopeKind::Discretionary)?;
    let total_spent_val = checked_add(envelopes_spent_sum, loan_payments_spent_val)?;
    let tds = compute_true_disposable_surplus(&TdsInput {
        budget: input.budget,
        recurring_payments: input.recurring_payments,
        loans: input.loans,
        linked_obligations: input.linked_obligations,
        read_day_rates: input.read_day_rates,
    })?;

    Ok(BudgetEvaluation {
        envelopes,
        loan_payments_amount,
        loan_payments_spent: non_negative(loan_payments_spent_val, home)?,
        total_committed: non_negative(total_committed_val, home)?,
        total_discretionary_limit: non_negative(total_discretionary_val, home)?,
        total_spent: non_negative(total_spent_val, home)?,
        spent_incomplete: any_incomplete,
        missing_pairs: all_missing.into_iter().collect(),
        tds,
    })
}

fn evaluate_envelope(
    env: &BudgetEnvelope,
    home: &CurrencyCode,
    entries: &[MonthlySpendingEntry],
    dated_rates: &BTreeMap<(CurrencyCode, NaiveDate), Decimal>,
) -> Result<EvaluatedEnvelope, DomainError> {
    let mut missing = BTreeSet::new();
    let mut spent_sum = Decimal::ZERO;
    let mut incomplete = false;

    for entry in entries.iter().filter(|e| {
        e.kind == SpendingEntryKind::Expense && e.category_id == Some(env.category_id())
    }) {
        match convert_dated(&entry.amount, entry.occurred_date, home, dated_rates)? {
            Some(converted) => spent_sum = checked_add(spent_sum, converted)?,
            None => {
                incomplete = true;
                missing.insert(format!("{}/{home}", entry.amount.currency()));
            }
        }
    }

    let limit = env.limit_amount().amount();
    let remaining_val = checked_sub(limit, spent_sum)?;
    let alert_reached = is_alert_reached(limit, spent_sum, env.alert_threshold_percent())?;

    Ok(EvaluatedEnvelope {
        envelope: env.clone(),
        spent: non_negative(spent_sum, home)?,
        remaining: SignedMoney::new(normalize_min_2dp(remaining_val), home.clone()),
        alert_reached,
        spent_incomplete: incomplete,
        missing_pairs: missing.into_iter().collect(),
    })
}

fn is_alert_reached(
    limit: Decimal,
    spent: Decimal,
    threshold_percent: i16,
) -> Result<bool, DomainError> {
    if limit == Decimal::ZERO {
        return Ok(spent > Decimal::ZERO);
    }
    let lhs = spent
        .checked_mul(Decimal::from(100))
        .ok_or(DomainError::ArithmeticOverflow {
            operation: "budget alert threshold spent scaling",
        })?;
    let rhs = limit.checked_mul(Decimal::from(threshold_percent)).ok_or(
        DomainError::ArithmeticOverflow {
            operation: "budget alert threshold limit scaling",
        },
    )?;
    Ok(lhs >= rhs)
}

fn sum_unlinked_recurring_shares(
    family_id: crate::shared_kernel::FamilyId,
    home: &CurrencyCode,
    items: &[RecurringPayment],
    read_day_rates: &BTreeMap<CurrencyCode, Decimal>,
    missing: &mut BTreeSet<String>,
) -> Result<Decimal, DomainError> {
    let mut sum = Decimal::ZERO;
    for item in items.iter().filter(|item| {
        item.family_id() == family_id
            && item.is_active()
            && !item.is_deleted()
            && item.linked_loan_id().is_none()
            && item.schedule().frequency() != PaymentFrequency::Irregular
    }) {
        let share = item.monthly_share()?;
        match convert_amount(share.amount(), share.currency(), home, read_day_rates)? {
            Some(converted) => sum = checked_add(sum, converted)?,
            None => {
                missing.insert(format!("{}/{home}", share.currency()));
            }
        }
    }
    Ok(sum)
}

fn sum_loan_debt_service_costs(
    family_id: crate::shared_kernel::FamilyId,
    home: &CurrencyCode,
    loans: &[BudgetLoanCommitment],
    linked_obligations: &HashMap<LoanId, NonNegativeMoney>,
    read_day_rates: &BTreeMap<CurrencyCode, Decimal>,
    missing: &mut BTreeSet<String>,
) -> Result<Decimal, DomainError> {
    let mut sum = Decimal::ZERO;
    for loan in eligible_loans(family_id, loans) {
        let linked = linked_obligations
            .get(&loan.loan_id)
            .cloned()
            .unwrap_or_else(|| NonNegativeMoney::zero(loan.monthly_payment.currency().clone()));
        let cost = linked.add_positive(&loan.monthly_payment)?;
        match convert_amount(cost.amount(), cost.currency(), home, read_day_rates)? {
            Some(converted) => sum = checked_add(sum, converted)?,
            None => {
                missing.insert(format!("{}/{home}", cost.currency()));
            }
        }
    }
    Ok(sum)
}

fn sum_loan_minimums(
    family_id: crate::shared_kernel::FamilyId,
    home: &CurrencyCode,
    loans: &[BudgetLoanCommitment],
    read_day_rates: &BTreeMap<CurrencyCode, Decimal>,
) -> Result<NonNegativeMoney, DomainError> {
    let mut sum = Decimal::ZERO;
    for loan in eligible_loans(family_id, loans) {
        if let Some(converted) = convert_amount(
            loan.monthly_payment.amount(),
            loan.monthly_payment.currency(),
            home,
            read_day_rates,
        )? {
            sum = checked_add(sum, converted)?;
        }
    }
    non_negative(sum, home)
}

fn eligible_loans(
    family_id: crate::shared_kernel::FamilyId,
    loans: &[BudgetLoanCommitment],
) -> impl Iterator<Item = &BudgetLoanCommitment> {
    loans.iter().filter(move |loan| {
        loan.family_id == family_id
            && !loan.is_deleted
            && matches!(loan.status, LoanStatus::Active | LoanStatus::Paused)
    })
}

fn sum_loan_payment_spending(
    home: &CurrencyCode,
    entries: &[MonthlySpendingEntry],
    dated_rates: &BTreeMap<(CurrencyCode, NaiveDate), Decimal>,
    missing: &mut BTreeSet<String>,
) -> Result<(Decimal, bool), DomainError> {
    let mut sum = Decimal::ZERO;
    let mut incomplete = false;
    for entry in entries
        .iter()
        .filter(|e| e.kind == SpendingEntryKind::LoanPayment)
    {
        match convert_dated(&entry.amount, entry.occurred_date, home, dated_rates)? {
            Some(converted) => sum = checked_add(sum, converted)?,
            None => {
                incomplete = true;
                missing.insert(format!("{}/{home}", entry.amount.currency()));
            }
        }
    }
    Ok((sum, incomplete))
}

fn sum_envelope_limits(budget: &MonthlyBudget, kind: EnvelopeKind) -> Result<Decimal, DomainError> {
    let mut sum = Decimal::ZERO;
    for env in budget.envelopes().iter().filter(|env| env.kind() == kind) {
        sum = checked_add(sum, env.limit_amount().amount())?;
    }
    Ok(sum)
}

fn convert_amount(
    amount: Decimal,
    currency: &CurrencyCode,
    home: &CurrencyCode,
    rates: &BTreeMap<CurrencyCode, Decimal>,
) -> Result<Option<Decimal>, DomainError> {
    if currency == home {
        return Ok(Some(amount));
    }
    let Some(rate) = rates.get(currency).copied().filter(|r| *r > Decimal::ZERO) else {
        return Ok(None);
    };
    round_converted(amount, rate).map(Some)
}

fn convert_dated(
    amount: &PositiveMoney,
    date: NaiveDate,
    home: &CurrencyCode,
    rates: &BTreeMap<(CurrencyCode, NaiveDate), Decimal>,
) -> Result<Option<Decimal>, DomainError> {
    if amount.currency() == home {
        return Ok(Some(amount.amount()));
    }
    let key = (amount.currency().clone(), date);
    let Some(rate) = rates.get(&key).copied().filter(|r| *r > Decimal::ZERO) else {
        return Ok(None);
    };
    round_converted(amount.amount(), rate).map(Some)
}

fn round_converted(amount: Decimal, rate: Decimal) -> Result<Decimal, DomainError> {
    let scaled = amount
        .checked_mul(rate)
        .ok_or(DomainError::ArithmeticOverflow {
            operation: "budget FX conversion",
        })?;
    let mut rounded = scaled.round_dp_with_strategy(2, RoundingStrategy::MidpointNearestEven);
    rounded.rescale(2);
    Ok(rounded)
}

fn non_negative(amount: Decimal, currency: &CurrencyCode) -> Result<NonNegativeMoney, DomainError> {
    NonNegativeMoney::new(normalize_min_2dp(amount), currency.clone())
}

fn normalize_min_2dp(value: Decimal) -> Decimal {
    let mut normalized = value.normalize();
    if normalized.scale() < 2 {
        normalized.rescale(2);
    }
    normalized
}

fn checked_add(a: Decimal, b: Decimal) -> Result<Decimal, DomainError> {
    a.checked_add(b).ok_or(DomainError::ArithmeticOverflow {
        operation: "budget arithmetic addition",
    })
}

fn checked_sub(a: Decimal, b: Decimal) -> Result<Decimal, DomainError> {
    a.checked_sub(b).ok_or(DomainError::ArithmeticOverflow {
        operation: "budget arithmetic subtraction",
    })
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use rust_decimal_macros::dec;

    use super::*;
    use crate::{
        budget::{BudgetEnvelopeParams, MonthlyBudgetParams, value_objects::BudgetStatus},
        recurring::{
            PaymentFrequency, RawDueDay, RawFrequencyConfig, RecurringKind, RecurringName,
            RecurringPaymentParams, Schedule,
        },
        shared_kernel::{
            AccountId, BudgetEnvelopeId, BudgetId, FamilyId, MemberId, RecurringPaymentId,
            YearMonth,
        },
    };

    fn cur(code: &str) -> CurrencyCode {
        CurrencyCode::try_new(code).unwrap()
    }

    fn make_budget(
        family_id: FamilyId,
        income: Decimal,
        envelopes: Vec<BudgetEnvelope>,
    ) -> MonthlyBudget {
        let now = chrono::Utc.with_ymd_and_hms(2027, 1, 3, 9, 0, 0).unwrap();
        MonthlyBudget::reconstitute(MonthlyBudgetParams {
            id: BudgetId::new_v4(),
            family_id,
            year_month: YearMonth::from_ym(2027, 1).unwrap(),
            total_income_expected: NonNegativeMoney::new(income, cur("MDL")).unwrap(),
            status: BudgetStatus::Draft,
            envelopes,
            created_at: now,
            created_by: MemberId::new_v4(),
            approved_at: None,
            approved_by: None,
        })
    }

    fn env(
        cat: CategoryId,
        kind: EnvelopeKind,
        limit: Decimal,
        order: i16,
        threshold: i16,
    ) -> BudgetEnvelope {
        BudgetEnvelope::reconstitute(BudgetEnvelopeParams {
            id: BudgetEnvelopeId::new_v4(),
            category_id: cat,
            kind,
            limit_amount: NonNegativeMoney::new(limit, cur("MDL")).unwrap(),
            order_index: order,
            alert_threshold_percent: threshold,
        })
    }

    fn make_recurring(
        family_id: FamilyId,
        cat: CategoryId,
        freq: PaymentFrequency,
        amount: Decimal,
        currency: &str,
        linked_loan_id: Option<LoanId>,
        is_active: bool,
    ) -> RecurringPayment {
        let now = chrono::Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap();
        let cfg = match freq {
            PaymentFrequency::Monthly => Some(RawFrequencyConfig {
                due_day: Some(RawDueDay::Number(5)),
                anchor_month: None,
            }),
            PaymentFrequency::Quarterly => Some(RawFrequencyConfig {
                due_day: Some(RawDueDay::Number(5)),
                anchor_month: Some(1),
            }),
            PaymentFrequency::Annual => Some(RawFrequencyConfig {
                due_day: Some(RawDueDay::Number(5)),
                anchor_month: Some(3),
            }),
            PaymentFrequency::Irregular => None,
        };
        RecurringPayment::reconstitute(RecurringPaymentParams {
            id: RecurringPaymentId::new_v4(),
            family_id,
            name: RecurringName::try_new("Item").unwrap(),
            kind: if linked_loan_id.is_some() {
                RecurringKind::Insurance
            } else {
                RecurringKind::Utility
            },
            amount: PositiveMoney::new(amount, cur(currency)).unwrap(),
            is_variable_amount: false,
            schedule: Schedule::try_new(freq, cfg).unwrap(),
            payment_account_id: AccountId::new_v4(),
            category_id: cat,
            linked_loan_id,
            next_due_date: (freq != PaymentFrequency::Irregular)
                .then_some(NaiveDate::from_ymd_opt(2027, 1, 5).unwrap()),
            is_active,
            notes: None,
            created_at: now,
            deleted_at: None,
        })
    }

    #[test]
    fn alert_threshold_handles_zero_and_exact_percent_boundaries() {
        let fid = FamilyId::new_v4();
        let cat_dining = CategoryId::new_v4();
        let cat_zero = CategoryId::new_v4();
        let budget = make_budget(
            fid,
            dec!(10000.00),
            vec![
                env(
                    cat_dining,
                    EnvelopeKind::Discretionary,
                    dec!(1000.00),
                    0,
                    90,
                ),
                env(cat_zero, EnvelopeKind::Discretionary, dec!(0.00), 1, 80),
            ],
        );
        let names = HashMap::from([
            (cat_dining, "Dining".to_owned()),
            (cat_zero, "Transport".to_owned()),
        ]);
        let entries = vec![
            MonthlySpendingEntry {
                kind: SpendingEntryKind::Expense,
                category_id: Some(cat_dining),
                amount: PositiveMoney::new(dec!(899.99), cur("MDL")).unwrap(),
                occurred_date: NaiveDate::from_ymd_opt(2027, 1, 5).unwrap(),
            },
            MonthlySpendingEntry {
                kind: SpendingEntryKind::Expense,
                category_id: Some(cat_zero),
                amount: PositiveMoney::new(dec!(0.01), cur("MDL")).unwrap(),
                occurred_date: NaiveDate::from_ymd_opt(2027, 1, 5).unwrap(),
            },
        ];

        let eval = evaluate_budget(&BudgetEvaluationInput {
            budget: &budget,
            category_names: &names,
            recurring_payments: &[],
            loans: &[],
            linked_obligations: &HashMap::new(),
            spending_entries: &entries,
            read_day_rates: &BTreeMap::new(),
            dated_rates: &BTreeMap::new(),
        })
        .unwrap();

        assert!(!eval.envelopes[0].alert_reached);
        assert_eq!(eval.envelopes[0].remaining.amount(), dec!(100.01));
        assert!(eval.envelopes[1].alert_reached);
        assert_eq!(eval.envelopes[1].remaining.amount(), dec!(-0.01));
    }

    #[test]
    fn un_enveloped_expenses_do_not_pollute_total_spent_or_missing_pairs() {
        let fid = FamilyId::new_v4();
        let env_cat = CategoryId::new_v4();
        let other_cat = CategoryId::new_v4();
        let budget = make_budget(
            fid,
            dec!(5000.00),
            vec![env(
                env_cat,
                EnvelopeKind::Discretionary,
                dec!(1000.00),
                0,
                80,
            )],
        );
        let names = HashMap::from([(env_cat, "Groceries".to_owned())]);
        let entries = vec![MonthlySpendingEntry {
            kind: SpendingEntryKind::Expense,
            category_id: Some(other_cat),
            amount: PositiveMoney::new(dec!(50.00), cur("USD")).unwrap(),
            occurred_date: NaiveDate::from_ymd_opt(2027, 1, 5).unwrap(),
        }];

        let eval = evaluate_budget(&BudgetEvaluationInput {
            budget: &budget,
            category_names: &names,
            recurring_payments: &[],
            loans: &[],
            linked_obligations: &HashMap::new(),
            spending_entries: &entries,
            read_day_rates: &BTreeMap::new(),
            dated_rates: &BTreeMap::new(),
        })
        .unwrap();

        assert_eq!(eval.total_spent.amount(), dec!(0.00));
        assert!(!eval.spent_incomplete);
        assert!(eval.missing_pairs.is_empty());
    }

    #[test]
    fn tds_uses_half_even_rounding_and_counts_paused_loans_and_reports_missing_rates() {
        let fid = FamilyId::new_v4();
        let loan_paused = LoanId::new_v4();
        let loan_paid_off = LoanId::new_v4();
        let cat = CategoryId::new_v4();
        let budget = make_budget(
            fid,
            dec!(25000.00),
            vec![env(cat, EnvelopeKind::Discretionary, dec!(4000.00), 0, 80)],
        );
        let loans = vec![
            BudgetLoanCommitment {
                loan_id: loan_paused,
                family_id: fid,
                status: LoanStatus::Paused,
                is_deleted: false,
                monthly_payment: PositiveMoney::new(dec!(200.00), cur("EUR")).unwrap(),
            },
            BudgetLoanCommitment {
                loan_id: loan_paid_off,
                family_id: fid,
                status: LoanStatus::PaidOff,
                is_deleted: false,
                monthly_payment: PositiveMoney::new(dec!(1500.00), cur("MDL")).unwrap(),
            },
        ];
        let obligations = HashMap::from([(
            loan_paused,
            NonNegativeMoney::new(dec!(10.00), cur("EUR")).unwrap(),
        )]);
        let recurring = vec![
            make_recurring(
                fid,
                cat,
                PaymentFrequency::Monthly,
                dec!(100.00),
                "MDL",
                None,
                true,
            ),
            make_recurring(
                fid,
                cat,
                PaymentFrequency::Annual,
                dec!(120.00),
                "EUR",
                Some(loan_paused),
                true,
            ),
        ];
        let rates = BTreeMap::from([(cur("EUR"), dec!(19.40))]);

        let tds = compute_true_disposable_surplus(&TdsInput {
            budget: &budget,
            recurring_payments: &recurring,
            loans: &loans,
            linked_obligations: &obligations,
            read_day_rates: &rates,
        })
        .unwrap();

        // 25000.00 - 100.00 - 4000.00 - (210.00 * 19.40 = 4074.00) = 16826.00
        assert_eq!(tds.amount.unwrap().amount(), dec!(16826.00));
        assert!(tds.missing_pairs.is_empty());

        let missing_tds = compute_true_disposable_surplus(&TdsInput {
            budget: &budget,
            recurring_payments: &recurring,
            loans: &loans,
            linked_obligations: &obligations,
            read_day_rates: &BTreeMap::new(),
        })
        .unwrap();

        assert!(missing_tds.amount.is_none());
        assert_eq!(missing_tds.missing_pairs, vec!["EUR/MDL".to_owned()]);
    }
}
