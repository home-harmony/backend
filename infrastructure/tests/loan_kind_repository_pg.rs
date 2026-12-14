//! Layer 2a PostgreSQL 16 integration tests for [`DsqlLoanKindRepository`] and the
//! system loan-kind catalog seeder.
//!
//! Run with Docker active:
//! `cargo test -p infrastructure --test loan_kind_repository_pg -- --ignored`

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, NaiveDate, SubsecRound, Utc};
use sqlx::{PgPool, postgres::PgPoolOptions, types::Decimal};
use testcontainers_modules::{
    postgres::Postgres,
    testcontainers::{ContainerAsync, ImageExt, runners::AsyncRunner},
};

use domain::{
    debt::{DebtError, LoanKind, LoanKindName, LoanKindRepository},
    errors::DomainError,
    family::{Family, FamilyName, FamilyRepository, MemberDisplayName},
    shared_kernel::{CurrencyCode, FamilyActor, FamilyId, LoanId, LoanKindId, Role, UserId},
};
use infrastructure::{
    db::{
        migrations::run_postgres_migrations,
        seed::{SYSTEM_LOAN_KINDS, seed_system_loan_kinds},
    },
    repositories::{DsqlFamilyRepository, DsqlLoanKindRepository},
};

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn ln_01_system_loan_kinds_seeder_is_idempotent_and_uses_valid_v4_ids() -> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let (fam_repo, kind_repo) = repos(&pool);
    let (family_id, _) = seed_family(&fam_repo, "Seed Family").await?;

    assert_eq!(seed_system_loan_kinds(&pool).await?, 11);
    assert_eq!(seed_system_loan_kinds(&pool).await?, 0);

    let listed = kind_repo.list_for_family(family_id, false).await?;
    assert_eq!(listed.len(), SYSTEM_LOAN_KINDS.len());
    for kind in &listed {
        assert!(LoanKindId::try_from_uuid(kind.id().into_inner()).is_ok());
        assert_eq!(kind.family_id(), None);
        assert!(kind.is_system());
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn ln_02_list_and_find_enforce_family_isolation_and_deleted_filtering() -> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    seed_system_loan_kinds(&pool).await?;
    let (fam_repo, kind_repo) = repos(&pool);
    let (f1, owner1) = seed_family(&fam_repo, "Family One").await?;
    let (f2, _) = seed_family(&fam_repo, "Family Two").await?;
    let now = Utc::now().trunc_subsecs(6);

    let active = create_and_insert_kind(&kind_repo, f1, owner1, "Prima Casa", now).await?;
    let deleted = create_and_insert_kind(&kind_repo, f1, owner1, "Old Credit", now).await?;
    soft_delete_kind(&kind_repo, f1, deleted.id(), owner1, now).await?;

    let f1_active = kind_repo.list_for_family(f1, false).await?;
    assert_eq!(f1_active.len(), 12);
    assert!(f1_active.iter().any(|k| k.id() == active.id()));
    assert!(!f1_active.iter().any(|k| k.id() == deleted.id()));
    assert_eq!(kind_repo.list_for_family(f1, true).await?.len(), 13);

    let f2_active = kind_repo.list_for_family(f2, false).await?;
    assert_eq!(f2_active.len(), 11);
    assert!(f2_active.iter().all(LoanKind::is_system));
    assert!(
        kind_repo
            .find_visible_by_id(f2, active.id())
            .await?
            .is_none()
    );
    let loaded = kind_repo.find_visible_by_id(f1, deleted.id()).await?;
    assert!(loaded.context("deleted kind loads for 410")?.is_deleted());
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn custom_kind_crud_system_protection_and_loan_fk_preservation() -> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    seed_system_loan_kinds(&pool).await?;
    let (fam_repo, kind_repo) = repos(&pool);
    let (fid, owner) = seed_family(&fam_repo, "CRUD Family").await?;
    let now = Utc::now().trunc_subsecs(6);

    let custom = create_and_insert_kind(&kind_repo, fid, owner, "Leasing", now).await?;
    rename_kind(&kind_repo, fid, custom.id(), owner, "Auto Leasing", now).await?;

    let sys_id = LoanKindId::from_uuid_unchecked(SYSTEM_LOAN_KINDS[0].id);
    let sys_err = rename_kind(&kind_repo, fid, sys_id, owner, "Hacked", now).await;
    assert_eq!(
        sys_err.unwrap_err(),
        DomainError::Debt(DebtError::CannotModifySystemLoanKind {
            loan_kind_id: sys_id,
        })
    );

    let loan_id = insert_raw_loan_referencing_kind(&pool, fid, custom.id()).await?;
    soft_delete_kind(&kind_repo, fid, custom.id(), owner, now).await?;
    assert_loan_keeps_kind_name(&pool, fid, loan_id, "Auto Leasing").await?;

    let del_err = rename_kind(&kind_repo, fid, custom.id(), owner, "After Del", now).await;
    assert_eq!(
        del_err.unwrap_err(),
        DomainError::Debt(DebtError::LoanKindDeleted {
            loan_kind_id: custom.id(),
        })
    );
    Ok(())
}

