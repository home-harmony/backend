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
        AnnualInterestRate, DebtError, LenderName, LinkedAccountBalanceReader, Loan, LoanKind,
        LoanKindName, LoanKindRepository, LoanName, LoanPaymentIdempotencyPayload,
        LoanPaymentListFilter, LoanRepository, LoanStatus, PaymentPurpose, PlanLoanInput,
        PlanLoanStatus, PortfolioHash, RecordLoanPaymentOutcome, RecordLoanPaymentParams,
        RegisterLoanParams, RepaymentPlan, RepaymentPlanCalculator, RepaymentPlanInput,
        RepaymentPlanRepository, Strategy, UpdateLoanParams,
    },
    errors::DomainError,
    family::{Family, FamilyName, FamilyRepository, MemberDisplayName},
    ledger::{
        RecordLoanPaymentTxParams, RecordOutcome, Transaction, TransactionIdempotencyPayload,
        TransactionKind, TransactionRepository, derive_loan_payment_idempotency_key,
        loan_payment_occurred_at,
    },
    shared_kernel::{
        AccountId, CurrencyCode, FamilyActor, FamilyId, LoanId, LoanKindId, MemberId,
        NonNegativeMoney, PositiveMoney, Role, SignedMoney, TransactionId, UserId, YearMonth,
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
        DsqlPaymentAccountRepository, DsqlTransactionRepository,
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
    assert_eq!(reloaded.loan.opened_date(), loan.opened_date());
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
        .filter(|r| matches!(r, Err(DomainError::Debt(DebtError::LoanDeleted { .. }))))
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

    // LN-47 (e): identical body with a different purpose conflicts.
    let diff_purpose = record_pg_payment(
        &loan_repo,
        PgPayment {
            purpose: PaymentPurpose::Extra,
            ..PgPayment::standard(f1, loan.id(), owner1, acct1.id(), key)
        },
    )
    .await;
    assert!(matches!(
        diff_purpose,
        Err(DomainError::IdempotencyConflict { .. })
    ));
    assert_eq!(created_p.purpose(), PaymentPurpose::Installment);
    assert_eq!(created_p.prev_payment_due_day(), 15);
    assert_eq!(created_p.ledger_status(), "pending");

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
async fn ln_56_cross_currency_payment_persists_source_amount_and_replays_by_it() -> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let (fam_repo, kind_repo, loan_repo) = repos(&pool);
    let acct_repo = DsqlPaymentAccountRepository::new(pool.clone());
    let (fid, owner) = seed_family(&fam_repo, "Cross Currency Family").await?;
    let sys = system_mortgage(&kind_repo, fid).await?;
    let loan = insert_sample_loan(&loan_repo, fid, owner, &sys, "EUR Loan", 0).await?;
    let mdl_acct = seed_account_in(&acct_repo, fid, owner, "Lei account", "MDL").await?;
    let mdl = CurrencyCode::try_new("MDL")?;
    let source = PositiveMoney::new(dec(4_875_000, 2), mdl.clone())?;
    let key = Uuid::new_v4();
    let attempt = |source_amount: Option<PositiveMoney>| PgPayment {
        source_amount,
        ..PgPayment::standard(fid, loan.id(), owner, mdl_acct.id(), key)
    };

    let (created, events) = record_pg_payment(&loan_repo, attempt(Some(source.clone()))).await?;
    let RecordLoanPaymentOutcome::Created(created) = created else {
        panic!("first attempt must create the payment");
    };
    assert_eq!(created.source_amount(), Some(&source));
    assert!(matches!(
        events.first(),
        Some(domain::events::DomainEvent::Debt(domain::debt::DebtEvent::LoanPaymentRecorded { source_amount: Some(s), .. }))
            if s == &source
    ));

    // (a) Replay with the same body reads the stored row back, `source_amount` included.
    let (replayed, _) = record_pg_payment(&loan_repo, attempt(Some(source.clone()))).await?;
    let RecordLoanPaymentOutcome::Replayed(replayed) = replayed else {
        panic!("same body must replay");
    };
    assert_eq!(replayed.id(), created.id());
    assert_eq!(replayed.source_amount(), Some(&source));
    assert_eq!(replayed.amount().currency().as_str(), "EUR");

    // (b) A different `source_amount` under the same key conflicts.
    let other = PositiveMoney::new(dec(4_900_000, 2), mdl)?;
    assert!(matches!(
        record_pg_payment(&loan_repo, attempt(Some(other))).await,
        Err(DomainError::IdempotencyConflict { .. })
    ));
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn list_payments_keyset_paginates_by_paid_date_desc_id_desc_without_duplicates() -> Result<()>
{
    let (_container, pool) = start_migrated_postgres().await?;
    let (fam_repo, kind_repo, loan_repo) = repos(&pool);
    let acct_repo = DsqlPaymentAccountRepository::new(pool.clone());
    let (fid, owner) = seed_family(&fam_repo, "Keyset Family").await?;
    let sys = system_mortgage(&kind_repo, fid).await?;
    let loan = insert_sample_loan(&loan_repo, fid, owner, &sys, "Keyset Loan", 0).await?;
    let acct = seed_eur_account(&acct_repo, fid, owner, "Card").await?;

    // LN-50: paid_date never precedes opened_date (2026-12-15) or the latest non-reversed payment.
    let dates = [
        d(2026, 12, 15),
        d(2026, 12, 20),
        d(2026, 12, 20),
        d(2027, 1, 10),
        d(2027, 1, 12),
    ];
    let mut created_ids = Vec::new();
    for paid_date in dates {
        let (outcome, _) = try_pg_payment(
            &loan_repo,
            fid,
            loan.id(),
            owner,
            acct.id(),
            dec(11_000, 2),
            dec(10_000, 2),
            dec(1_000, 2),
            paid_date,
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
                p.paid_date()
                    .and_hms_opt(0, 0, 0)
                    .unwrap_or_default()
                    .and_utc(),
                p.id().into_inner(),
            )
        });
        collected.extend(page.items.iter().map(|p| (p.paid_date(), p.id())));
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

    // P1 recorded first, P2 recorded second (same paid_date, pays off the remaining balance) ->
    // LIFO ordering by (created_at, id) must select P2 as latest non-reversed.
    let (p1_out, _) = try_pg_payment(
        &loan_repo,
        fid,
        loan.id(),
        owner,
        acct.id(),
        dec(260_000, 2),
        dec(250_000, 2),
        dec(10_000, 2),
        d(2026, 12, 20),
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
        d(2026, 12, 20),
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
            l.reverse_latest_payment_at(owner, p, latest, payer, pay_now())
        })
        .await;
    assert_eq!(
        err_p1,
        Err(DomainError::Debt(DebtError::PaymentNotLatest {
            payment_id: p1.id()
        }))
    );

    // Reversing P2 reopens loan to Active and restores balance = 2500.00.
    let (rev_p2, _) = loan_repo
        .reverse_payment(fid, loan.id(), p2.id(), move |l, p, latest, payer| {
            l.reverse_latest_payment_at(owner, p, latest, payer, pay_now())
        })
        .await?;
    assert!(rev_p2.reversed_at().is_some());
    let reloaded = repo_reloaded(&pool, fid, loan.id()).await?;
    assert_eq!(reloaded.loan.status(), LoanStatus::Active);
    assert_eq!(reloaded.loan.current_balance().amount(), dec(500_000, 2));
    assert_eq!(reloaded.loan.next_payment_date(), d(2027, 1, 15));
    assert_eq!(reloaded.loan.payment_due_day(), 15);

    // Link P2's ledger row (LN-48): the link resets the LN-51 bookkeeping of the step.
    sqlx::query("UPDATE debt_loan_payments SET ledger_attempts = 5 WHERE id = $1")
        .bind(p2.id().into_inner())
        .execute(&pool)
        .await?;
    let tx_id = ledgerize(&pool, &rev_p2).await?;
    loan_repo
        .link_payment_transaction(fid, p2.id(), tx_id)
        .await?;
    assert_eq!(ledger_attempts(&pool, p2.id().into_inner()).await?, 0);
    // A link for a payment that does not exist is acknowledged (warning only).
    loan_repo
        .link_payment_transaction(fid, domain::shared_kernel::LoanPaymentId::now_v7(), tx_id)
        .await?;

    // Pending reversal claim (LN-31 / LN-51 bookkeeping).
    let now = pay_now();
    let claim = loan_repo
        .claim_pending_reversal_ledgerization(now, now + Duration::minutes(1), 50)
        .await?;
    assert!(claim.republish.iter().any(|p| p.id() == p2.id()));
    assert!(claim.newly_failed.is_empty());
    assert_eq!(ledger_attempts(&pool, p2.id().into_inner()).await?, 1);
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn ln_50_paid_date_lower_bound_uses_latest_non_reversed_payment_in_locked_tx() -> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let (fam_repo, kind_repo, loan_repo) = repos(&pool);
    let acct_repo = DsqlPaymentAccountRepository::new(pool.clone());
    let (fid, owner) = seed_family(&fam_repo, "LN50 Family").await?;
    let sys = system_mortgage(&kind_repo, fid).await?;
    let loan = insert_sample_loan(&loan_repo, fid, owner, &sys, "Dated Loan", 0).await?;
    let acct = seed_eur_account(&acct_repo, fid, owner, "Main").await?;
    let pay = |paid_date: NaiveDate| PgPayment {
        paid_date,
        ..PgPayment::standard(fid, loan.id(), owner, acct.id(), Uuid::new_v4())
    };

    record_pg_payment(&loan_repo, pay(d(2026, 12, 20))).await?;
    let (second, _) = record_pg_payment(&loan_repo, pay(d(2027, 1, 20))).await?;
    let RecordLoanPaymentOutcome::Created(second) = second else {
        anyhow::bail!("expected Created on second payment");
    };
    let too_early = record_pg_payment(&loan_repo, pay(d(2027, 1, 19))).await;
    assert!(matches!(
        too_early,
        Err(DomainError::Debt(DebtError::InvalidPaymentDate { earliest, .. }))
            if earliest == d(2027, 1, 20)
    ));

    loan_repo
        .reverse_payment(fid, loan.id(), second.id(), move |l, p, latest, payer| {
            l.reverse_latest_payment_at(owner, p, latest, payer, pay_now())
        })
        .await?;
    // The reversed payment no longer bounds paid_date; the earlier non-reversed one does.
    record_pg_payment(&loan_repo, pay(d(2026, 12, 20))).await?;
    let before_latest = record_pg_payment(&loan_repo, pay(d(2026, 12, 19))).await;
    assert!(matches!(
        before_latest,
        Err(DomainError::Debt(DebtError::InvalidPaymentDate { earliest, .. }))
            if earliest == d(2026, 12, 20)
    ));
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn ln_05_update_keeps_soft_deleted_kind_when_unchanged_but_rejects_switching_to_it()
-> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let (fam_repo, kind_repo, loan_repo) = repos(&pool);
    let (fid, owner) = seed_family(&fam_repo, "LN05 Family").await?;
    let sys = system_mortgage(&kind_repo, fid).await?;
    let custom = seed_custom_kind(&kind_repo, fid, owner, "Retired Kind").await?;
    let on_custom = insert_sample_loan(&loan_repo, fid, owner, &custom, "On Custom", 0).await?;
    let on_system = insert_sample_loan(&loan_repo, fid, owner, &sys, "On System", 1).await?;
    kind_repo
        .update(fid, custom.id(), move |kind| {
            Ok(((), kind.soft_delete_at(owner, Utc::now().trunc_subsecs(6))?))
        })
        .await?;
    let mut deleted_kind = custom.clone();
    deleted_kind.soft_delete_at(owner, Utc::now().trunc_subsecs(6))?;

    apply_sample_update(&loan_repo, fid, on_custom.id(), owner, &deleted_kind).await?;
    let reloaded = repo_reloaded(&pool, fid, on_custom.id()).await?;
    assert_eq!(reloaded.loan.name().as_str(), "Refinanced");
    assert_eq!(reloaded.loan.loan_kind_id(), custom.id());

    let switch = apply_sample_update(&loan_repo, fid, on_system.id(), owner, &deleted_kind).await;
    assert!(matches!(
        switch,
        Err(DomainError::Debt(DebtError::LoanKindDeleted { .. }))
    ));
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn ln_23_concurrent_links_of_one_card_commit_once_and_deleted_loans_release_the_card()
-> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let (fam_repo, kind_repo, loan_repo) = repos(&pool);
    let acct_repo = DsqlPaymentAccountRepository::new(pool.clone());
    let (fid, owner) = seed_family(&fam_repo, "Card Family").await?;
    let cc = system_kind_by_code(&kind_repo, fid, "credit_card").await?;
    let card_c = seed_card(&acct_repo, fid, owner, "Visa", dec(-30_000, 2)).await?;
    let card_d = seed_card(&acct_repo, fid, owner, "Master", dec(0, 2)).await?;
    let payer = seed_eur_account(&acct_repo, fid, owner, "Main").await?;
    let l1 = insert_sample_loan(&loan_repo, fid, owner, &cc, "Card One", 0).await?;
    let l2 = insert_sample_loan(&loan_repo, fid, owner, &cc, "Card Two", 1).await?;

    // Two concurrent links of `C`: exactly one commits.
    let link = |repo: Arc<DsqlLoanRepository>, loan_id: LoanId, card: AccountId| {
        let kind = cc.clone();
        tokio::spawn(async move {
            repo.link_account(fid, loan_id, card, |loan, access| {
                loan.link_account_at(owner, &kind, access, pay_now())
            })
            .await
        })
    };
    let shared = Arc::new(loan_repo.clone());
    let (res_1, res_2) = tokio::join!(
        link(Arc::clone(&shared), l1.id(), card_c.id()),
        link(Arc::clone(&shared), l2.id(), card_c.id()),
    );
    let (res_1, res_2) = (res_1?, res_2?);
    let already = Err(DomainError::Debt(DebtError::AccountAlreadyLinked {
        account_id: card_c.id(),
    }));
    let (winner, loser) = match (&res_1, &res_2) {
        (Ok(_), Err(_)) => {
            assert_eq!(res_2.map(|_| ()), already);
            (l1.id(), l2.id())
        }
        (Err(_), Ok(_)) => {
            assert_eq!(res_1.map(|_| ()), already);
            (l2.id(), l1.id())
        }
        _ => anyhow::bail!("expected exactly one link to commit: {res_1:?} / {res_2:?}"),
    };
    let stored = repo_reloaded(&pool, fid, winner).await?;
    assert_eq!(stored.loan.linked_account_id(), Some(card_c.id()));
    assert_eq!(
        repo_reloaded(&pool, fid, loser)
            .await?
            .loan
            .linked_account_id(),
        None
    );

    // A soft-deleted loan still linked to `D` does not block `D` (`LN-57` registration).
    let mut l0_params = register_params(fid, owner, "Old Card")?;
    l0_params.current_balance = None;
    let (l0, _) = loan_repo
        .register_linked(fid, card_d.id(), |access| {
            Loan::register_linked_at(l0_params.clone(), &cc, access, pay_now())
        })
        .await?;
    soft_delete_loan(&loan_repo, fid, l0.id(), owner).await?;
    let relinked = shared
        .link_account(fid, loser, card_d.id(), |loan, access| {
            loan.link_account_at(owner, &cc, access, pay_now())
        })
        .await?;
    assert_eq!(relinked.value.linked_account_id(), Some(card_d.id()));

    // Derived balance (`LN-25`) and a linked payment into the card (`LN-26`).
    let balances = loan_repo.read_card_balances(fid, &[card_c.id()]).await?;
    assert_eq!(balances.len(), 1);
    assert_eq!(balances[0].1.amount(), dec(-30_000, 2));
    let payment = record_linked_pg_payment(&loan_repo, fid, winner, owner, payer.id()).await?;
    assert_eq!(payment.destination_account_id(), Some(card_c.id()));
    assert_eq!(payment.remaining_balance().amount(), dec(20_000, 2));
    let listed = loan_repo
        .list_payments_keyset(
            fid,
            winner,
            &LoanPaymentListFilter {
                cursor: None,
                fetch_limit: 10,
            },
        )
        .await?;
    assert_eq!(listed[0].destination_account_id(), Some(card_c.id()));
    let unchanged = repo_reloaded(&pool, fid, winner).await?;
    assert_eq!(
        unchanged.loan.current_balance(),
        stored.loan.current_balance()
    );

    ledgerize(&pool, &payment).await?;
    let after = loan_repo.read_card_balances(fid, &[card_c.id()]).await?;
    assert_eq!(after[0].1.amount(), dec(-20_000, 2));
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p infrastructure -- --ignored)"]
async fn ln_54_stored_plans_round_trip_and_newest_per_strategy_is_returned_per_family() -> Result<()>
{
    let (_container, pool) = start_migrated_postgres().await?;
    let (fam_repo, _kind_repo, loan_repo) = repos(&pool);
    let (f1, _) = seed_family(&fam_repo, "Plan Family").await?;
    let (f2, _) = seed_family(&fam_repo, "Other Family").await?;

    assert!(
        loan_repo
            .find_latest_plan(f1, Strategy::Avalanche)
            .await?
            .is_none()
    );
    let t1 = sample_plan(
        f1,
        Strategy::Avalanche,
        domain::debt::ExtraBudgetSource::Request,
        "a",
        pay_now(),
    )?;
    let t2 = sample_plan(
        f1,
        Strategy::Avalanche,
        domain::debt::ExtraBudgetSource::BudgetActive,
        "b",
        pay_now() + Duration::seconds(5),
    )?;
    let snow = sample_plan(
        f1,
        Strategy::Snowball,
        domain::debt::ExtraBudgetSource::BudgetDraft,
        "c",
        pay_now(),
    )?;
    let foreign = sample_plan(
        f2,
        Strategy::Avalanche,
        domain::debt::ExtraBudgetSource::Request,
        "d",
        pay_now() + Duration::days(1),
    )?;
    for plan in [&t2, &t1, &snow, &foreign] {
        loan_repo.insert_plan(plan).await?;
    }

    let latest = loan_repo
        .find_latest_plan(f1, Strategy::Avalanche)
        .await?
        .context("avalanche plan stored")?;
    assert_eq!(latest, t2, "newest plan, full JSONB round trip");
    let snowball = loan_repo.find_latest_plan(f1, Strategy::Snowball).await?;
    assert_eq!(snowball, Some(snow));
    assert_eq!(
        loan_repo.find_latest_plan(f2, Strategy::Avalanche).await?,
        Some(foreign)
    );
    assert!(
        loan_repo
            .find_latest_plan(f2, Strategy::Snowball)
            .await?
            .is_none()
    );

    let (payoff, saved): (Option<NaiveDate>, Option<Decimal>) = sqlx::query_as(
        "SELECT estimated_payoff_date, interest_saved_value FROM debt_repayment_plans WHERE id = $1",
    )
    .bind(t2.id().into_inner())
    .fetch_one(&pool)
    .await?;
    let payoff_month = t2.result().summary.payoff_month.context("plan pays off")?;
    assert_eq!(payoff, Some(payoff_month.end_of_month_utc().date_naive()));
    assert_eq!(saved, Some(t2.result().interest_saved.amount()));
    Ok(())
}

