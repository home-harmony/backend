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
use uuid::Uuid;

use domain::{
    accounts::{
        AccountKind, AccountName, PaymentAccount, PaymentAccountRepository, RegisterAccountParams,
    },
    debt::{
        AnnualInterestRate, LenderName, Loan, LoanKind, LoanKindName, LoanKindRepository, LoanName,
        LoanPaymentIdempotencyPayload, LoanPaymentListFilter, LoanRepository, LoanStatus,
        RecordLoanPaymentOutcome, RecordLoanPaymentParams, RegisterLoanParams, UpdateLoanParams,
    },
    errors::DomainError,
    family::{Family, FamilyName, FamilyRepository, MemberDisplayName},
    shared_kernel::{
        AccountId, CurrencyCode, FamilyActor, FamilyId, LoanId, LoanKindId, MemberId,
        NonNegativeMoney, PositiveMoney, Role, SignedMoney, UserId,
    },
};
use infrastructure::{
    db::{
        migrations::run_postgres_migrations,
        pagination::{Page, PageLimit},
        seed::{SYSTEM_LOAN_KINDS, seed_system_loan_kinds},
    },
    repositories::{
        DsqlFamilyRepository, DsqlLoanKindRepository, DsqlLoanRepository,
        DsqlPaymentAccountRepository,
    },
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
    assert_eq!(reloaded.loan.payment_due_day(), 20);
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

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn ln_12_list_and_find_enforce_tenant_isolation_and_preserve_deleted_on_find() -> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let (fam_repo, kind_repo, loan_repo) = repos(&pool);
    let (f1, owner1) = seed_family(&fam_repo, "LN12 One").await?;
    let (f2, owner2) = seed_family(&fam_repo, "LN12 Two").await?;
    let sys = system_mortgage(&kind_repo, f1).await?;

    let l1 = insert_sample_loan(&loan_repo, f1, owner1, &sys, "L1", 0).await?;
    let l2 = insert_sample_loan(&loan_repo, f1, owner1, &sys, "L2", 1).await?;
    soft_delete_loan(&loan_repo, f1, l2.id(), owner1).await?;
    let l3 = insert_sample_loan(&loan_repo, f2, owner2, &sys, "L3", 2).await?;

    let f1_list = loan_repo.list_for_family(f1, false).await?;
    assert_eq!(f1_list.len(), 1);
    assert_eq!(f1_list[0].loan.id(), l1.id());

    let found_l2 = loan_repo
        .find_by_id(f1, l2.id())
        .await?
        .context("soft-deleted loan L2 must remain findable for 410")?;
    assert!(found_l2.loan.is_deleted());
    assert!(loan_repo.find_by_id(f1, l3.id()).await?.is_none());
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn record_payment_persists_payment_updates_loan_and_handles_payoff_and_idempotency()
-> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let (fam_repo, kind_repo, loan_repo) = repos(&pool);
    let acct_repo = DsqlPaymentAccountRepository::new(pool.clone());
    let (f1, owner1) = seed_family(&fam_repo, "Pay Family").await?;
    let (f2, owner2) = seed_family(&fam_repo, "Other Family").await?;
    let sys = system_mortgage(&kind_repo, f1).await?;
    let loan = insert_sample_loan(&loan_repo, f1, owner1, &sys, "Mortgage", 0).await?;
    let other_loan = insert_sample_loan(&loan_repo, f1, owner1, &sys, "Auto", 1).await?;
    let acct1 = seed_eur_account(&acct_repo, f1, owner1, "Checking").await?;
    let acct2 = seed_eur_account(&acct_repo, f2, owner2, "Foreign Checking").await?;

    // Missing/foreign account returns AccountNotFound.
    let missing_err = try_pg_payment(
        &loan_repo,
        f1,
        loan.id(),
        owner1,
        acct2.id(),
        dec(25_000, 2),
        dec(24_000, 2),
        dec(1_000, 2),
        d(2026, 12, 15),
        Uuid::new_v4(),
    )
    .await;
    assert!(matches!(
        missing_err,
        Err(DomainError::AccountNotFound { .. })
    ));

    let key = Uuid::new_v4();
    let (first, events) = try_pg_payment(
        &loan_repo,
        f1,
        loan.id(),
        owner1,
        acct1.id(),
        dec(250_000, 2),
        dec(240_000, 2),
        dec(10_000, 2),
        d(2026, 12, 15),
        key,
    )
    .await?;
    let RecordLoanPaymentOutcome::Created(created_p) = first else {
        anyhow::bail!("expected Created on first payment");
    };
    assert_eq!(events.len(), 1);
    assert_eq!(created_p.remaining_balance().amount(), dec(510_000, 2));

    let (replayed, replay_events) = try_pg_payment(
        &loan_repo,
        f1,
        loan.id(),
        owner1,
        acct1.id(),
        dec(250_000, 2),
        dec(240_000, 2),
        dec(10_000, 2),
        d(2026, 12, 15),
        key,
    )
    .await?;
    assert!(matches!(replayed, RecordLoanPaymentOutcome::Replayed(p) if p.id() == created_p.id()));
    assert!(replay_events.is_empty());

    let diff_amt = try_pg_payment(
        &loan_repo,
        f1,
        loan.id(),
        owner1,
        acct1.id(),
        dec(250_001, 2),
        dec(240_001, 2),
        dec(10_000, 2),
        d(2026, 12, 15),
        key,
    )
    .await;
    assert!(matches!(
        diff_amt,
        Err(DomainError::IdempotencyConflict { .. })
    ));

    let diff_loan = try_pg_payment(
        &loan_repo,
        f1,
        other_loan.id(),
        owner1,
        acct1.id(),
        dec(250_000, 2),
        dec(240_000, 2),
        dec(10_000, 2),
        d(2026, 12, 15),
        key,
    )
    .await;
    assert!(matches!(
        diff_loan,
        Err(DomainError::IdempotencyConflict { .. })
    ));

    let other_actor = FamilyActor::new(MemberId::new_v4(), Role::Member, &[]);
    let diff_actor = try_pg_payment(
        &loan_repo,
        f1,
        loan.id(),
        other_actor,
        acct1.id(),
        dec(250_000, 2),
        dec(240_000, 2),
        dec(10_000, 2),
        d(2026, 12, 15),
        key,
    )
    .await;
    assert!(matches!(
        diff_actor,
        Err(DomainError::IdempotencyConflict { .. })
    ));

    // Pay off remaining 5100.00.
    let (_, payoff_events) = try_pg_payment(
        &loan_repo,
        f1,
        loan.id(),
        owner1,
        acct1.id(),
        dec(515_000, 2),
        dec(510_000, 2),
        dec(5_000, 2),
        d(2027, 1, 15),
        Uuid::new_v4(),
    )
    .await?;
    assert_eq!(payoff_events.len(), 2);
    let reloaded = repo_reloaded(&pool, f1, loan.id()).await?;
    assert_eq!(reloaded.loan.status(), LoanStatus::PaidOff);
    assert_eq!(reloaded.loan.current_balance().amount(), dec(0, 2));
    assert_eq!(reloaded.loan.next_payment_date(), d(2027, 2, 15));
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn list_payments_keyset_paginates_by_paid_at_desc_id_desc_without_duplicates() -> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let (fam_repo, kind_repo, loan_repo) = repos(&pool);
    let acct_repo = DsqlPaymentAccountRepository::new(pool.clone());
    let (fid, owner) = seed_family(&fam_repo, "Keyset Family").await?;
    let sys = system_mortgage(&kind_repo, fid).await?;
    let loan = insert_sample_loan(&loan_repo, fid, owner, &sys, "Keyset Loan", 0).await?;
    let acct = seed_eur_account(&acct_repo, fid, owner, "Card").await?;

    let dates = [
        d(2026, 12, 1),
        d(2026, 12, 5),
        d(2026, 12, 5),
        d(2026, 12, 10),
        d(2026, 12, 12),
    ];
    let mut created_ids = Vec::new();
    for paid_at in dates {
        let (outcome, _) = try_pg_payment(
            &loan_repo,
            fid,
            loan.id(),
            owner,
            acct.id(),
            dec(11_000, 2),
            dec(10_000, 2),
            dec(1_000, 2),
            paid_at,
            Uuid::new_v4(),
        )
        .await?;
        if let RecordLoanPaymentOutcome::Created(p) = outcome {
            created_ids.push(p.id());
        }
    }

    let limit = PageLimit::try_new(2).unwrap_or_default();
    let mut collected = Vec::new();
    let mut cursor = None;
    loop {
        let rows = loan_repo
            .list_payments_keyset(
                fid,
                loan.id(),
                &LoanPaymentListFilter {
                    cursor,
                    fetch_limit: u32::try_from(limit.query_limit_plus_one()).unwrap_or(3),
                },
            )
            .await?;
        let page = Page::from_limited_query_result(rows, limit, |p| {
            (
                p.paid_at()
                    .and_hms_opt(0, 0, 0)
                    .unwrap_or_default()
                    .and_utc(),
                p.id().into_inner(),
            )
        });
        collected.extend(page.items.iter().map(|p| (p.paid_at(), p.id())));
        let Some(next) = page.next_cursor else {
            break;
        };
        let pid = domain::shared_kernel::LoanPaymentId::try_from_uuid(next.id)?;
        cursor = Some((next.timestamp.date_naive(), pid));
    }

    assert_eq!(collected.len(), 5);
    let mut expected = created_ids
        .into_iter()
        .zip(dates)
        .map(|(id, dt)| (dt, id))
        .collect::<Vec<_>>();
    expected.sort_by(|a, b| b.cmp(a));
    assert_eq!(collected, expected);
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn concurrent_payments_on_same_loan_serialize_under_occ_with_exact_balance() -> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let (fam_repo, kind_repo, loan_repo) = repos(&pool);
    let acct_repo = DsqlPaymentAccountRepository::new(pool.clone());
    let (fid, owner) = seed_family(&fam_repo, "OCC Pay Family").await?;
    let sys = system_mortgage(&kind_repo, fid).await?;
    let loan = insert_sample_loan(&loan_repo, fid, owner, &sys, "Contended Pay", 0).await?;
    let acct = seed_eur_account(&acct_repo, fid, owner, "Main").await?;

    let r1 = Arc::new(loan_repo.clone());
    let r2 = Arc::new(loan_repo);
    let lid = loan.id();
    let aid = acct.id();
    let (res_a, res_b) = tokio::join!(
        tokio::spawn(async move {
            try_pg_payment(
                &r1,
                fid,
                lid,
                owner,
                aid,
                dec(105_000, 2),
                dec(100_000, 2),
                dec(5_000, 2),
                d(2026, 12, 15),
                Uuid::new_v4(),
            )
            .await
        }),
        tokio::spawn(async move {
            try_pg_payment(
                &r2,
                fid,
                lid,
                owner,
                aid,
                dec(52_500, 2),
                dec(50_000, 2),
                dec(2_500, 2),
                d(2026, 12, 15),
                Uuid::new_v4(),
            )
            .await
        }),
    );
    assert!(res_a?.is_ok());
    assert!(res_b?.is_ok());

    let reloaded = repo_reloaded(&pool, fid, lid).await?;
    assert_eq!(reloaded.loan.current_balance().amount(), dec(600_000, 2));
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn reverse_payment_pg_enforces_lifo_latest_reopens_paid_off_and_links_reversal() -> Result<()>
{
    let (_container, pool) = start_migrated_postgres().await?;
    let (fam_repo, kind_repo, loan_repo) = repos(&pool);
    let acct_repo = DsqlPaymentAccountRepository::new(pool.clone());
    let (fid, owner) = seed_family(&fam_repo, "PG Reversal Family").await?;
    let sys = system_mortgage(&kind_repo, fid).await?;
    let loan = insert_sample_loan(&loan_repo, fid, owner, &sys, "Auto Loan", 0).await?;
    let acct = seed_eur_account(&acct_repo, fid, owner, "Main").await?;

    // P1 recorded first (later paid_at), P2 recorded second (backdated paid_at, pays off remaining balance) ->
    // LIFO ordering by (created_at, id) must select P2 as latest non-reversed!
    let (p1_out, _) = try_pg_payment(
        &loan_repo,
        fid,
        loan.id(),
        owner,
        acct.id(),
        dec(260_000, 2),
        dec(250_000, 2),
        dec(10_000, 2),
        d(2027, 1, 15),
        Uuid::new_v4(),
    )
    .await?;
    let p1 = match p1_out {
        RecordLoanPaymentOutcome::Created(p) | RecordLoanPaymentOutcome::Replayed(p) => p,
    };
    let (p2_out, _) = try_pg_payment(
        &loan_repo,
        fid,
        loan.id(),
        owner,
        acct.id(),
        dec(510_000, 2),
        dec(500_000, 2),
        dec(10_000, 2),
        d(2026, 12, 10),
        Uuid::new_v4(),
    )
    .await?;
    let p2 = match p2_out {
        RecordLoanPaymentOutcome::Created(p) | RecordLoanPaymentOutcome::Replayed(p) => p,
    };
    assert_eq!(
        repo_reloaded(&pool, fid, loan.id()).await?.loan.status(),
        LoanStatus::PaidOff
    );

    // P1 fails with PaymentNotLatest.
    let err_p1 = loan_repo
        .reverse_payment(fid, loan.id(), p1.id(), move |l, p, latest, payer| {
            l.reverse_latest_payment(owner, p, latest, payer)
        })
        .await;
    assert_eq!(
        err_p1,
        Err(DomainError::PaymentNotLatest {
            payment_id: p1.id()
        })
    );

    // Reversing P2 reopens loan to Active and restores balance = 2500.00.
    let (rev_p2, _) = loan_repo
        .reverse_payment(fid, loan.id(), p2.id(), move |l, p, latest, payer| {
            l.reverse_latest_payment(owner, p, latest, payer)
        })
        .await?;
    assert!(rev_p2.reversed_at().is_some());
    let reloaded = repo_reloaded(&pool, fid, loan.id()).await?;
    assert_eq!(reloaded.loan.status(), LoanStatus::Active);
    assert_eq!(reloaded.loan.current_balance().amount(), dec(500_000, 2));

    // Pending reversal query & idempotent link update.
    sqlx::query("UPDATE debt_loan_payments SET linked_transaction_id = $2 WHERE id = $1")
        .bind(p2.id().into_inner())
        .bind(domain::shared_kernel::TransactionId::now_v7().into_inner())
        .execute(&pool)
        .await?;
    let pending = loan_repo
        .find_pending_reversal_ledgerization(Utc::now() + Duration::minutes(1), 50)
        .await?;
    assert!(pending.iter().any(|p| p.id() == p2.id()));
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
        current_balance: PositiveMoney::new(Decimal::new(750_000, 2), eur.clone())?,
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
    let next_date = NaiveDate::from_ymd_opt(2027, 1, 20).unwrap_or(NaiveDate::MIN);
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

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap_or(NaiveDate::MIN)
}

fn dec(val: i64, scale: u32) -> Decimal {
    Decimal::new(val, scale)
}

async fn seed_eur_account(
    repo: &DsqlPaymentAccountRepository,
    family_id: FamilyId,
    owner: FamilyActor,
    name: &str,
) -> Result<PaymentAccount> {
    let eur = CurrencyCode::try_new("EUR")?;
    let (account, _) = PaymentAccount::register_at(
        RegisterAccountParams {
            family_id,
            actor: owner,
            owner_member_id: owner.member_id(),
            name: AccountName::try_new(name)?,
            kind: AccountKind::BankAccount,
            currency: eur.clone(),
            opening_balance: SignedMoney::zero(eur),
            credit_limit: None,
            last_four: None,
            bank_name: None,
            color: None,
            included_in_budget: true,
        },
        Utc::now().trunc_subsecs(6),
    )?;
    repo.insert_new(&account).await?;
    Ok(account)
}

#[allow(clippy::too_many_arguments)]
async fn try_pg_payment(
    repo: &DsqlLoanRepository,
    family_id: FamilyId,
    loan_id: LoanId,
    actor: FamilyActor,
    source_account_id: AccountId,
    total_amt: Decimal,
    principal_amt: Decimal,
    interest_amt: Decimal,
    paid_at: NaiveDate,
    idempotency_key: Uuid,
) -> Result<(RecordLoanPaymentOutcome, Vec<domain::events::DomainEvent>), DomainError> {
    let eur = CurrencyCode::try_new("EUR")?;
    let amount = PositiveMoney::new(total_amt, eur.clone())?;
    let principal_portion = NonNegativeMoney::new(principal_amt, eur.clone())?;
    let interest_portion = NonNegativeMoney::new(interest_amt, eur)?;
    let expected = LoanPaymentIdempotencyPayload {
        loan_id,
        recorded_by: actor.member_id(),
        source_account_id,
        paid_at,
        amount: amount.clone(),
        principal_portion: principal_portion.clone(),
        interest_portion: interest_portion.clone(),
    };
    let params = RecordLoanPaymentParams {
        actor,
        paid_at,
        amount,
        principal_portion,
        interest_portion,
        idempotency_key,
    };
    repo.record_payment(
        family_id,
        loan_id,
        source_account_id,
        idempotency_key,
        &expected,
        move |loan, payer| {
            loan.record_payment_at(params.clone(), payer, Utc::now().trunc_subsecs(6))
        },
    )
    .await
}
