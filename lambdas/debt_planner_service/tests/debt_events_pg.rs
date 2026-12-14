//! Layer 2a integration & offline SQS/sweep tests for `debt_events` (`LN-21`, `LN-31`,
//! `LN-48`, `LN-51`).
//!
//! Run offline unit tests:
//! `cargo test -p debt_planner_service --test debt_events_pg`
//! Run Docker PG16 tests:
//! `cargo test -p debt_planner_service --test debt_events_pg -- --ignored`

use std::collections::BTreeSet;

use anyhow::{Context, Result};
use aws_lambda_events::event::sqs::{SqsBatchResponse, SqsEvent, SqsMessage};
use chrono::{DateTime, Duration, NaiveDate, SubsecRound, Utc};
use rust_decimal::Decimal;
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgPoolOptions};
use testcontainers_modules::{
    postgres::Postgres,
    testcontainers::{ContainerAsync, ImageExt, runners::AsyncRunner},
};
use uuid::Uuid;

use debt_planner_service::events::{
    DebtEventConsumer, JobKind, Ports, ScheduledJob, WorkerInput, handle, handle_sqs_batch,
    parse_input, run_reconciliation_sweep,
};
use domain::{
    accounts::{
        AccountKind, AccountName, AccountSnapshotRepository, PaymentAccount,
        PaymentAccountRepository, RegisterAccountParams, derive_current_balance,
    },
    debt::{
        AnnualInterestRate, DebtError, DebtEvent, LedgerSweepClaim, LenderName, Loan, LoanKind,
        LoanKindRepository, LoanName, LoanPaymentIdempotencyPayload, LoanPaymentListFilter,
        LoanRepository, PaymentPurpose, PendingLedgerizationPayment, RecordLoanPaymentOutcome,
        RecordLoanPaymentParams, RegisterLoanParams,
    },
    errors::DomainError,
    events::DomainEvent,
    family::{Family, FamilyName, FamilyRepository, MemberDisplayName},
    ledger::{AccountAccess, LedgerEvent},
    shared_kernel::{
        AccountId, CurrencyCode, FamilyActor, FamilyId, LoanId, LoanKindId, LoanPaymentId,
        MemberId, NonNegativeMoney, PositiveMoney, Role, SignedMoney, TransactionId, UserId,
    },
};
use infrastructure::{
    db::{
        migrations::run_postgres_migrations,
        seed::{SYSTEM_LOAN_KINDS, seed_system_loan_kinds},
    },
    events::SpyPublisher,
    repositories::{
        DsqlAccountSnapshotRepository, DsqlFamilyRepository, DsqlLoanKindRepository,
        DsqlLoanRepository, DsqlPaymentAccountRepository, DsqlTransactionRepository,
    },
};

struct EmptyLoanRepo {
    fail_link: bool,
}

impl LoanRepository for EmptyLoanRepo {
    async fn find_by_id(
        &self,
        _family_id: FamilyId,
        _loan_id: LoanId,
    ) -> Result<Option<domain::debt::LoanWithKind>, DomainError> {
        Ok(None)
    }

    async fn list_for_family(
        &self,
        _family_id: FamilyId,
        _include_deleted: bool,
    ) -> Result<Vec<domain::debt::LoanWithKind>, DomainError> {
        Ok(Vec::new())
    }

    async fn insert_new(&self, _loan: &Loan) -> Result<(), DomainError> {
        Ok(())
    }

    async fn register_linked<F>(
        &self,
        _family_id: FamilyId,
        account_id: AccountId,
        _op: F,
    ) -> Result<(Loan, Vec<DomainEvent>), DomainError>
    where
        F: Fn(&AccountAccess) -> Result<(Loan, Vec<DomainEvent>), DomainError> + Send + Sync,
    {
        Err(DomainError::AccountNotFound { account_id })
    }

    async fn link_account<F>(
        &self,
        _family_id: FamilyId,
        loan_id: LoanId,
        _account_id: AccountId,
        _op: F,
    ) -> Result<domain::shared_kernel::Updated<Loan>, DomainError>
    where
        F: Fn(&mut Loan, &AccountAccess) -> Result<Vec<DomainEvent>, DomainError> + Send + Sync,
    {
        Err(DomainError::Debt(DebtError::LoanNotFound { loan_id }))
    }

    async fn update<T, F>(
        &self,
        _family_id: FamilyId,
        loan_id: LoanId,
        _op: F,
    ) -> Result<domain::shared_kernel::Updated<T>, DomainError>
    where
        T: Send,
        F: Fn(&mut Loan) -> Result<(T, Vec<DomainEvent>), DomainError> + Send + Sync,
    {
        Err(DomainError::Debt(DebtError::LoanNotFound { loan_id }))
    }

    async fn record_payment<F>(
        &self,
        _family_id: FamilyId,
        loan_id: LoanId,
        _source_account_id: AccountId,
        _idempotency_key: Uuid,
        _expected: &LoanPaymentIdempotencyPayload,
        _op: F,
    ) -> Result<(RecordLoanPaymentOutcome, Vec<DomainEvent>), DomainError>
    where
        F: Fn(
                &mut Loan,
                &AccountAccess,
                Option<&domain::debt::LinkedCard>,
                Option<NaiveDate>,
            ) -> Result<(domain::debt::LoanPayment, Vec<DomainEvent>), DomainError>
            + Send
            + Sync,
    {
        Err(DomainError::Debt(DebtError::LoanNotFound { loan_id }))
    }

    async fn list_payments_keyset(
        &self,
        _family_id: FamilyId,
        _loan_id: LoanId,
        _filter: &LoanPaymentListFilter,
    ) -> Result<Vec<domain::debt::LoanPayment>, DomainError> {
        Ok(Vec::new())
    }

    async fn link_payment_transaction(
        &self,
        _family_id: FamilyId,
        _payment_id: LoanPaymentId,
        _transaction_id: TransactionId,
    ) -> Result<(), DomainError> {
        if self.fail_link {
            return Err(DomainError::Internal {
                message: "simulated link failure".to_owned(),
            });
        }
        Ok(())
    }

    async fn claim_pending_ledgerization(
        &self,
        _now: DateTime<Utc>,
        _created_before: DateTime<Utc>,
        _limit: u32,
    ) -> Result<LedgerSweepClaim<PendingLedgerizationPayment>, DomainError> {
        Ok(empty_claim())
    }

    async fn reverse_payment<F>(
        &self,
        _family_id: FamilyId,
        loan_id: LoanId,
        _payment_id: LoanPaymentId,
        _op: F,
    ) -> Result<(domain::debt::LoanPayment, Vec<DomainEvent>), DomainError>
    where
        F: Fn(
                &mut Loan,
                &mut domain::debt::LoanPayment,
                Option<LoanPaymentId>,
                &AccountAccess,
            ) -> Result<Vec<DomainEvent>, DomainError>
            + Send
            + Sync,
    {
        Err(DomainError::Debt(DebtError::LoanNotFound { loan_id }))
    }

