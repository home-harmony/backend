//! Layer 2a PostgreSQL 16 integration tests for [`DsqlLoanRepository`].
//!
//! Run with Docker active:
//! `cargo test -p infrastructure --test loan_repository_pg -- --ignored`

use std::sync::Arc;

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, NaiveDate, SubsecRound, Utc};
use sqlx::{PgPool, postgres::PgPoolOptions, types::Decimal};
use testcontainers_modules::{
    postgres::Postgres,
    testcontainers::{ContainerAsync, ImageExt, runners::AsyncRunner},
};

use domain::{
    debt::{
        AnnualInterestRate, LenderName, Loan, LoanKind, LoanKindName, LoanKindRepository, LoanName,
        LoanRepository, LoanStatus, RegisterLoanParams, UpdateLoanParams,
    },
    errors::DomainError,
    family::{Family, FamilyName, FamilyRepository, MemberDisplayName},
    shared_kernel::{
        CurrencyCode, FamilyActor, FamilyId, LoanId, LoanKindId, NonNegativeMoney, PositiveMoney,
        Role, UserId,
    },
};
use infrastructure::{
    db::{
        migrations::run_postgres_migrations,
        seed::{SYSTEM_LOAN_KINDS, seed_system_loan_kinds},
    },
    repositories::{DsqlFamilyRepository, DsqlLoanKindRepository, DsqlLoanRepository},
};

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn round_trip_insert_find_and_list_enforces_tenant_isolation_and_deleted_filtering()
-> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let (fam_repo, kind_repo, loan_repo) = repos(&pool);
    let (f1, owner1) = seed_family(&fam_repo, "Family One").await?;
    let (f2, _owner2) = seed_family(&fam_repo, "Family Two").await?;
    let sys = system_mortgage(&kind_repo, f1).await?;

    let active = insert_sample_loan(&loan_repo, f1, owner1, &sys, "Car Loan", 0).await?;
    let deleted = insert_sample_loan(&loan_repo, f1, owner1, &sys, "Old Loan", 5).await?;
    soft_delete_loan(&loan_repo, f1, deleted.id(), owner1).await?;

    let loaded = loan_repo.find_by_id(f1, active.id()).await?;
    let pair = loaded.context("active loan must load with kind name")?;
    assert_eq!(pair.loan, active);
    assert_eq!(pair.loan_kind_name.as_str(), "Mortgage");
    assert!(loan_repo.find_by_id(f2, active.id()).await?.is_none());

    let f1_active = loan_repo.list_for_family(f1, false).await?;
    assert_eq!(f1_active.len(), 1);
    assert_eq!(f1_active[0].loan.id(), active.id());
    assert_eq!(loan_repo.list_for_family(f1, true).await?.len(), 2);
    assert!(loan_repo.list_for_family(f2, false).await?.is_empty());
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn atomic_update_persists_mutable_fields_and_preserves_immutable_fields() -> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let (fam_repo, kind_repo, loan_repo) = repos(&pool);
    let (fid, owner) = seed_family(&fam_repo, "Update Family").await?;
    let sys = system_mortgage(&kind_repo, fid).await?;
    let custom = seed_custom_kind(&kind_repo, fid, owner, "Prima Casa").await?;
    let loan = insert_sample_loan(&loan_repo, fid, owner, &sys, "Original", 0).await?;

    apply_sample_update(&loan_repo, fid, loan.id(), owner, &custom).await?;
    let rollback = loan_repo
        .update(fid, loan.id(), |_| {
            Err::<((), _), DomainError>(DomainError::InvariantViolation {
                message: "abort".to_owned(),
            })
        })
        .await;
    assert!(matches!(
        rollback,
        Err(DomainError::InvariantViolation { .. })
    ));

    let reloaded = loan_repo
        .find_by_id(fid, loan.id())
        .await?
        .context("updated loan must reload")?;
    assert_eq!(reloaded.loan.name().as_str(), "Refinanced");
    assert_eq!(reloaded.loan_kind_name.as_str(), "Prima Casa");
    assert_eq!(reloaded.loan.status(), LoanStatus::Paused);
    assert_eq!(reloaded.loan.principal(), loan.principal());
    assert_eq!(reloaded.loan.opened_at(), loan.opened_at());
    assert_eq!(reloaded.loan.current_balance(), loan.current_balance());
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn concurrent_update_and_soft_delete_serialize_cleanly_under_occ() -> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let (fam_repo, kind_repo, loan_repo) = repos(&pool);
    let (fid, owner) = seed_family(&fam_repo, "OCC Family").await?;
    let sys = system_mortgage(&kind_repo, fid).await?;
    let loan = insert_sample_loan(&loan_repo, fid, owner, &sys, "Contended", 0).await?;

    let repo_a = Arc::new(loan_repo.clone());
    let repo_b = Arc::new(loan_repo);
    let sys_a = sys.clone();
    let id = loan.id();

    let (res_a, res_b) = tokio::join!(
        tokio::spawn(async move { apply_sample_update(&repo_a, fid, id, owner, &sys_a).await }),
        tokio::spawn(async move { soft_delete_loan(&repo_b, fid, id, owner).await }),
    );
    let outcomes = [res_a?, res_b?];
    let ok_count = outcomes.iter().filter(|r| r.is_ok()).count();
    let del_count = outcomes
        .iter()
        .filter(|r| matches!(r, Err(DomainError::LoanDeleted { .. })))
        .count();
    assert!(ok_count == 2 || (ok_count == 1 && del_count == 1));

    let final_state = repo_reloaded(&pool, fid, id).await?;
    assert!(final_state.loan.is_deleted());
    Ok(())
}