/// A small real engine result for `family_id`, stored with a hash of repeated `hash_char`.
fn sample_plan(
    family_id: FamilyId,
    strategy: Strategy,
    extra_budget_source: domain::debt::ExtraBudgetSource,
    hash_char: &str,
    generated_at: DateTime<Utc>,
) -> Result<RepaymentPlan> {
    let eur = CurrencyCode::try_new("EUR")?;
    let budget = NonNegativeMoney::new(dec(5_000, 2), eur.clone())?;
    let result = RepaymentPlanCalculator::simulate(&RepaymentPlanInput {
        strategy,
        plan_currency: eur.clone(),
        start_month: YearMonth::from_ym(2027, 1)?,
        extra_budget: budget.clone(),
        loans: vec![PlanLoanInput {
            loan_id: LoanId::new_v4(),
            balance: NonNegativeMoney::new(dec(120_000, 2), eur.clone())?,
            annual_rate_fraction: dec(18, 2),
            minimum: NonNegativeMoney::new(dec(10_000, 2), eur)?,
            debt_service_cost: None,
            status: PlanLoanStatus::Active,
        }],
    })?;
    let hash = PortfolioHash::try_from_hex(&hash_char.repeat(64))?;
    Ok(RepaymentPlan::generate_at(
        family_id,
        budget,
        extra_budget_source,
        hash,
        result,
        generated_at,
    )?)
}