    async fn link_payment_reversal_transaction(
        &self,
        _family_id: FamilyId,
        _payment_id: LoanPaymentId,
        _reversal_transaction_id: TransactionId,
    ) -> Result<(), DomainError> {
        if self.fail_link {
            return Err(DomainError::Internal {
                message: "simulated reversal link failure".to_owned(),
            });
        }
        Ok(())
    }

    async fn claim_pending_reversal_ledgerization(
        &self,
        _now: DateTime<Utc>,
        _reversed_before: DateTime<Utc>,
        _limit: u32,
    ) -> Result<LedgerSweepClaim<domain::debt::LoanPayment>, DomainError> {
        Ok(empty_claim())
    }
}

fn empty_claim<T>() -> LedgerSweepClaim<T> {
    LedgerSweepClaim {
        republish: Vec::new(),
        newly_failed: Vec::new(),
    }
}

#[test]
fn parse_input_routes_scheduled_job_vs_sqs_batch() {
    let job_input = parse_input(json!({ "job": "reconciliation_sweep" })).unwrap();
    assert!(matches!(
        job_input,
        WorkerInput::Job(ScheduledJob {
            job: JobKind::ReconciliationSweep
        })
    ));

    let sqs_input = parse_input(json!({ "Records": [] })).unwrap();
    assert!(matches!(sqs_input, WorkerInput::Sqs(_)));
}

#[tokio::test]
async fn debt_events_acknowledges_unrelated_events_and_reports_malformed_or_link_failures() {
    let ok_repo = EmptyLoanRepo { fail_link: false };
    let consumer = DebtEventConsumer { loans: &ok_repo };
    let unrelated = DomainEvent::Debt(DebtEvent::LoanPaidOff {
        family_id: FamilyId::new_v4(),
        loan_id: LoanId::new_v4(),
        occurred_at: Utc::now(),
    });
    assert!(consumer.handle_event(&unrelated).await.is_ok());

    let sqs = sqs_event(vec![
        sqs_record("ok-unrelated", &eventbridge_envelope(&unrelated)),
        sqs_record("bad-json", "not-json"),
    ]);
    let res = handle_sqs_batch(&ok_repo, &sqs).await;
    let failed: Vec<&str> = res
        .batch_item_failures
        .iter()
        .map(|item| item.item_identifier.as_str())
        .collect();
    assert_eq!(failed, vec!["bad-json"]);

    let failing_repo = EmptyLoanRepo { fail_link: true };
    let ledgerized = DomainEvent::Ledger(LedgerEvent::LoanPaymentLedgerized {
        family_id: FamilyId::new_v4(),
        payment_id: LoanPaymentId::now_v7(),
        transaction_id: TransactionId::now_v7(),
        occurred_at: Utc::now(),
    });
    let rev_ledgerized = DomainEvent::Ledger(LedgerEvent::LoanPaymentReversalLedgerized {
        family_id: FamilyId::new_v4(),
        payment_id: LoanPaymentId::now_v7(),
        reversal_transaction_id: TransactionId::now_v7(),
        amendment_of_id: TransactionId::now_v7(),
        source_account_id: None,
        destination_account_id: Some(AccountId::new_v4()),
        amount: PositiveMoney::new(
            Decimal::new(25_000, 2),
            CurrencyCode::try_new("EUR").unwrap(),
        )
        .unwrap(),
        original_occurred_at: Utc::now(),
        reversed_by: MemberId::new_v4(),
        occurred_at: Utc::now(),
    });
    let link_sqs = sqs_event(vec![
        sqs_record("ok-unrelated", &eventbridge_envelope(&unrelated)),
        sqs_record("link-fail", &eventbridge_envelope(&ledgerized)),
        sqs_record("rev-link-fail", &eventbridge_envelope(&rev_ledgerized)),
    ]);
    let fail_res = handle_sqs_batch(&failing_repo, &link_sqs).await;
    let link_failed: Vec<&str> = fail_res
        .batch_item_failures
        .iter()
        .map(|item| item.item_identifier.as_str())
        .collect();
    assert_eq!(link_failed, vec!["link-fail", "rev-link-fail"]);
}

struct PendingReversalStubRepo {
    pending: Vec<domain::debt::LoanPayment>,
}

impl LoanRepository for PendingReversalStubRepo {
    async fn find_by_id(
        &self,
        _family_id: FamilyId,
        _loan_id: LoanId,
    ) -> Result<Option<domain::debt::LoanWithKind>, DomainError> {
        Ok(None)
    }

    async fn list_for_family(
        &self,
        _family_id: FamilyId,
        _include_deleted: bool,
    ) -> Result<Vec<domain::debt::LoanWithKind>, DomainError> {
        Ok(Vec::new())
    }

    async fn insert_new(&self, _loan: &Loan) -> Result<(), DomainError> {
        Ok(())
    }

    async fn register_linked<F>(
        &self,
        _family_id: FamilyId,
        account_id: AccountId,
        _op: F,
    ) -> Result<(Loan, Vec<DomainEvent>), DomainError>
    where
        F: Fn(&AccountAccess) -> Result<(Loan, Vec<DomainEvent>), DomainError> + Send + Sync,
    {
        Err(DomainError::AccountNotFound { account_id })
    }

    async fn link_account<F>(
        &self,
        _family_id: FamilyId,
        loan_id: LoanId,
        _account_id: AccountId,
        _op: F,
    ) -> Result<domain::shared_kernel::Updated<Loan>, DomainError>
    where
        F: Fn(&mut Loan, &AccountAccess) -> Result<Vec<DomainEvent>, DomainError> + Send + Sync,
    {
        Err(DomainError::Debt(DebtError::LoanNotFound { loan_id }))
    }

    async fn update<T, F>(
        &self,
        _family_id: FamilyId,
        loan_id: LoanId,
        _op: F,
    ) -> Result<domain::shared_kernel::Updated<T>, DomainError>
    where
        T: Send,
        F: Fn(&mut Loan) -> Result<(T, Vec<DomainEvent>), DomainError> + Send + Sync,
    {
        Err(DomainError::Debt(DebtError::LoanNotFound { loan_id }))
    }

    async fn record_payment<F>(
        &self,
        _family_id: FamilyId,
        loan_id: LoanId,
        _source_account_id: AccountId,
        _idempotency_key: Uuid,
        _expected: &LoanPaymentIdempotencyPayload,
        _op: F,
    ) -> Result<(RecordLoanPaymentOutcome, Vec<DomainEvent>), DomainError>
    where
        F: Fn(
                &mut Loan,
                &AccountAccess,
                Option<&domain::debt::LinkedCard>,
                Option<NaiveDate>,
            ) -> Result<(domain::debt::LoanPayment, Vec<DomainEvent>), DomainError>
            + Send
            + Sync,
    {
        Err(DomainError::Debt(DebtError::LoanNotFound { loan_id }))
    }

    async fn list_payments_keyset(
        &self,
        _family_id: FamilyId,
        _loan_id: LoanId,
        _filter: &LoanPaymentListFilter,
    ) -> Result<Vec<domain::debt::LoanPayment>, DomainError> {
        Ok(Vec::new())
    }