fn repos(
    pool: &PgPool,
) -> (
    DsqlFamilyRepository,
    DsqlLoanKindRepository,
    DsqlLoanRepository,
) {
    (
        DsqlFamilyRepository::new(pool.clone()),
        DsqlLoanKindRepository::new(pool.clone()),
        DsqlLoanRepository::new(pool.clone()),
    )
}

async fn repo_reloaded(
    pool: &PgPool,
    fid: FamilyId,
    id: LoanId,
) -> Result<domain::debt::LoanWithKind> {
    DsqlLoanRepository::new(pool.clone())
        .find_by_id(fid, id)
        .await?
        .context("loan should exist")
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
    seed_system_loan_kinds(&pool).await?;
    Ok((container, pool))
}

async fn seed_family(
    fam_repo: &DsqlFamilyRepository,
    name: &str,
) -> Result<(FamilyId, FamilyActor)> {
    let now = Utc::now().trunc_subsecs(6);
    let (family, _) = Family::create_at(
        FamilyName::try_new(name)?,
        CurrencyCode::try_new("EUR")?,
        UserId::new_v4(),
        MemberDisplayName::try_new("Owner")?,
        now,
    )?;
    let owner = FamilyActor::new(family.members()[0].id(), Role::Owner, &[]);
    let fid = family.id();
    fam_repo.insert_new(&family).await?;
    Ok((fid, owner))
}

async fn system_mortgage(repo: &DsqlLoanKindRepository, fid: FamilyId) -> Result<LoanKind> {
    let id = LoanKindId::from_uuid_unchecked(SYSTEM_LOAN_KINDS[0].id);
    repo.find_visible_by_id(fid, id)
        .await?
        .context("system kind missing")
}

async fn seed_custom_kind(
    repo: &DsqlLoanKindRepository,
    fid: FamilyId,
    actor: FamilyActor,
    raw_name: &str,
) -> Result<LoanKind> {
    let (kind, _) = LoanKind::create_custom_at(
        fid,
        actor,
        LoanKindName::try_new(raw_name)?,
        Utc::now().trunc_subsecs(6),
    )?;
    repo.insert_new(&kind).await?;
    Ok(kind)
}

async fn insert_sample_loan(
    repo: &DsqlLoanRepository,
    fid: FamilyId,
    actor: FamilyActor,
    kind: &LoanKind,
    raw_name: &str,
    offset_secs: i64,
) -> Result<Loan> {
    let eur = CurrencyCode::try_new("EUR")?;
    let date = NaiveDate::from_ymd_opt(2026, 12, 15).context("valid date")?;
    let now = Utc::now().trunc_subsecs(6) + Duration::seconds(offset_secs);
    let params = RegisterLoanParams {
        family_id: fid,
        actor,
        name: LoanName::try_new(raw_name)?,
        lender: Some(LenderName::try_new("maib")?),
        principal: PositiveMoney::new(Decimal::new(1_000_000, 2), eur.clone())?,
        current_balance: NonNegativeMoney::new(Decimal::new(750_000, 2), eur.clone())?,
        annual_interest_rate: AnnualInterestRate::from_percent_str("24.99")?,
        monthly_payment: PositiveMoney::new(Decimal::new(25_000, 2), eur)?,
        next_payment_date: date,
        opened_at: date,
        expected_payoff_date: None,
    };
    let (loan, _) = Loan::register_at(params, kind, now)?;
    repo.insert_new(&loan).await?;
    Ok(loan)
}

async fn apply_sample_update(
    repo: &DsqlLoanRepository,
    fid: FamilyId,
    loan_id: LoanId,
    actor: FamilyActor,
    kind: &LoanKind,
) -> Result<(), DomainError> {
    let params = build_update_params(actor)?;
    let kind_owned = kind.clone();
    repo.update(fid, loan_id, move |loan| {
        let events = loan.update_at(params.clone(), &kind_owned, Utc::now().trunc_subsecs(6))?;
        Ok(((), events))
    })
    .await
    .map(|_| ())
}

fn build_update_params(actor: FamilyActor) -> Result<UpdateLoanParams, DomainError> {
    let eur = CurrencyCode::try_new("EUR")?;
    let next_date = NaiveDate::from_ymd_opt(2027, 1, 15).unwrap_or(NaiveDate::MIN);
    Ok(UpdateLoanParams {
        actor,
        name: LoanName::try_new("Refinanced")?,
        lender: None,
        annual_interest_rate: AnnualInterestRate::from_percent_str("7.50")?,
        monthly_payment: PositiveMoney::new(Decimal::new(30_000, 2), eur)?,
        next_payment_date: next_date,
        expected_payoff_date: None,
        status: LoanStatus::Paused,
    })
}

async fn soft_delete_loan(
    repo: &DsqlLoanRepository,
    fid: FamilyId,
    loan_id: LoanId,
    actor: FamilyActor,
) -> Result<(), DomainError> {
    let del_at = DateTime::UNIX_EPOCH + Duration::days(20_001);
    repo.update(fid, loan_id, move |loan| {
        let events = loan.soft_delete_at(actor, del_at)?;
        Ok(((), events))
    })
    .await
    .map(|_| ())
}