fn repos(pool: &PgPool) -> (DsqlFamilyRepository, DsqlLoanKindRepository) {
    (
        DsqlFamilyRepository::new(pool.clone()),
        DsqlLoanKindRepository::new(pool.clone()),
    )
}

async fn assert_loan_keeps_kind_name(
    pool: &PgPool,
    family_id: FamilyId,
    loan_id: LoanId,
    expected: &str,
) -> Result<()> {
    let joined_name: String = sqlx::query_scalar(
        "SELECT lk.name \
         FROM debt_loans l \
         JOIN debt_loan_kinds lk ON lk.id = l.loan_kind_id \
         WHERE l.family_id = $1 AND l.id = $2",
    )
    .bind(family_id.into_inner())
    .bind(loan_id.into_inner())
    .fetch_one(pool)
    .await?;
    assert_eq!(joined_name, expected);
    Ok(())
}

async fn start_migrated_postgres() -> Result<(ContainerAsync<Postgres>, PgPool)> {
    let container = Postgres::default().with_tag("16-alpine").start().await?;
    let host = container.get_host().await?;
    let port = container.get_host_port_ipv4(5432).await?;
    let url = format!("postgres://postgres:postgres@{host}:{port}/postgres");
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await?;
    run_postgres_migrations(&pool).await?;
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
    let family_id = family.id();
    fam_repo.insert_new(&family).await?;
    Ok((family_id, owner))
}

async fn create_and_insert_kind(
    repo: &DsqlLoanKindRepository,
    family_id: FamilyId,
    actor: FamilyActor,
    raw_name: &str,
    now: DateTime<Utc>,
) -> Result<LoanKind> {
    let (kind, _) =
        LoanKind::create_custom_at(family_id, actor, LoanKindName::try_new(raw_name)?, now)?;
    repo.insert_new(&kind).await?;
    Ok(kind)
}

async fn rename_kind(
    repo: &DsqlLoanKindRepository,
    family_id: FamilyId,
    kind_id: LoanKindId,
    actor: FamilyActor,
    raw_name: &str,
    now: DateTime<Utc>,
) -> Result<(), DomainError> {
    let new_name = LoanKindName::try_new(raw_name)?;
    repo.update(family_id, kind_id, move |kind| {
        let events = kind.rename_at(actor, new_name.clone(), now)?;
        Ok(((), events))
    })
    .await
    .map(|_| ())
}

async fn soft_delete_kind(
    repo: &DsqlLoanKindRepository,
    family_id: FamilyId,
    kind_id: LoanKindId,
    actor: FamilyActor,
    now: DateTime<Utc>,
) -> Result<(), DomainError> {
    repo.update(family_id, kind_id, move |kind| {
        let events = kind.soft_delete_at(actor, now + Duration::seconds(1))?;
        Ok(((), events))
    })
    .await
    .map(|_| ())
}

async fn insert_raw_loan_referencing_kind(
    pool: &PgPool,
    family_id: FamilyId,
    loan_kind_id: LoanKindId,
) -> Result<LoanId> {
    let loan_id = LoanId::new_v4();
    let date = NaiveDate::from_ymd_opt(2026, 12, 15).context("valid date")?;
    sqlx::query(
        "INSERT INTO debt_loans ( \
            id, family_id, name, lender, loan_kind_id, linked_account_id, \
            principal_value, principal_currency, balance_value, balance_currency, \
            annual_interest_rate, monthly_payment_value, monthly_payment_curr, \
            next_payment_date, payment_due_day, opened_date, status \
         ) VALUES ($1, $2, $3, $4, $5, NULL, $6, 'EUR', $6, 'EUR', $7, $8, 'EUR', $9, 15, $9, 'active')",
    )
    .bind(loan_id.into_inner())
    .bind(family_id.into_inner())
    .bind("Fleet Car Loan")
    .bind(Some("BT Leasing"))
    .bind(loan_kind_id.into_inner())
    .bind(Decimal::new(1_200_000, 2))
    .bind(Decimal::new(85_000, 6))
    .bind(Decimal::new(35_000, 2))
    .bind(date)
    .execute(pool)
    .await?;
    Ok(loan_id)
}