    async fn link_payment_transaction(
        &self,
        _family_id: FamilyId,
        _payment_id: LoanPaymentId,
        _transaction_id: TransactionId,
    ) -> Result<(), DomainError> {
        Ok(())
    }

    async fn claim_pending_ledgerization(
        &self,
        _now: DateTime<Utc>,
        _created_before: DateTime<Utc>,
        _limit: u32,
    ) -> Result<LedgerSweepClaim<PendingLedgerizationPayment>, DomainError> {
        Ok(empty_claim())
    }

    async fn reverse_payment<F>(
        &self,
        _family_id: FamilyId,
        loan_id: LoanId,
        _payment_id: LoanPaymentId,
        _op: F,
    ) -> Result<(domain::debt::LoanPayment, Vec<DomainEvent>), DomainError>
    where
        F: Fn(
                &mut Loan,
                &mut domain::debt::LoanPayment,
                Option<LoanPaymentId>,
                &AccountAccess,
            ) -> Result<Vec<DomainEvent>, DomainError>
            + Send
            + Sync,
    {
        Err(DomainError::Debt(DebtError::LoanNotFound { loan_id }))
    }

    async fn link_payment_reversal_transaction(
        &self,
        _family_id: FamilyId,
        _payment_id: LoanPaymentId,
        _reversal_transaction_id: TransactionId,
    ) -> Result<(), DomainError> {
        Ok(())
    }

    async fn claim_pending_reversal_ledgerization(
        &self,
        _now: DateTime<Utc>,
        reversed_before: DateTime<Utc>,
        _limit: u32,
    ) -> Result<LedgerSweepClaim<domain::debt::LoanPayment>, DomainError> {
        Ok(LedgerSweepClaim {
            republish: self
                .pending
                .iter()
                .filter(|p| p.reversed_at().is_some_and(|ts| ts <= reversed_before))
                .cloned()
                .collect(),
            newly_failed: Vec::new(),
        })
    }
}

