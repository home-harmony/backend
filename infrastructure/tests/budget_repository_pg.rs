//! Layer 2a PostgreSQL 16 integration tests for [`DsqlBudgetRepository`].
//!
//! Run with Docker active:
//! `cargo test -p infrastructure --test budget_repository_pg -- --ignored`

use std::collections::HashMap;

use anyhow::{Context, Result};
use chrono::{SubsecRound, Utc};
use sqlx::{PgPool, postgres::PgPoolOptions, types::Decimal};
use testcontainers_modules::{
    postgres::Postgres,
    testcontainers::{ContainerAsync, ImageExt, runners::AsyncRunner},
};

use domain::{
    budget::{
        BudgetError, BudgetRepository, BudgetStatus, CreateDraftOutcome, EnvelopeInput,
        EnvelopeKind, SeedDraftInput, seed_draft,
    },
    errors::DomainError,
    family::{Family, FamilyName, FamilyRepository, MemberDisplayName},
    ledger::CategoryKind,
    shared_kernel::{
        CategoryId, CurrencyCode, FamilyActor, NonNegativeMoney, Role, SignedMoney, UserId,
        YearMonth,
    },
};
use infrastructure::{
    db::{
        migrations::run_postgres_migrations,
        seed::{SYSTEM_CATEGORIES, seed_system_categories},
    },
    repositories::{DsqlBudgetRepository, DsqlCategoryRepository, DsqlFamilyRepository},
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
