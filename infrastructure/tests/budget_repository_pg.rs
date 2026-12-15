//! Layer 2a PostgreSQL 16 integration tests for [`DsqlBudgetRepository`].
//!
//! Run with Docker active:
//! `cargo test -p infrastructure --test budget_repository_pg -- --ignored`

use std::collections::HashMap;

use anyhow::{Context, Result};
use chrono::{NaiveDate, SubsecRound, TimeZone, Utc};
use sqlx::{PgPool, postgres::PgPoolOptions, types::Decimal};
use testcontainers_modules::{
    postgres::Postgres,
    testcontainers::{ContainerAsync, ImageExt, runners::AsyncRunner},
};
use uuid::Uuid;

use domain::{
    accounts::{
        AccountKind, AccountName, PaymentAccount, PaymentAccountRepository, RegisterAccountParams,
    },
    budget::{
        BudgetError, BudgetLoanReader, BudgetRepository, BudgetStatus, CreateDraftOutcome,
        EnvelopeInput, EnvelopeKind, MonthlySpendingReader, SeedDraftInput, SpendingEntryKind,
        seed_draft,
    },
    debt::{
        AnnualInterestRate, Loan, LoanKindRepository, LoanName, LoanRepository, LoanStatus,
        RegisterLoanParams, SurplusReader, SurplusSource,
    },
    errors::DomainError,
    family::{Family, FamilyName, FamilyRepository, MemberDisplayName},
    fx::{ExchangeRate, ExchangeRateRepository, RateProvider},
    ledger::CategoryKind,
    recurring::{
        PaymentFrequency, RawDueDay, RawFrequencyConfig, RecurringKind, RecurringName,
        RecurringPayment, RecurringPaymentParams, RecurringPaymentRepository, Schedule,
    },
    shared_kernel::{
        CategoryId, CurrencyCode, FamilyActor, FamilyId, NonNegativeMoney, PositiveMoney, Role,
        SignedMoney, TransactionId, UserId, YearMonth,
    },
};
use infrastructure::{
    db::{
        migrations::run_postgres_migrations,
        seed::{SYSTEM_CATEGORIES, seed_system_categories, seed_system_loan_kinds},
    },
    repositories::{
        DsqlBudgetLoanReader, DsqlBudgetRepository, DsqlCategoryRepository,
        DsqlExchangeRateRepository, DsqlFamilyRepository, DsqlLoanKindRepository,
        DsqlLoanRepository, DsqlMonthlySpendingReader, DsqlPaymentAccountRepository,
        DsqlRecurringPaymentRepository, DsqlSurplusReader,
    },
};

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn budget_repository_round_trips_create_idempotency_envelope_replace_and_approve()
-> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let repo = DsqlBudgetRepository::new(pool.clone());
    let cat_repo = DsqlCategoryRepository::new(pool.clone());
    let now = Utc::now().trunc_subsecs(6);

    let (f1, owner1) = seed_family(&pool, "Budget One", now).await?;
    let (f2, _) = seed_family(&pool, "Budget Two", now).await?;
    let ym = YearMonth::from_ym(2027, 1)?;
    let mdl = CurrencyCode::try_new("MDL")?;

    let (draft, _) = seed_draft(&SeedDraftInput {
        family_id: f1,
        actor: owner1,
        year_month: ym,
        home_currency: &mdl,
        recurring_payments: &[],
        category_names: &HashMap::new(),
        rates: &Default::default(),
        previous_budget: None,
        now,
    })?;

    // First create inserts; second call is idempotent and returns Existing.
    let first = repo.create_if_absent(&draft).await?;
    assert!(matches!(first, CreateDraftOutcome::Created(ref b) if b.id() == draft.id()));
    let second = repo.create_if_absent(&draft).await?;
    assert!(matches!(second, CreateDraftOutcome::Existing(ref b) if b.id() == draft.id()));

    // Tenant isolation: f2 sees nothing.
    assert!(repo.find_by_month(f2, ym).await?.is_none());

    // Replace envelopes in draft.
    let expense_cat = SYSTEM_CATEGORIES
        .iter()
        .find(|c| c.kind == CategoryKind::Expense)
        .context("system expense category")?;
    let cat_id = CategoryId::from_uuid_unchecked(expense_cat.id);
    let categories: HashMap<CategoryId, _> =
        domain::ledger::CategoryRepository::list_for_family(&cat_repo, f1, None, true)
            .await?
            .into_iter()
            .map(|c| (c.id(), c))
            .collect();

    let updated = repo
        .update_budget(f1, ym, |budget| {
            budget.replace_envelopes(
                owner1,
                SignedMoney::new(Decimal::new(2_500_000, 2), mdl.clone()),
                vec![EnvelopeInput {
                    kind: EnvelopeKind::Discretionary,
                    category_id: cat_id,
                    limit_amount: SignedMoney::new(Decimal::new(300_000, 2), mdl.clone()),
                    order_index: 0,
                    alert_threshold_percent: Some(75),
                }],
                &categories,
            )?;
            Ok(Vec::new())
        })
        .await?;
    assert_eq!(
        updated.value.total_income_expected(),
        &NonNegativeMoney::new(Decimal::new(2_500_000, 2), mdl.clone())?
    );
    assert_eq!(updated.value.envelopes().len(), 1);
    assert_eq!(updated.value.envelopes()[0].alert_threshold_percent(), 75);

    // Approve transitions draft -> active; subsequent edit fails with BudgetAlreadyActive.
    let approved = repo
        .update_budget(f1, ym, |budget| budget.approve_at(owner1, now))
        .await?;
    assert_eq!(approved.value.status(), BudgetStatus::Active);
    assert_eq!(approved.value.approved_by(), Some(owner1.member_id()));
    assert_eq!(approved.events.len(), 1);

    let err = repo
        .update_budget(f1, ym, |budget| {
            budget.replace_envelopes(
                owner1,
                SignedMoney::new(Decimal::ZERO, mdl.clone()),
                vec![],
                &categories,
            )?;
            Ok(Vec::new())
        })
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        DomainError::Budget(BudgetError::BudgetAlreadyActive { .. })
    ));

    // Reload verifies envelopes survived approval intact.
    let reloaded = repo.find_by_month(f1, ym).await?.context("budget exists")?;
    assert_eq!(reloaded.status(), BudgetStatus::Active);
    assert_eq!(reloaded.envelopes().len(), 1);
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn budget_readers_enforce_month_bounds_reversals_loan_status_and_tds() -> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    seed_system_loan_kinds(&pool).await?;

    let t0 = Utc.with_ymd_and_hms(2027, 1, 3, 9, 0, 0).unwrap();
    let (f1, owner1) = seed_family(&pool, "Read One", t0).await?;
    let (f2, owner2) = seed_family(&pool, "Read Two", t0).await?;
    let mdl = CurrencyCode::try_new("MDL")?;
    let eur = CurrencyCode::try_new("EUR")?;
    let usd = CurrencyCode::try_new("USD")?;

    let acct_repo = DsqlPaymentAccountRepository::new(pool.clone());
    let (acct1, _) = PaymentAccount::register_at(
        RegisterAccountParams {
            family_id: f1,
            actor: owner1,
            owner_member_id: owner1.member_id(),
            name: AccountName::try_new("Card MDL")?,
            kind: AccountKind::CreditCard,
            currency: mdl.clone(),
            opening_balance: SignedMoney::new(Decimal::new(50_000, 2), mdl.clone()),
            credit_limit: None,
            last_four: None,
            bank_name: None,
            color: None,
            included_in_budget: true,
        },
        t0,
    )?;
    acct_repo.insert_new(&acct1).await?;

    let expense_cat = SYSTEM_CATEGORIES
        .iter()
        .find(|c| c.kind == CategoryKind::Expense)
        .context("system expense category")?;
    let cat_id = CategoryId::from_uuid_unchecked(expense_cat.id);

    // Insert monthly spending rows covering:
    // - in-month expense (included)
    // - in-month loan_payment (included)
    // - reversed in-month expense + its reversal (both excluded)
    // - soft-deleted in-month expense (excluded)
    // - 2026-12-31T23:59:59Z & 2027-02-01T00:00:00Z (excluded)
    let jan_expense_id = TransactionId::now_v7().into_inner();
    let reversed_id = TransactionId::now_v7().into_inner();
    let reversal_id = TransactionId::now_v7().into_inner();
    insert_raw_tx(
        &pool,
        jan_expense_id,
        f1,
        owner1.member_id(),
        "expense",
        Decimal::new(12000, 2),
        "MDL",
        Some(cat_id),
        None,
        Utc.with_ymd_and_hms(2027, 1, 5, 12, 0, 0).unwrap(),
        None,
    )
    .await?;
    insert_raw_tx(
        &pool,
        TransactionId::now_v7().into_inner(),
        f1,
        owner1.member_id(),
        "loan_payment",
        Decimal::new(20000, 2),
        "EUR",
        None,
        None,
        Utc.with_ymd_and_hms(2027, 1, 6, 12, 0, 0).unwrap(),
        None,
    )
    .await?;
    insert_raw_tx(
        &pool,
        reversed_id,
        f1,
        owner1.member_id(),
        "expense",
        Decimal::new(30000, 2),
        "MDL",
        Some(cat_id),
        None,
        Utc.with_ymd_and_hms(2027, 1, 7, 12, 0, 0).unwrap(),
        None,
    )
    .await?;
    insert_raw_tx(
        &pool,
        reversal_id,
        f1,
        owner1.member_id(),
        "reversal",
        Decimal::new(30000, 2),
        "MDL",
        None,
        Some(reversed_id),
        Utc.with_ymd_and_hms(2027, 1, 8, 12, 0, 0).unwrap(),
        None,
    )
    .await?;
    insert_raw_tx(
        &pool,
        TransactionId::now_v7().into_inner(),
        f1,
        owner1.member_id(),
        "expense",
        Decimal::new(9900, 2),
        "MDL",
        Some(cat_id),
        None,
        Utc.with_ymd_and_hms(2027, 1, 9, 12, 0, 0).unwrap(),
        Some(t0),
    )
    .await?;
    insert_raw_tx(
        &pool,
        TransactionId::now_v7().into_inner(),
        f1,
        owner1.member_id(),
        "expense",
        Decimal::new(40000, 2),
        "MDL",
        Some(cat_id),
        None,
        Utc.with_ymd_and_hms(2026, 12, 31, 23, 59, 59).unwrap(),
        None,
    )
    .await?;
    insert_raw_tx(
        &pool,
        TransactionId::now_v7().into_inner(),
        f1,
        owner1.member_id(),
        "expense",
        Decimal::new(25000, 2),
        "MDL",
        Some(cat_id),
        None,
        Utc.with_ymd_and_hms(2027, 2, 1, 0, 0, 0).unwrap(),
        None,
    )
    .await?;
    insert_raw_tx(
        &pool,
        TransactionId::now_v7().into_inner(),
        f2,
        owner2.member_id(),
        "expense",
        Decimal::new(50000, 2),
        "MDL",
        Some(cat_id),
        None,
        Utc.with_ymd_and_hms(2027, 1, 10, 12, 0, 0).unwrap(),
        None,
    )
    .await?;

    let spending_reader = DsqlMonthlySpendingReader::new(pool.clone());
    let jan_entries = spending_reader
        .list_monthly_spending(f1, YearMonth::from_ym(2027, 1)?)
        .await?;
    assert_eq!(jan_entries.len(), 2);
    assert!(jan_entries.iter().any(
        |e| e.kind == SpendingEntryKind::Expense && e.amount.amount() == Decimal::new(12000, 2)
    ));
    assert!(
        jan_entries
            .iter()
            .any(|e| e.kind == SpendingEntryKind::LoanPayment
                && e.amount.amount() == Decimal::new(20000, 2))
    );

    // Seed loans: L1 active (EUR), L2 paused (MDL), L3 paid_off (excluded), L4 deleted (excluded).
    let kind_repo = DsqlLoanKindRepository::new(pool.clone());
    let personal_kind = kind_repo
        .list_for_family(f1, false)
        .await?
        .into_iter()
        .find(|k| k.code() == "personal_loan")
        .context("personal_loan kind")?;
    let loan_repo = DsqlLoanRepository::new(pool.clone());
    let make_loan =
        |fid: FamilyId, actor: FamilyActor, name: &str, curr: CurrencyCode, pmt: i64| {
            Loan::register_at(
                RegisterLoanParams {
                    family_id: fid,
                    actor,
                    name: LoanName::try_new(name).unwrap(),
                    lender: None,
                    principal: PositiveMoney::new(Decimal::new(100_000, 2), curr.clone()).unwrap(),
                    current_balance: Some(
                        PositiveMoney::new(Decimal::new(100_000, 2), curr.clone()).unwrap(),
                    ),
                    annual_interest_rate: AnnualInterestRate::from_percent_str("12").unwrap(),
                    monthly_payment: PositiveMoney::new(Decimal::new(pmt, 2), curr).unwrap(),
                    next_payment_date: NaiveDate::from_ymd_opt(2027, 2, 15).unwrap(),
                    payment_due_day: Some(15),
                    opened_date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap(),
                    expected_payoff_date: None,
                },
                &personal_kind,
                t0,
            )
        };
    let (l1, _) = make_loan(f1, owner1, "L1", eur.clone(), 20_000)?;
    let (mut l2, _) = make_loan(f1, owner1, "L2", mdl.clone(), 400_000)?;
    l2.update_at(
        domain::debt::UpdateLoanParams {
            actor: owner1,
            name: l2.name().clone(),
            lender: None,
            annual_interest_rate: l2.annual_interest_rate(),
            monthly_payment: l2.monthly_payment().clone(),
            next_payment_date: l2.next_payment_date(),
            payment_due_day: Some(l2.payment_due_day()),
            expected_payoff_date: None,
            status: LoanStatus::Paused,
            current_balance: None,
        },
        &personal_kind,
        t0,
    )?;
    let (mut l3_del, _) = make_loan(f1, owner1, "L3 del", mdl.clone(), 70_000)?;
    l3_del.soft_delete_at(owner1, t0)?;
    let (l_other, _) = make_loan(f2, owner2, "Other", mdl.clone(), 90_000)?;
    for l in [&l1, &l2, &l3_del, &l_other] {
        loan_repo.insert_new(l).await?;
    }

    let loan_reader = DsqlBudgetLoanReader::new(pool.clone());
    let budget_loans = loan_reader.list_loans_for_budget(f1).await?;
    assert_eq!(budget_loans.len(), 2);

    // Seed rate + recurring + draft budget and verify DsqlSurplusReader.
    DsqlExchangeRateRepository::new(pool.clone())
        .store_all(&[ExchangeRate::new(
            RateProvider::Bnm,
            mdl.clone(),
            eur.clone(),
            Decimal::new(1940, 2),
            NaiveDate::from_ymd_opt(2027, 1, 2).unwrap(),
        )?])
        .await?;
    let recurring_repo = DsqlRecurringPaymentRepository::new(pool.clone());
    let unlinked = RecurringPayment::reconstitute(RecurringPaymentParams {
        id: domain::shared_kernel::RecurringPaymentId::new_v4(),
        family_id: f1,
        name: RecurringName::try_new("Rent")?,
        kind: RecurringKind::Rent,
        amount: PositiveMoney::new(Decimal::new(100_000, 2), mdl.clone())?,
        is_variable_amount: false,
        schedule: Schedule::try_new(
            PaymentFrequency::Monthly,
            Some(RawFrequencyConfig {
                due_day: Some(RawDueDay::Number(5)),
                anchor_month: None,
            }),
        )?,
        payment_account_id: acct1.id(),
        category_id: cat_id,
        linked_loan_id: None,
        next_due_date: Some(NaiveDate::from_ymd_opt(2027, 1, 5).unwrap()),
        is_active: true,
        notes: None,
        created_at: t0,
        deleted_at: None,
    });
    recurring_repo.insert_new(&unlinked).await?;

    let surplus_reader = DsqlSurplusReader::new(pool.clone());
    let read_day = NaiveDate::from_ymd_opt(2027, 1, 8).unwrap();
    // No budget yet -> None.
    assert!(
        surplus_reader
            .current_month_surplus(f1, read_day)
            .await?
            .is_none()
    );

    let budget_repo = DsqlBudgetRepository::new(pool.clone());
    let (draft, _) = seed_draft(&SeedDraftInput {
        family_id: f1,
        actor: owner1,
        year_month: YearMonth::from_ym(2027, 1)?,
        home_currency: &mdl,
        recurring_payments: &[unlinked],
        category_names: &HashMap::from([(cat_id, "Expense".to_owned())]),
        rates: &Default::default(),
        previous_budget: None,
        now: t0,
    })?;
    budget_repo.create_if_absent(&draft).await?;
    budget_repo
        .update_budget(f1, YearMonth::from_ym(2027, 1)?, |b| {
            let categories = HashMap::from([(
                cat_id,
                domain::ledger::Category::reconstitute(domain::ledger::CategoryParams {
                    id: cat_id,
                    family_id: None,
                    name: domain::ledger::CategoryName::try_new("Expense")?,
                    kind: CategoryKind::Expense,
                    icon: None,
                    color: None,
                    deleted_at: None,
                }),
            )]);
            b.replace_envelopes(
                owner1,
                SignedMoney::new(Decimal::new(1_500_000, 2), mdl.clone()),
                vec![EnvelopeInput {
                    kind: EnvelopeKind::Discretionary,
                    category_id: cat_id,
                    limit_amount: SignedMoney::new(Decimal::new(100_000, 2), mdl.clone()),
                    order_index: 0,
                    alert_threshold_percent: Some(80),
                }],
                &categories,
            )?;
            Ok(Vec::new())
        })
        .await?;

    let view = surplus_reader
        .current_month_surplus(f1, read_day)
        .await?
        .context("draft surplus present")?;
    assert_eq!(view.source, SurplusSource::BudgetDraft);
    // 15000 - 1000 (unlinked) - 1000 (disc) - (200 * 19.40 + 4000) = 5120.00 MDL
    assert_eq!(
        view.amount,
        Some(SignedMoney::new(Decimal::new(512_000, 2), mdl.clone()))
    );

    // Add USD unlinked recurring without rate -> amount None, missing_pairs ["USD/MDL"].
    let missing_usd = RecurringPayment::reconstitute(RecurringPaymentParams {
        id: domain::shared_kernel::RecurringPaymentId::new_v4(),
        family_id: f1,
        name: RecurringName::try_new("Course")?,
        kind: RecurringKind::Subscription,
        amount: PositiveMoney::new(Decimal::new(3000, 2), usd)?,
        is_variable_amount: false,
        schedule: Schedule::try_new(
            PaymentFrequency::Monthly,
            Some(RawFrequencyConfig {
                due_day: Some(RawDueDay::Number(5)),
                anchor_month: None,
            }),
        )?,
        payment_account_id: acct1.id(),
        category_id: cat_id,
        linked_loan_id: None,
        next_due_date: Some(NaiveDate::from_ymd_opt(2027, 1, 5).unwrap()),
        is_active: true,
        notes: None,
        created_at: t0,
        deleted_at: None,
    });
    recurring_repo.insert_new(&missing_usd).await?;
    let missing_view = surplus_reader
        .current_month_surplus(f1, read_day)
        .await?
        .context("surplus view present even with missing rate")?;
    assert!(missing_view.amount.is_none());
    assert_eq!(missing_view.missing_pairs, vec!["USD/MDL".to_owned()]);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn insert_raw_tx(
    pool: &PgPool,
    id: Uuid,
    family_id: FamilyId,
    recorded_by: domain::shared_kernel::MemberId,
    kind: &str,
    amount_value: Decimal,
    amount_currency: &str,
    category_id: Option<CategoryId>,
    amendment_of_id: Option<Uuid>,
    occurred_at: chrono::DateTime<Utc>,
    deleted_at: Option<chrono::DateTime<Utc>>,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO ledger_transactions \
            (id, family_id, recorded_by, kind, amount_value, amount_currency, \
             category_id, amendment_of_id, occurred_at, idempotency_key, deleted_at) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
    )
    .bind(id)
    .bind(family_id.into_inner())
    .bind(recorded_by.into_inner())
    .bind(kind)
    .bind(amount_value)
    .bind(amount_currency)
    .bind(category_id.map(CategoryId::into_inner))
    .bind(amendment_of_id)
    .bind(occurred_at)
    .bind(Uuid::new_v4())
    .bind(deleted_at)
    .execute(pool)
    .await?;
    Ok(())
}

async fn start_migrated_postgres() -> Result<(ContainerAsync<Postgres>, PgPool)> {
    let container = Postgres::default().with_tag("16-alpine").start().await?;
    let host = container.get_host().await?;
    let port = container.get_host_port_ipv4(5432).await?;
    let url = format!("postgres://postgres:postgres@{host}:{port}/postgres");
    let pool = PgPoolOptions::new()
        .max_connections(6)
        .connect(&url)
        .await?;
    run_postgres_migrations(&pool).await?;
    seed_system_categories(&pool).await?;
    Ok((container, pool))
}

async fn seed_family(
    pool: &PgPool,
    name: &str,
    now: chrono::DateTime<Utc>,
) -> Result<(domain::shared_kernel::FamilyId, FamilyActor)> {
    let (family, _) = Family::create_at(
        FamilyName::try_new(name)?,
        CurrencyCode::try_new("MDL")?,
        UserId::new_v4(),
        MemberDisplayName::try_new("Owner")?,
        now,
    )?;
    let owner = FamilyActor::new(family.members()[0].id(), Role::Owner, &[]);
    let family_id = family.id();
    DsqlFamilyRepository::new(pool.clone())
        .insert_new(&family)
        .await?;
    Ok((family_id, owner))
}