#[tokio::test]
async fn ln_31_offline_sweep_republishes_pending_reversals_and_counts_stale() -> Result<()> {
    let eur = CurrencyCode::try_new("EUR")?;
    let now = Utc::now().trunc_subsecs(6);
    let rev_11m = domain::debt::LoanPayment::reconstitute(domain::debt::LoanPaymentParams {
        id: LoanPaymentId::now_v7(),
        loan_id: LoanId::new_v4(),
        family_id: FamilyId::new_v4(),
        source_account_id: AccountId::new_v4(),
        destination_account_id: None,
        recorded_by: MemberId::new_v4(),
        paid_date: NaiveDate::from_ymd_opt(2026, 12, 10).context("date")?,
        amount: PositiveMoney::new(Decimal::new(25_000, 2), eur.clone())?,
        source_amount: None,
        principal_portion: NonNegativeMoney::new(Decimal::new(24_000, 2), eur.clone())?,
        interest_portion: NonNegativeMoney::new(Decimal::new(1_000, 2), eur.clone())?,
        remaining_balance: NonNegativeMoney::new(Decimal::new(76_000, 2), eur.clone())?,
        purpose: PaymentPurpose::Installment,
        prev_next_payment_date: NaiveDate::from_ymd_opt(2026, 12, 15).context("date")?,
        prev_payment_due_day: 15,
        linked_transaction_id: Some(TransactionId::now_v7()),
        idempotency_key: Uuid::new_v4(),
        created_at: now - Duration::minutes(30),
        reversed_at: Some(now - Duration::minutes(11)),
        reversed_by: Some(MemberId::new_v4()),
        reversal_transaction_id: None,
        ledger_attempts: 0,
        ledger_failed_at: None,
    });
    let rev_65m = domain::debt::LoanPayment::reconstitute(domain::debt::LoanPaymentParams {
        id: LoanPaymentId::now_v7(),
        loan_id: rev_11m.loan_id(),
        family_id: rev_11m.family_id(),
        source_account_id: rev_11m.source_account_id(),
        destination_account_id: None,
        recorded_by: rev_11m.recorded_by(),
        paid_date: rev_11m.paid_date(),
        amount: rev_11m.amount().clone(),
        source_amount: None,
        principal_portion: rev_11m.principal_portion().clone(),
        interest_portion: rev_11m.interest_portion().clone(),
        remaining_balance: rev_11m.remaining_balance().clone(),
        purpose: rev_11m.purpose(),
        prev_next_payment_date: rev_11m.prev_next_payment_date(),
        prev_payment_due_day: rev_11m.prev_payment_due_day(),
        ledger_attempts: 0,
        ledger_failed_at: None,
        linked_transaction_id: Some(TransactionId::now_v7()),
        idempotency_key: Uuid::new_v4(),
        created_at: now - Duration::minutes(90),
        reversed_at: Some(now - Duration::minutes(65)),
        reversed_by: rev_11m.reversed_by(),
        reversal_transaction_id: None,
    });
    let rev_3m = domain::debt::LoanPayment::reconstitute(domain::debt::LoanPaymentParams {
        id: LoanPaymentId::now_v7(),
        loan_id: rev_11m.loan_id(),
        family_id: rev_11m.family_id(),
        source_account_id: rev_11m.source_account_id(),
        destination_account_id: None,
        recorded_by: rev_11m.recorded_by(),
        paid_date: rev_11m.paid_date(),
        amount: rev_11m.amount().clone(),
        source_amount: None,
        principal_portion: rev_11m.principal_portion().clone(),
        interest_portion: rev_11m.interest_portion().clone(),
        remaining_balance: rev_11m.remaining_balance().clone(),
        purpose: rev_11m.purpose(),
        prev_next_payment_date: rev_11m.prev_next_payment_date(),
        prev_payment_due_day: rev_11m.prev_payment_due_day(),
        ledger_attempts: 0,
        ledger_failed_at: None,
        linked_transaction_id: Some(TransactionId::now_v7()),
        idempotency_key: Uuid::new_v4(),
        created_at: now - Duration::minutes(20),
        reversed_at: Some(now - Duration::minutes(3)),
        reversed_by: rev_11m.reversed_by(),
        reversal_transaction_id: None,
    });

    let repo = PendingReversalStubRepo {
        pending: vec![rev_11m.clone(), rev_65m.clone(), rev_3m],
    };
    let spy = SpyPublisher::new();
    let report = run_reconciliation_sweep(&repo, &spy, now).await?;
    let expected: BTreeSet<LoanPaymentId> = [rev_11m.id(), rev_65m.id()].into_iter().collect();
    let actual: BTreeSet<LoanPaymentId> = report
        .republished_reversal_payment_ids
        .iter()
        .copied()
        .collect();
    assert_eq!(actual, expected);
    assert_eq!(report.pending_count, 2);
    assert_eq!(report.stale_count, 1);
    assert_eq!(spy.events().await.len(), 2);
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p debt_planner_service --test debt_events_pg -- --ignored)"]
async fn ln_48_debt_events_links_transaction_idempotently_and_keeps_first_link() -> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let fam_repo = DsqlFamilyRepository::new(pool.clone());
    let kind_repo = DsqlLoanKindRepository::new(pool.clone());
    let acct_repo = DsqlPaymentAccountRepository::new(pool.clone());
    let loan_repo = DsqlLoanRepository::new(pool.clone());
    let tx_repo = DsqlTransactionRepository::new(pool.clone());

    let (family_id, owner) = seed_family(&fam_repo, "Link Test Family").await?;
    let kind = system_mortgage(&kind_repo, family_id).await?;
    let account = seed_eur_account(&acct_repo, family_id, owner, "Checking", 100_000).await?;
    let loan = seed_loan(&loan_repo, family_id, owner, &kind, "Mortgage").await?;

    let (payment, events) = record_eur_payment(
        &loan_repo,
        family_id,
        loan.id(),
        owner,
        account.id(),
        NaiveDate::from_ymd_opt(2026, 12, 10).context("valid date")?,
        25_000,
        24_000,
        1_000,
    )
    .await?;
    assert!(payment.linked_transaction_id().is_none());
    assert_eq!(payment.ledger_status(), "pending");

    let recorded_event = events
        .into_iter()
        .find(|e| matches!(e, DomainEvent::Debt(DebtEvent::LoanPaymentRecorded { .. })))
        .context("LoanPaymentRecorded emitted")?;
    let ledger_spy = SpyPublisher::new();
    let ledger_sqs = sqs_event(vec![sqs_record(
        "to-ledger",
        &eventbridge_envelope(&recorded_event),
    )]);
    let ledger_res =
        ledger_service::events::handle_sqs_batch(&tx_repo, &ledger_spy, &ledger_sqs, Utc::now())
            .await;
    assert!(ledger_res.batch_item_failures.is_empty());

    let ledgerized_t1 = ledger_spy
        .events()
        .await
        .into_iter()
        .find(|e| {
            matches!(
                e,
                DomainEvent::Ledger(LedgerEvent::LoanPaymentLedgerized { .. })
            )
        })
        .context("LoanPaymentLedgerized emitted")?;
    let t1 = match ledgerized_t1 {
        DomainEvent::Ledger(LedgerEvent::LoanPaymentLedgerized { transaction_id, .. }) => {
            transaction_id
        }
        _ => unreachable!(),
    };
    let t2 = TransactionId::now_v7();
    let ledgerized_t2 = DomainEvent::Ledger(LedgerEvent::LoanPaymentLedgerized {
        family_id,
        payment_id: payment.id(),
        transaction_id: t2,
        occurred_at: Utc::now().trunc_subsecs(6),
    });

    for (idx, event) in [&ledgerized_t1, &ledgerized_t1, &ledgerized_t2]
        .into_iter()
        .enumerate()
    {
        let sqs = sqs_event(vec![sqs_record(
            &format!("debt-msg-{idx}"),
            &eventbridge_envelope(event),
        )]);
        let batch_res = handle_sqs_batch(&loan_repo, &sqs).await;
        assert!(
            batch_res.batch_item_failures.is_empty(),
            "LN-48: delivery {idx} must be acknowledged"
        );
    }

    let payments = loan_repo
        .list_payments_keyset(
            family_id,
            loan.id(),
            &LoanPaymentListFilter {
                cursor: None,
                fetch_limit: 10,
            },
        )
        .await?;
    assert_eq!(payments.len(), 1);
    assert_eq!(payments[0].linked_transaction_id(), Some(t1));
    assert_eq!(payments[0].ledger_status(), "ledgerized");
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p debt_planner_service --test debt_events_pg -- --ignored)"]
async fn ln_21_reconciliation_sweep_republishes_eligible_pending_and_counts_stale() -> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let fam_repo = DsqlFamilyRepository::new(pool.clone());
    let kind_repo = DsqlLoanKindRepository::new(pool.clone());
    let acct_repo = DsqlPaymentAccountRepository::new(pool.clone());
    let loan_repo = DsqlLoanRepository::new(pool.clone());
    let tx_repo = DsqlTransactionRepository::new(pool.clone());

    let (family_id, owner) = seed_family(&fam_repo, "Sweep Test Family").await?;
    let kind = system_mortgage(&kind_repo, family_id).await?;
    let account = seed_eur_account(&acct_repo, family_id, owner, "Checking", 500_000).await?;
    let loan = seed_loan(&loan_repo, family_id, owner, &kind, "Auto Loan").await?;
    let paid_date = NaiveDate::from_ymd_opt(2026, 12, 10).context("valid date")?;

    let (p1, _) = record_eur_payment(
        &loan_repo,
        family_id,
        loan.id(),
        owner,
        account.id(),
        paid_date,
        10_000,
        9_000,
        1_000,
    )
    .await?;
    let (p2, _) = record_eur_payment(
        &loan_repo,
        family_id,
        loan.id(),
        owner,
        account.id(),
        paid_date,
        10_000,
        9_000,
        1_000,
    )
    .await?;
    let (p3, p3_events) = record_eur_payment(
        &loan_repo,
        family_id,
        loan.id(),
        owner,
        account.id(),
        paid_date,
        10_000,
        9_000,
        1_000,
    )
    .await?;
    let (p4, _) = record_eur_payment(
        &loan_repo,
        family_id,
        loan.id(),
        owner,
        account.id(),
        paid_date,
        10_000,
        9_000,
        1_000,
    )
    .await?;
    let (p5, _) = record_eur_payment(
        &loan_repo,
        family_id,
        loan.id(),
        owner,
        account.id(),
        paid_date,
        10_000,
        9_000,
        1_000,
    )
    .await?;

    // Ledgerize & link P3 so the sweep skips linked rows even when old.
    let p3_recorded = p3_events
        .into_iter()
        .find(|e| matches!(e, DomainEvent::Debt(DebtEvent::LoanPaymentRecorded { .. })))
        .context("P3 event")?;
    let ledger_spy = SpyPublisher::new();
    let _ = ledger_service::events::handle_sqs_batch(
        &tx_repo,
        &ledger_spy,
        &sqs_event(vec![sqs_record(
            "p3-rec",
            &eventbridge_envelope(&p3_recorded),
        )]),
        Utc::now(),
    )
    .await;
    let p3_ledgerized = ledger_spy
        .events()
        .await
        .into_iter()
        .find(|e| {
            matches!(
                e,
                DomainEvent::Ledger(LedgerEvent::LoanPaymentLedgerized { .. })
            )
        })
        .context("P3 ledgerized")?;
    let _ = handle_sqs_batch(
        &loan_repo,
        &sqs_event(vec![sqs_record(
            "p3-link",
            &eventbridge_envelope(&p3_ledgerized),
        )]),
    )
    .await;

    let now = Utc::now().trunc_subsecs(6);
    set_payment_created_at(&pool, p1.id(), now - Duration::minutes(11)).await?;
    set_payment_created_at(&pool, p2.id(), now - Duration::minutes(5)).await?;
    set_payment_created_at(&pool, p3.id(), now - Duration::minutes(60)).await?;
    set_payment_created_at(&pool, p4.id(), now - Duration::minutes(11)).await?;
    set_payment_reversed(
        &pool,
        p4.id(),
        now - Duration::minutes(2),
        owner.member_id(),
    )
    .await?;
    set_payment_created_at(&pool, p5.id(), now - Duration::minutes(65)).await?;

    let sweep_spy = SpyPublisher::new();
    let report = run_reconciliation_sweep(&loan_repo, &sweep_spy, now).await?;

    let actual_ids: BTreeSet<LoanPaymentId> =
        report.republished_payment_ids.iter().copied().collect();
    let expected_ids: BTreeSet<LoanPaymentId> = [p1.id(), p4.id(), p5.id()].into_iter().collect();
    assert_eq!(
        actual_ids, expected_ids,
        "LN-21: sweep selects only >=10m unlinked rows (including reversed)"
    );
    assert_eq!(report.pending_count, 3);
    assert_eq!(report.stale_count, 1, "LN-21: only P5 is > 1h stale");
    assert!(report.failed_payment_ids.is_empty());
    for republished in [p1.id(), p4.id(), p5.id()] {
        assert_eq!(
            bookkeeping(&pool, republished).await?,
            (1, Some(now), None),
            "LN-21: each republish increments ledger_attempts and stamps last_republished_at"
        );
    }
    assert_eq!(bookkeeping(&pool, p2.id()).await?, (0, None, None));
    assert_eq!(bookkeeping(&pool, p3.id()).await?, (0, None, None));

    let republished = sweep_spy.events().await;
    assert_eq!(republished.len(), 3);
    let published_ids: BTreeSet<LoanPaymentId> = republished
        .iter()
        .filter_map(|e| match e {
            DomainEvent::Debt(DebtEvent::LoanPaymentRecorded {
                payment_id,
                loan_name,
                ..
            }) => {
                assert_eq!(loan_name.as_str(), "Auto Loan");
                Some(*payment_id)
            }
            _ => None,
        })
        .collect();
    assert_eq!(published_ids, expected_ids);
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p debt_planner_service --test debt_events_pg -- --ignored)"]
async fn end_to_end_loan_payment_ledgerization_and_lost_publish_sweep_updates_account_balance()
-> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let fam_repo = DsqlFamilyRepository::new(pool.clone());
    let kind_repo = DsqlLoanKindRepository::new(pool.clone());
    let acct_repo = DsqlPaymentAccountRepository::new(pool.clone());
    let snap_repo = DsqlAccountSnapshotRepository::new(pool.clone());
    let loan_repo = DsqlLoanRepository::new(pool.clone());
    let tx_repo = DsqlTransactionRepository::new(pool.clone());

    let (family_id, owner) = seed_family(&fam_repo, "E2E Choreography Family").await?;
    let kind = system_mortgage(&kind_repo, family_id).await?;
    let account = seed_eur_account(&acct_repo, family_id, owner, "Main Checking", 100_000).await?;
    let loan = seed_loan(&loan_repo, family_id, owner, &kind, "Home Mortgage").await?;

    // Step 1: Record loan payment in debt context and drop the initial EventBridge publish.
    let (payment, _dropped_events) = record_eur_payment(
        &loan_repo,
        family_id,
        loan.id(),
        owner,
        account.id(),
        NaiveDate::from_ymd_opt(2026, 12, 10).context("valid date")?,
        25_000,
        24_000,
        1_000,
    )
    .await?;
    assert_eq!(payment.ledger_status(), "pending");

    let initial_inputs = snap_repo
        .read_balance_inputs(family_id, account.id())
        .await?;
    let initial_balance = derive_current_balance(
        &account,
        initial_inputs.latest_snapshot.as_ref(),
        &initial_inputs.movements,
    )?;
    assert_eq!(initial_balance.amount(), Decimal::new(100_000, 2));

    // Step 2: Run reconciliation sweep 11 minutes later -> republishes LoanPaymentRecorded.
    let sweep_now = Utc::now().trunc_subsecs(6) + Duration::minutes(11);
    let debt_spy = SpyPublisher::new();
    let debt_ports = Ports {
        loans: &loan_repo,
        publisher: &debt_spy,
    };
    let sweep_out: Value = handle(
        &debt_ports,
        parse_input(json!({ "job": "reconciliation_sweep" }))?,
        sweep_now,
    )
    .await?;
    assert_eq!(sweep_out["pending_count"], 1);
    assert_eq!(sweep_out["stale_count"], 0);
    let recorded_event = debt_spy
        .events()
        .await
        .into_iter()
        .find(|e| matches!(e, DomainEvent::Debt(DebtEvent::LoanPaymentRecorded { .. })))
        .context("sweep republished LoanPaymentRecorded")?;

    // Step 3: ledger_events processes LoanPaymentRecorded -> creates loan_payment row + emits LoanPaymentLedgerized.
    let ledger_spy = SpyPublisher::new();
    let ledger_sqs = sqs_event(vec![sqs_record(
        "sweep-republished",
        &eventbridge_envelope(&recorded_event),
    )]);
    let ledger_res =
        ledger_service::events::handle_sqs_batch(&tx_repo, &ledger_spy, &ledger_sqs, sweep_now)
            .await;
    assert!(ledger_res.batch_item_failures.is_empty());

    let ledgerized_event = ledger_spy
        .events()
        .await
        .into_iter()
        .find(|e| {
            matches!(
                e,
                DomainEvent::Ledger(LedgerEvent::LoanPaymentLedgerized { .. })
            )
        })
        .context("ledger_events emitted LoanPaymentLedgerized")?;
    let expected_tx_id = match &ledgerized_event {
        DomainEvent::Ledger(LedgerEvent::LoanPaymentLedgerized { transaction_id, .. }) => {
            *transaction_id
        }
        _ => unreachable!(),
    };

    // Step 4: debt_events processes LoanPaymentLedgerized -> links linked_transaction_id.
    let link_val = handle(
        &debt_ports,
        WorkerInput::Sqs(sqs_event(vec![sqs_record(
            "ledgerized-msg",
            &eventbridge_envelope(&ledgerized_event),
        )])),
        sweep_now,
    )
    .await?;
    let batch_resp: SqsBatchResponse = serde_json::from_value(link_val)?;
    assert!(batch_resp.batch_item_failures.is_empty());

    let reloaded = loan_repo
        .list_payments_keyset(
            family_id,
            loan.id(),
            &LoanPaymentListFilter {
                cursor: None,
                fetch_limit: 10,
            },
        )
        .await?;
    assert_eq!(reloaded[0].linked_transaction_id(), Some(expected_tx_id));
    assert_eq!(reloaded[0].ledger_status(), "ledgerized");

    // Step 5: Derived payment account balance reflects the 250.00 EUR loan payment deduction.
    let updated_inputs = snap_repo
        .read_balance_inputs(family_id, account.id())
        .await?;
    let updated_balance = derive_current_balance(
        &account,
        updated_inputs.latest_snapshot.as_ref(),
        &updated_inputs.movements,
    )?;
    assert_eq!(updated_balance.amount(), Decimal::new(75_000, 2));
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