async fn system_kind_by_code(
    repo: &DsqlLoanKindRepository,
    fid: FamilyId,
    code: &str,
) -> Result<LoanKind> {
    repo.list_for_family(fid, false)
        .await?
        .into_iter()
        .find(|kind| kind.is_system() && kind.code() == code)
        .with_context(|| format!("system kind {code} missing"))
}

async fn seed_card(
    repo: &DsqlPaymentAccountRepository,
    family_id: FamilyId,
    owner: FamilyActor,
    name: &str,
    opening: Decimal,
) -> Result<PaymentAccount> {
    let eur = CurrencyCode::try_new("EUR")?;
    let (account, _) = PaymentAccount::register_at(
        RegisterAccountParams {
            family_id,
            actor: owner,
            owner_member_id: owner.member_id(),
            name: AccountName::try_new(name)?,
            kind: AccountKind::CreditCard,
            currency: eur.clone(),
            opening_balance: SignedMoney::new(opening, eur),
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

/// Records a `100.00 EUR` principal-only payment into the loan's linked card (`LN-26`).
async fn record_linked_pg_payment(
    repo: &DsqlLoanRepository,
    family_id: FamilyId,
    loan_id: LoanId,
    actor: FamilyActor,
    source_account_id: AccountId,
) -> Result<domain::debt::LoanPayment> {
    let eur = CurrencyCode::try_new("EUR")?;
    let amount = PositiveMoney::new(dec(10_000, 2), eur.clone())?;
    let principal_portion = NonNegativeMoney::new(dec(10_000, 2), eur.clone())?;
    let interest_portion = NonNegativeMoney::new(dec(0, 2), eur)?;
    let idempotency_key = Uuid::new_v4();
    let paid_date = d(2026, 12, 15);
    let expected = LoanPaymentIdempotencyPayload {
        loan_id,
        recorded_by: actor.member_id(),
        source_account_id,
        paid_date,
        amount: amount.clone(),
        source_amount: None,
        principal_portion: principal_portion.clone(),
        interest_portion: interest_portion.clone(),
        purpose: PaymentPurpose::Extra,
    };
    let params = RecordLoanPaymentParams {
        actor,
        paid_date,
        amount,
        principal_portion,
        interest_portion,
        purpose: PaymentPurpose::Extra,
        idempotency_key,
        source_amount: None,
    };
    let (outcome, _) = repo
        .record_payment(
            family_id,
            loan_id,
            source_account_id,
            idempotency_key,
            &expected,
            move |loan, payer, linked_card, latest_paid_date| {
                let card =
                    linked_card.ok_or(DomainError::Debt(DebtError::LoanNotLinked { loan_id }))?;
                loan.record_linked_payment_at(
                    params.clone(),
                    payer,
                    card,
                    latest_paid_date,
                    pay_now(),
                )
            },
        )
        .await?;
    let (RecordLoanPaymentOutcome::Created(p) | RecordLoanPaymentOutcome::Replayed(p)) = outcome;
    Ok(p)
}

async fn ledger_attempts(pool: &PgPool, payment_id: Uuid) -> Result<i16> {
    Ok(
        sqlx::query_scalar("SELECT ledger_attempts FROM debt_loan_payments WHERE id = $1")
            .bind(payment_id)
            .fetch_one(pool)
            .await?,
    )
}

/// Writes the ledger `loan_payment` row for `payment` (as `ledger_events` does, `LD-28` key).
async fn ledgerize(pool: &PgPool, payment: &domain::debt::LoanPayment) -> Result<TransactionId> {
    let repo = DsqlTransactionRepository::new(pool.clone());
    let destination_id = payment.destination_account_id();
    let expected = TransactionIdempotencyPayload {
        recorded_by: payment.recorded_by(),
        kind: TransactionKind::LoanPayment,
        amount: payment.amount().clone(),
        destination_amount: None,
        source_account_id: Some(payment.source_account_id()),
        destination_account_id: destination_id,
        category_id: None,
        tags: Vec::new(),
        description: None,
        occurred_at: loan_payment_occurred_at(payment.paid_date()),
    };
    let key = derive_loan_payment_idempotency_key(payment.family_id(), payment.id());
    let source_id = payment.source_account_id();
    let (outcome, _) = repo
        .record(
            payment.family_id(),
            key,
            &expected,
            Some(source_id),
            destination_id,
            None,
            |ctx| {
                let source_account =
                    ctx.source_account
                        .as_ref()
                        .ok_or(DomainError::AccountNotFound {
                            account_id: source_id,
                        })?;
                Transaction::record_loan_payment_at(
                    RecordLoanPaymentTxParams {
                        family_id: payment.family_id(),
                        payment_id: payment.id(),
                        recorded_by: payment.recorded_by(),
                        source_account,
                        destination_account: ctx.destination_account.as_ref(),
                        paid_date: payment.paid_date(),
                        amount: payment.amount().clone(),
                        source_amount: payment.source_amount().cloned(),
                        description: None,
                    },
                    pay_now(),
                )
            },
        )
        .await?;
    let (RecordOutcome::Created(tx) | RecordOutcome::Replayed(tx)) = outcome;
    Ok(tx.id())
}

/// Fixed clock shift so fixed 2026/2027 `paid_date` values stay within `LN-50`'s upper bound.
fn pay_now() -> DateTime<Utc> {
    (Utc::now() + Duration::days(400)).trunc_subsecs(6)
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
    let now = Utc::now().trunc_subsecs(6) + Duration::seconds(offset_secs);
    let params = register_params(fid, actor, raw_name)?;
    let (loan, _) = Loan::register_at(params, kind, now)?;
    repo.insert_new(&loan).await?;
    Ok(loan)
}

fn register_params(
    fid: FamilyId,
    actor: FamilyActor,
    raw_name: &str,
) -> Result<RegisterLoanParams> {
    let eur = CurrencyCode::try_new("EUR")?;
    let date = NaiveDate::from_ymd_opt(2026, 12, 15).context("valid date")?;
    Ok(RegisterLoanParams {
        family_id: fid,
        actor,
        name: LoanName::try_new(raw_name)?,
        lender: Some(LenderName::try_new("maib")?),
        principal: PositiveMoney::new(Decimal::new(1_000_000, 2), eur.clone())?,
        current_balance: Some(PositiveMoney::new(Decimal::new(750_000, 2), eur.clone())?),
        annual_interest_rate: AnnualInterestRate::from_percent_str("24.99")?,
        monthly_payment: PositiveMoney::new(Decimal::new(25_000, 2), eur)?,
        next_payment_date: date,
        payment_due_day: None,
        opened_date: date,
        expected_payoff_date: None,
    })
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
        payment_due_day: None,
        expected_payoff_date: None,
        status: LoanStatus::Paused,
        current_balance: None,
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
    seed_account_in(repo, family_id, owner, name, "EUR").await
}

async fn seed_account_in(
    repo: &DsqlPaymentAccountRepository,
    family_id: FamilyId,
    owner: FamilyActor,
    name: &str,
    currency: &str,
) -> Result<PaymentAccount> {
    let code = CurrencyCode::try_new(currency)?;
    let (account, _) = PaymentAccount::register_at(
        RegisterAccountParams {
            family_id,
            actor: owner,
            owner_member_id: owner.member_id(),
            name: AccountName::try_new(name)?,
            kind: AccountKind::BankAccount,
            currency: code.clone(),
            opening_balance: SignedMoney::zero(code),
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
    paid_date: NaiveDate,
    idempotency_key: Uuid,
) -> Result<(RecordLoanPaymentOutcome, Vec<domain::events::DomainEvent>), DomainError> {
    let payment = PgPayment {
        total_amt,
        principal_amt,
        interest_amt,
        paid_date,
        ..PgPayment::standard(
            family_id,
            loan_id,
            actor,
            source_account_id,
            idempotency_key,
        )
    };
    record_pg_payment(repo, payment).await
}

/// One `POST /loans/{id}/payments` attempt against the PostgreSQL-backed repository.
struct PgPayment {
    family_id: FamilyId,
    loan_id: LoanId,
    actor: FamilyActor,
    source_account_id: AccountId,
    total_amt: Decimal,
    principal_amt: Decimal,
    interest_amt: Decimal,
    paid_date: NaiveDate,
    purpose: PaymentPurpose,
    idempotency_key: Uuid,
    /// What left a payer in another currency (`LN-55`).
    source_amount: Option<PositiveMoney>,
}

impl PgPayment {
    /// `2500.00 = 2400.00 + 100.00 EUR` installment paid on `2026-12-15`.
    fn standard(
        family_id: FamilyId,
        loan_id: LoanId,
        actor: FamilyActor,
        source_account_id: AccountId,
        idempotency_key: Uuid,
    ) -> Self {
        Self {
            family_id,
            loan_id,
            actor,
            source_account_id,
            total_amt: dec(250_000, 2),
            principal_amt: dec(240_000, 2),
            interest_amt: dec(10_000, 2),
            paid_date: d(2026, 12, 15),
            purpose: PaymentPurpose::Installment,
            idempotency_key,
            source_amount: None,
        }
    }
}

async fn record_pg_payment(
    repo: &DsqlLoanRepository,
    p: PgPayment,
) -> Result<(RecordLoanPaymentOutcome, Vec<domain::events::DomainEvent>), DomainError> {
    let eur = CurrencyCode::try_new("EUR")?;
    let amount = PositiveMoney::new(p.total_amt, eur.clone())?;
    let principal_portion = NonNegativeMoney::new(p.principal_amt, eur.clone())?;
    let interest_portion = NonNegativeMoney::new(p.interest_amt, eur)?;
    let expected = LoanPaymentIdempotencyPayload {
        loan_id: p.loan_id,
        recorded_by: p.actor.member_id(),
        source_account_id: p.source_account_id,
        paid_date: p.paid_date,
        amount: amount.clone(),
        source_amount: p.source_amount.clone(),
        principal_portion: principal_portion.clone(),
        interest_portion: interest_portion.clone(),
        purpose: p.purpose,
    };
    let params = RecordLoanPaymentParams {
        actor: p.actor,
        paid_date: p.paid_date,
        amount,
        principal_portion,
        interest_portion,
        purpose: p.purpose,
        idempotency_key: p.idempotency_key,
        source_amount: p.source_amount,
    };
    repo.record_payment(
        p.family_id,
        p.loan_id,
        p.source_account_id,
        p.idempotency_key,
        &expected,
        move |loan, payer, _linked_card, latest_paid_date| {
            loan.record_payment_at(params.clone(), payer, latest_paid_date, pay_now())
        },
    )
    .await
}