async fn seed_eur_account(
    repo: &DsqlPaymentAccountRepository,
    family_id: FamilyId,
    owner: FamilyActor,
    name: &str,
    opening_cents: i64,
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
            opening_balance: SignedMoney::new(Decimal::new(opening_cents, 2), eur),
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

async fn seed_loan(
    repo: &DsqlLoanRepository,
    family_id: FamilyId,
    actor: FamilyActor,
    kind: &LoanKind,
    raw_name: &str,
) -> Result<Loan> {
    let eur = CurrencyCode::try_new("EUR")?;
    let date = NaiveDate::from_ymd_opt(2026, 12, 15).context("valid date")?;
    let params = RegisterLoanParams {
        family_id,
        actor,
        name: LoanName::try_new(raw_name)?,
        lender: Some(LenderName::try_new("maib")?),
        principal: PositiveMoney::new(Decimal::new(1_000_000, 2), eur.clone())?,
        current_balance: Some(PositiveMoney::new(Decimal::new(500_000, 2), eur.clone())?),
        annual_interest_rate: AnnualInterestRate::from_percent_str("12.00")?,
        monthly_payment: PositiveMoney::new(Decimal::new(25_000, 2), eur)?,
        next_payment_date: date,
        payment_due_day: None,
        // LN-50: opened before the 2026-12-10 payments recorded by these tests.
        opened_date: NaiveDate::from_ymd_opt(2026, 11, 1).context("valid date")?,
        expected_payoff_date: None,
    };
    let (loan, _) = Loan::register_at(params, kind, Utc::now().trunc_subsecs(6))?;
    repo.insert_new(&loan).await?;
    Ok(loan)
}

#[allow(clippy::too_many_arguments)]
async fn record_eur_payment(
    repo: &DsqlLoanRepository,
    family_id: FamilyId,
    loan_id: LoanId,
    actor: FamilyActor,
    source_account_id: AccountId,
    paid_date: NaiveDate,
    total_cents: i64,
    principal_cents: i64,
    interest_cents: i64,
) -> Result<(domain::debt::LoanPayment, Vec<DomainEvent>)> {
    let eur = CurrencyCode::try_new("EUR")?;
    let amount = PositiveMoney::new(Decimal::new(total_cents, 2), eur.clone())?;
    let principal_portion = NonNegativeMoney::new(Decimal::new(principal_cents, 2), eur.clone())?;
    let interest_portion = NonNegativeMoney::new(Decimal::new(interest_cents, 2), eur)?;
    let idempotency_key = Uuid::new_v4();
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
    let now = Utc::now().trunc_subsecs(6);
    let (outcome, events) = repo
        .record_payment(
            family_id,
            loan_id,
            source_account_id,
            idempotency_key,
            &expected,
            move |loan, payer, _linked_card, latest_paid_date| {
                loan.record_payment_at(params.clone(), payer, latest_paid_date, now)
            },
        )
        .await?;
    let payment = match outcome {
        RecordLoanPaymentOutcome::Created(p) | RecordLoanPaymentOutcome::Replayed(p) => p,
    };
    Ok((payment, events))
}

async fn set_payment_created_at(
    pool: &PgPool,
    payment_id: LoanPaymentId,
    created_at: DateTime<Utc>,
) -> Result<()> {
    sqlx::query("UPDATE debt_loan_payments SET created_at = $2 WHERE id = $1")
        .bind(payment_id.into_inner())
        .bind(created_at)
        .execute(pool)
        .await?;
    Ok(())
}

async fn set_payment_reversed(
    pool: &PgPool,
    payment_id: LoanPaymentId,
    reversed_at: DateTime<Utc>,
    reversed_by: MemberId,
) -> Result<()> {
    sqlx::query("UPDATE debt_loan_payments SET reversed_at = $2, reversed_by = $3 WHERE id = $1")
        .bind(payment_id.into_inner())
        .bind(reversed_at)
        .bind(reversed_by.into_inner())
        .execute(pool)
        .await?;
    Ok(())
}

type Bookkeeping = (i16, Option<DateTime<Utc>>, Option<DateTime<Utc>>);

/// Reads `(ledger_attempts, last_republished_at, ledger_failed_at)` of one payment (`LN-51`).
async fn bookkeeping(pool: &PgPool, payment_id: LoanPaymentId) -> Result<Bookkeeping> {
    Ok(sqlx::query_as(
        "SELECT ledger_attempts, last_republished_at, ledger_failed_at \
         FROM debt_loan_payments WHERE id = $1",
    )
    .bind(payment_id.into_inner())
    .fetch_one(pool)
    .await?)
}

async fn set_bookkeeping(
    pool: &PgPool,
    payment_id: LoanPaymentId,
    (attempts, last_republished_at, failed_at): Bookkeeping,
) -> Result<()> {
    sqlx::query(
        "UPDATE debt_loan_payments \
         SET ledger_attempts = $2, last_republished_at = $3, ledger_failed_at = $4 \
         WHERE id = $1",
    )
    .bind(payment_id.into_inner())
    .bind(attempts)
    .bind(last_republished_at)
    .bind(failed_at)
    .execute(pool)
    .await?;
    Ok(())
}

/// Operator runbook reset (`docs/deployment` §4.8): tenant-qualified, one payment.
async fn operator_reset(
    pool: &PgPool,
    family_id: FamilyId,
    payment_id: LoanPaymentId,
) -> Result<()> {
    sqlx::query(
        "UPDATE debt_loan_payments SET ledger_attempts = 0, ledger_failed_at = NULL \
         WHERE family_id = $1 AND id = $2",
    )
    .bind(family_id.into_inner())
    .bind(payment_id.into_inner())
    .execute(pool)
    .await?;
    Ok(())
}

/// Ledgerizes `recorded` through `ledger_events` and links it through `debt_events`.
async fn ledgerize_and_link(
    tx_repo: &DsqlTransactionRepository,
    loan_repo: &DsqlLoanRepository,
    recorded: &DomainEvent,
) -> Result<()> {
    let ledger_spy = SpyPublisher::new();
    let sqs = sqs_event(vec![sqs_record("rec", &eventbridge_envelope(recorded))]);
    let res =
        ledger_service::events::handle_sqs_batch(tx_repo, &ledger_spy, &sqs, Utc::now()).await;
    assert!(res.batch_item_failures.is_empty());
    let ledgerized = ledger_spy
        .events()
        .await
        .into_iter()
        .find(|e| {
            matches!(
                e,
                DomainEvent::Ledger(LedgerEvent::LoanPaymentLedgerized { .. })
            )
        })
        .context("LoanPaymentLedgerized")?;
    let link = sqs_event(vec![sqs_record("link", &eventbridge_envelope(&ledgerized))]);
    assert!(
        handle_sqs_batch(loan_repo, &link)
            .await
            .batch_item_failures
            .is_empty()
    );
    Ok(())
}

fn recorded_event(events: Vec<DomainEvent>) -> Result<DomainEvent> {
    events
        .into_iter()
        .find(|e| matches!(e, DomainEvent::Debt(DebtEvent::LoanPaymentRecorded { .. })))
        .context("LoanPaymentRecorded emitted")
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p debt_planner_service --test debt_events_pg -- --ignored)"]
async fn ln_51_sweep_orders_fairly_marks_exhausted_failed_and_link_or_reset_recovers() -> Result<()>
{
    let (_container, pool) = start_migrated_postgres().await?;
    let fam_repo = DsqlFamilyRepository::new(pool.clone());
    let kind_repo = DsqlLoanKindRepository::new(pool.clone());
    let acct_repo = DsqlPaymentAccountRepository::new(pool.clone());
    let loan_repo = DsqlLoanRepository::new(pool.clone());
    let tx_repo = DsqlTransactionRepository::new(pool.clone());
    let (family_id, owner) = seed_family(&fam_repo, "LN51 Family").await?;
    let kind = system_mortgage(&kind_repo, family_id).await?;
    let account = seed_eur_account(&acct_repo, family_id, owner, "Checking", 500_000).await?;
    let loan = seed_loan(&loan_repo, family_id, owner, &kind, "Fair Loan").await?;
    let paid_date = NaiveDate::from_ymd_opt(2026, 12, 10).context("valid date")?;
    let mut ids = Vec::new();
    let mut p2_events = Vec::new();
    for idx in 0..4 {
        let (payment, events) = record_eur_payment(
            &loan_repo,
            family_id,
            loan.id(),
            owner,
            account.id(),
            paid_date,
            10_000,
            9_000,
            1_000,
        )
        .await?;
        if idx == 1 {
            p2_events = events;
        }
        ids.push(payment.id());
    }
    let (p1, p2, p3, p4) = (ids[0], ids[1], ids[2], ids[3]);
    let now = Utc::now().trunc_subsecs(6) + Duration::minutes(20);
    set_bookkeeping(&pool, p2, (3, Some(now - Duration::hours(1)), None)).await?;
    set_bookkeeping(&pool, p3, (8, None, None)).await?;
    set_bookkeeping(&pool, p4, (0, None, Some(now - Duration::days(1)))).await?;

    // Scan limit 2: P3 exhausted -> failed (not republished); P1 (NULL first), P2 republished.
    let cutoff = now - Duration::minutes(10);
    let claim = loan_repo
        .claim_pending_ledgerization(now, cutoff, 2)
        .await?;
    let republished: Vec<_> = claim.republish.iter().map(|e| e.payment.id()).collect();
    assert_eq!(republished, vec![p1, p2]);
    assert_eq!(claim.newly_failed, vec![p3]);
    assert_eq!(bookkeeping(&pool, p1).await?, (1, Some(now), None));
    assert_eq!(bookkeeping(&pool, p2).await?, (4, Some(now), None));
    assert_eq!(bookkeeping(&pool, p3).await?, (8, None, Some(now)));
    assert_eq!(bookkeeping(&pool, p4).await?.0, 0, "P4 (failed) skipped");

    // Linking P2 resets its bookkeeping (LN-48 + LN-51).
    ledgerize_and_link(&tx_repo, &loan_repo, &recorded_event(p2_events)?).await?;
    assert_eq!(bookkeeping(&pool, p2).await?, (0, None, None));

    // Operator resets P4; the next sweep republishes it (NULL last_republished_at first).
    operator_reset(&pool, family_id, p4).await?;
    let later = now + Duration::minutes(5);
    let claim = loan_repo
        .claim_pending_ledgerization(later, cutoff, 2)
        .await?;
    let republished: Vec<_> = claim.republish.iter().map(|e| e.payment.id()).collect();
    assert_eq!(republished, vec![p4, p1]);
    assert!(claim.newly_failed.is_empty());

    let statuses = payment_statuses(&loan_repo, family_id, loan.id()).await?;
    assert_eq!(statuses.get(&p3).copied(), Some("failed"));
    assert_eq!(statuses.get(&p2).copied(), Some("ledgerized"));
    assert_eq!(statuses.get(&p4).copied(), Some("pending"));
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p debt_planner_service --test debt_events_pg -- --ignored)"]
async fn ln_51_payment_from_deleted_payer_account_ends_failed_and_is_counted() -> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let fam_repo = DsqlFamilyRepository::new(pool.clone());
    let kind_repo = DsqlLoanKindRepository::new(pool.clone());
    let acct_repo = DsqlPaymentAccountRepository::new(pool.clone());
    let loan_repo = DsqlLoanRepository::new(pool.clone());
    let tx_repo = DsqlTransactionRepository::new(pool.clone());
    let (family_id, owner) = seed_family(&fam_repo, "LN51 Deleted Payer").await?;
    let kind = system_mortgage(&kind_repo, family_id).await?;
    let account = seed_eur_account(&acct_repo, family_id, owner, "Closed", 100_000).await?;
    let loan = seed_loan(&loan_repo, family_id, owner, &kind, "Orphan Loan").await?;
    let paid_date = NaiveDate::from_ymd_opt(2026, 12, 10).context("valid date")?;
    let (payment, events) = record_eur_payment(
        &loan_repo,
        family_id,
        loan.id(),
        owner,
        account.id(),
        paid_date,
        10_000,
        9_000,
        1_000,
    )
    .await?;
    sqlx::query("UPDATE payment_accounts SET deleted_at = now() WHERE family_id = $1 AND id = $2")
        .bind(family_id.into_inner())
        .bind(account.id().into_inner())
        .execute(&pool)
        .await?;

    // Every ledgerization attempt fails while the payer account stays deleted.
    let sqs = sqs_event(vec![sqs_record(
        "rec",
        &eventbridge_envelope(&recorded_event(events)?),
    )]);
    let spy = SpyPublisher::new();
    let res = ledger_service::events::handle_sqs_batch(&tx_repo, &spy, &sqs, Utc::now()).await;
    assert_eq!(res.batch_item_failures.len(), 1);

    let mut now = Utc::now().trunc_subsecs(6) + Duration::minutes(15);
    for attempt in 1..=8 {
        let report = run_reconciliation_sweep(&loan_repo, &SpyPublisher::new(), now).await?;
        assert_eq!(report.republished_payment_ids, vec![payment.id()]);
        assert_eq!(bookkeeping(&pool, payment.id()).await?.0, attempt);
        now += Duration::minutes(15);
    }
    let ports = Ports {
        loans: &loan_repo,
        publisher: &SpyPublisher::new(),
    };
    let out = handle(
        &ports,
        parse_input(json!({ "job": "reconciliation_sweep" }))?,
        now,
    )
    .await?;
    assert_eq!(out["pending_count"], 0);
    assert_eq!(out["failed_payment_ids"], json!([payment.id()]));
    let statuses = payment_statuses(&loan_repo, family_id, loan.id()).await?;
    assert_eq!(statuses.get(&payment.id()).copied(), Some("failed"));

    // A later sweep no longer sees the failed payment (counted once).
    let report = run_reconciliation_sweep(&loan_repo, &SpyPublisher::new(), now).await?;
    assert!(report.failed_payment_ids.is_empty() && report.pending_count == 0);
    Ok(())
}

async fn payment_statuses(
    repo: &DsqlLoanRepository,
    family_id: FamilyId,
    loan_id: LoanId,
) -> Result<std::collections::HashMap<LoanPaymentId, &'static str>> {
    let filter = LoanPaymentListFilter {
        cursor: None,
        fetch_limit: 50,
    };
    let payments = repo
        .list_payments_keyset(family_id, loan_id, &filter)
        .await?;
    Ok(payments
        .iter()
        .map(|p| (p.id(), p.ledger_status()))
        .collect())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p debt_planner_service --test debt_events_pg -- --ignored)"]
async fn ln_31_reconciliation_sweep_and_debt_events_handle_pending_reversal_idempotently()
-> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let fam_repo = DsqlFamilyRepository::new(pool.clone());
    let kind_repo = DsqlLoanKindRepository::new(pool.clone());
    let acct_repo = DsqlPaymentAccountRepository::new(pool.clone());
    let snap_repo = DsqlAccountSnapshotRepository::new(pool.clone());
    let loan_repo = DsqlLoanRepository::new(pool.clone());
    let tx_repo = DsqlTransactionRepository::new(pool.clone());

    let (family_id, owner) = seed_family(&fam_repo, "Reversal E2E Family").await?;
    let kind = system_mortgage(&kind_repo, family_id).await?;
    let account = seed_eur_account(&acct_repo, family_id, owner, "Checking", 100_000).await?;
    let loan = seed_loan(&loan_repo, family_id, owner, &kind, "Mortgage").await?;

    // Step 1: Record payment P2 (not yet ledgerized).
    let (payment, recorded_events) = record_eur_payment(
        &loan_repo,
        family_id,
        loan.id(),
        owner,
        account.id(),
        NaiveDate::from_ymd_opt(2026, 12, 10).context("valid date")?,
        25_000,
        24_000,
        1_000,
    )
    .await?;

    // Step 2: Reverse P2 BEFORE P2 is ledgerized -> ledger_events acks without failure & does nothing.
    let (_reversed_payment, rev_events) = loan_repo
        .reverse_payment(
            family_id,
            loan.id(),
            payment.id(),
            move |l, p, latest_id, payer| {
                l.reverse_latest_payment_at(owner, p, latest_id, payer, Utc::now())
            },
        )
        .await?;
    let early_rev_spy = SpyPublisher::new();
    let early_rev_sqs = sqs_event(vec![sqs_record(
        "early-rev",
        &eventbridge_envelope(&rev_events[0]),
    )]);
    let early_res = ledger_service::events::handle_sqs_batch(
        &tx_repo,
        &early_rev_spy,
        &early_rev_sqs,
        Utc::now().trunc_subsecs(6),
    )
    .await;
    assert!(early_res.batch_item_failures.is_empty());
    assert!(early_rev_spy.events().await.is_empty());

    // Step 3: Ledgerize original payment P2 and link it on debt_loan_payments.
    let ledger_spy = SpyPublisher::new();
    let rec_sqs = sqs_event(vec![sqs_record(
        "rec",
        &eventbridge_envelope(&recorded_events[0]),
    )]);
    ledger_service::events::handle_sqs_batch(
        &tx_repo,
        &ledger_spy,
        &rec_sqs,
        Utc::now().trunc_subsecs(6),
    )
    .await;
    let ledgerized_ev = ledger_spy
        .events()
        .await
        .into_iter()
        .find(|e| {
            matches!(
                e,
                DomainEvent::Ledger(LedgerEvent::LoanPaymentLedgerized { .. })
            )
        })
        .context("LoanPaymentLedgerized")?;
    handle_sqs_batch(
        &loan_repo,
        &sqs_event(vec![sqs_record(
            "link",
            &eventbridge_envelope(&ledgerized_ev),
        )]),
    )
    .await;

    // Step 4: Sweep 11m after reversal -> republishes LoanPaymentReversed; ledger creates Reversal;
    // debt_events links reversal_transaction_id idempotently (even if delivered twice); account balance returns to 1000.00!
    let sweep_now = Utc::now().trunc_subsecs(6) + Duration::minutes(11);
    let sweep_spy = SpyPublisher::new();
    let report = run_reconciliation_sweep(&loan_repo, &sweep_spy, sweep_now).await?;
    assert_eq!(report.republished_payment_ids, Vec::<LoanPaymentId>::new());
    assert_eq!(report.republished_reversal_payment_ids, vec![payment.id()]);

    let swept_rev = sweep_spy.events().await;
    assert_eq!(swept_rev.len(), 1);
    let rev_ledger_spy = SpyPublisher::new();
    let rev_sqs = sqs_event(vec![sqs_record(
        "swept-rev",
        &eventbridge_envelope(&swept_rev[0]),
    )]);
    let rev_batch =
        ledger_service::events::handle_sqs_batch(&tx_repo, &rev_ledger_spy, &rev_sqs, sweep_now)
            .await;
    assert!(rev_batch.batch_item_failures.is_empty());
    let rev_ledgerized = rev_ledger_spy
        .events()
        .await
        .into_iter()
        .find(|e| {
            matches!(
                e,
                DomainEvent::Ledger(LedgerEvent::LoanPaymentReversalLedgerized { .. })
            )
        })
        .context("LoanPaymentReversalLedgerized")?;
    let r_id = match rev_ledgerized {
        DomainEvent::Ledger(LedgerEvent::LoanPaymentReversalLedgerized {
            reversal_transaction_id,
            ..
        }) => reversal_transaction_id,
        _ => unreachable!(),
    };

    for idx in 0..2 {
        let res = handle_sqs_batch(
            &loan_repo,
            &sqs_event(vec![sqs_record(
                &format!("rev-link-{idx}"),
                &eventbridge_envelope(&rev_ledgerized),
            )]),
        )
        .await;
        assert!(res.batch_item_failures.is_empty());
    }

    let payments = loan_repo
        .list_payments_keyset(
            family_id,
            loan.id(),
            &LoanPaymentListFilter {
                cursor: None,
                fetch_limit: 10,
            },
        )
        .await?;
    assert_eq!(payments[0].reversal_transaction_id(), Some(r_id));

    let after_inputs = snap_repo
        .read_balance_inputs(family_id, account.id())
        .await?;
    let after_balance = derive_current_balance(
        &account,
        after_inputs.latest_snapshot.as_ref(),
        &after_inputs.movements,
    )?;
    assert_eq!(after_balance.amount(), Decimal::new(100_000, 2));
    Ok(())
}

fn eventbridge_envelope(event: &DomainEvent) -> String {
    json!({
        "detail-type": event.detail_type(),
        "detail": event,
    })
    .to_string()
}

fn sqs_event(records: Vec<SqsMessage>) -> SqsEvent {
    let mut event = SqsEvent::default();
    event.records = records;
    event
}

fn sqs_record(message_id: &str, body: &str) -> SqsMessage {
    let mut msg = SqsMessage::default();
    msg.message_id = Some(message_id.to_owned());
    msg.body = Some(body.to_owned());
    msg
}
