//! `debt_events` SQS consumer and scheduled reconciliation sweep (`LN-21`, `LN-48`).

use aws_lambda_events::event::sqs::{SqsBatchResponse, SqsEvent};
use chrono::{DateTime, TimeDelta, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::info;

use domain::{
    debt::{LedgerSweepClaim, LoanPayment, LoanRepository, PendingLedgerizationPayment},
    errors::DomainError,
    events::DomainEvent,
    ledger::LedgerEvent,
    shared_kernel::{EventPublisher, LoanPaymentId},
};
use infrastructure::events::consumer::{self, EventHandler};

const METRIC_NAMESPACE: &str = "FamilyLedger/Debt";
const METRIC_PENDING_NAME: &str = "PendingLoanPayments";
const METRIC_STALE_NAME: &str = "StalePendingLoanPayments";
/// Payments marked `ledger_failed_at` by this sweep run (`LN-51`); alarmed at `>= 1`.
const METRIC_FAILED_NAME: &str = "FailedLoanPaymentLedgerizations";
const PENDING_THRESHOLD_MINUTES: i64 = 10;
const STALE_THRESHOLD_HOURS: i64 = 1;
const SWEEP_SCAN_LIMIT: u32 = 500;

/// Ports borrowed for a single `debt_events` Lambda invocation.
pub struct Ports<'a, R, P> {
    pub loans: &'a R,
    pub publisher: &'a P,
}

/// SQS event handler linking ledgerized transactions back onto [`LoanPayment`](domain::debt::LoanPayment) rows.
pub struct DebtEventConsumer<'a, R> {
    pub loans: &'a R,
}

/// One Lambda invocation: an SQS batch or an EventBridge Scheduler sweep job.
#[derive(Debug)]
pub enum WorkerInput {
    Sqs(SqsEvent),
    Job(ScheduledJob),
}

/// Scheduler payload, e.g. `{"job": "reconciliation_sweep"}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct ScheduledJob {
    pub job: JobKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    ReconciliationSweep,
}

/// Summary returned by [`run_reconciliation_sweep`] for observability and testing
/// (`LN-21`, `LN-31`, `LN-51`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SweepReport {
    /// Payments and reversals republished by this run.
    pub pending_count: usize,
    /// Republished entries pending for more than one hour.
    pub stale_count: usize,
    pub republished_payment_ids: Vec<LoanPaymentId>,
    pub republished_reversal_payment_ids: Vec<LoanPaymentId>,
    /// Payments this run marked `ledger_failed_at` after `MAX_LEDGER_ATTEMPTS` republishes.
    pub failed_payment_ids: Vec<LoanPaymentId>,
}

impl<R> DebtEventConsumer<'_, R>
where
    R: LoanRepository,
{
    /// Processes one [`DomainEvent`]; unrelated events are acknowledged without action.
    pub async fn handle_event(&self, event: &DomainEvent) -> Result<(), DomainError> {
        match event {
            DomainEvent::Ledger(LedgerEvent::LoanPaymentLedgerized {
                family_id,
                payment_id,
                transaction_id,
                ..
            }) => {
                self.loans
                    .link_payment_transaction(*family_id, *payment_id, *transaction_id)
                    .await
            }
            DomainEvent::Ledger(LedgerEvent::LoanPaymentReversalLedgerized {
                family_id,
                payment_id,
                reversal_transaction_id,
                ..
            }) => {
                self.loans
                    .link_payment_reversal_transaction(
                        *family_id,
                        *payment_id,
                        *reversal_transaction_id,
                    )
                    .await
            }
            _ => Ok(()),
        }
    }
}

impl<R> EventHandler for DebtEventConsumer<'_, R>
where
    R: LoanRepository,
{
    async fn handle(&self, event: &DomainEvent) -> Result<(), DomainError> {
        self.handle_event(event).await
    }
}

/// Classifies a raw Lambda payload: objects with a `job` key are scheduled jobs.
pub fn parse_input(payload: Value) -> Result<WorkerInput, serde_json::Error> {
    if payload.get("job").is_some() {
        return serde_json::from_value(payload).map(WorkerInput::Job);
    }
    serde_json::from_value(payload).map(WorkerInput::Sqs)
}

/// Dispatches one `debt_events` invocation and returns the serialized response payload.
pub async fn handle<R, P>(
    ports: &Ports<'_, R, P>,
    input: WorkerInput,
    now: DateTime<Utc>,
) -> Result<Value, DomainError>
where
    R: LoanRepository,
    P: EventPublisher,
{
    match input {
        WorkerInput::Sqs(event) => {
            let response = handle_sqs_batch(ports.loans, &event).await;
            serde_json::to_value(response).map_err(|err| DomainError::Internal {
                message: format!("Cannot serialize SQS batch response: {err}"),
            })
        }
        WorkerInput::Job(ScheduledJob {
            job: JobKind::ReconciliationSweep,
        }) => {
            let report = run_reconciliation_sweep(ports.loans, ports.publisher, now).await?;
            Ok(json!({
                "job": "reconciliation_sweep",
                "pending_count": report.pending_count,
                "stale_count": report.stale_count,
                "republished_payment_ids": report.republished_payment_ids,
                "republished_reversal_payment_ids": report.republished_reversal_payment_ids,
                "failed_payment_ids": report.failed_payment_ids,
            }))
        }
    }
}

/// Handles one SQS batch for `debt_events` (`LN-48`).
pub async fn handle_sqs_batch<R>(loans: &R, event: &SqsEvent) -> SqsBatchResponse
where
    R: LoanRepository,
{
    let handler = DebtEventConsumer { loans };
    consumer::consume_batch(&handler, &event.records).await
}

/// Claims payments awaiting ledgerization for `>= 10` minutes (bounded, fair order, failure
/// marking: `LN-51`), republishes `LoanPaymentRecorded` / `LoanPaymentReversed`, and emits
/// CloudWatch EMF count metrics for pending, `> 1h` stale and newly failed payments (`LN-21`).
pub async fn run_reconciliation_sweep<R, P>(
    loans: &R,
    publisher: &P,
    now: DateTime<Utc>,
) -> Result<SweepReport, DomainError>
where
    R: LoanRepository,
    P: EventPublisher,
{
    run_reconciliation_sweep_with_emitter(loans, publisher, now, emit_sweep_metrics).await
}

async fn run_reconciliation_sweep_with_emitter<R, P, F>(
    loans: &R,
    publisher: &P,
    now: DateTime<Utc>,
    mut emit_metrics: F,
) -> Result<SweepReport, DomainError>
where
    R: LoanRepository,
    P: EventPublisher,
    F: FnMut(&SweepReport, DateTime<Utc>),
{
    let cutoff = now - TimeDelta::minutes(PENDING_THRESHOLD_MINUTES);
    let pending = loans
        .claim_pending_ledgerization(now, cutoff, SWEEP_SCAN_LIMIT)
        .await?;
    let pending_reversals = loans
        .claim_pending_reversal_ledgerization(now, cutoff, SWEEP_SCAN_LIMIT)
        .await?;
    let report = build_sweep_report(&pending, &pending_reversals, now);
    // Emit EMF counts before `PutEvents` so EventBridge/IAM outages never blind the alarms.
    emit_metrics(&report, now);
    let events = collect_sweep_events(&pending.republish, &pending_reversals.republish);
    if !events.is_empty() {
        publisher.publish(&events).await?;
    }
    info!(
        pending_count = report.pending_count,
        stale_count = report.stale_count,
        failed_count = report.failed_payment_ids.len(),
        "loan payment reconciliation sweep completed"
    );
    Ok(report)
}

fn collect_sweep_events(
    pending: &[PendingLedgerizationPayment],
    pending_reversals: &[LoanPayment],
) -> Vec<DomainEvent> {
    pending
        .iter()
        .map(PendingLedgerizationPayment::to_recorded_event)
        .chain(
            pending_reversals
                .iter()
                .filter_map(LoanPayment::to_reversed_event),
        )
        .collect()
}

fn build_sweep_report(
    pending: &LedgerSweepClaim<PendingLedgerizationPayment>,
    pending_reversals: &LedgerSweepClaim<LoanPayment>,
    now: DateTime<Utc>,
) -> SweepReport {
    let is_stale = |since: DateTime<Utc>| {
        now.signed_duration_since(since) > TimeDelta::hours(STALE_THRESHOLD_HOURS)
    };
    let stale_payments = pending
        .republish
        .iter()
        .filter(|entry| is_stale(entry.payment.created_at()))
        .count();
    let stale_reversals = pending_reversals
        .republish
        .iter()
        .filter(|payment| payment.reversed_at().is_some_and(is_stale))
        .count();
    SweepReport {
        pending_count: pending.republish.len() + pending_reversals.republish.len(),
        stale_count: stale_payments + stale_reversals,
        republished_payment_ids: pending.republish.iter().map(|e| e.payment.id()).collect(),
        republished_reversal_payment_ids: pending_reversals
            .republish
            .iter()
            .map(LoanPayment::id)
            .collect(),
        failed_payment_ids: pending
            .newly_failed
            .iter()
            .chain(&pending_reversals.newly_failed)
            .copied()
            .collect(),
    }
}

#[allow(clippy::print_stdout)]
fn emit_sweep_metrics(report: &SweepReport, now: DateTime<Utc>) {
    let environment = std::env::var("ENVIRONMENT").unwrap_or_else(|_| "dev".to_owned());
    let line = json!({
        "_aws": {
            "Timestamp": now.timestamp_millis(),
            "CloudWatchMetrics": [{
                "Namespace": METRIC_NAMESPACE,
                "Dimensions": [["Environment"]],
                "Metrics": [
                    { "Name": METRIC_PENDING_NAME, "Unit": "Count" },
                    { "Name": METRIC_STALE_NAME, "Unit": "Count" },
                    { "Name": METRIC_FAILED_NAME, "Unit": "Count" }
                ],
            }],
        },
        "Environment": environment,
        METRIC_PENDING_NAME: report.pending_count,
        METRIC_STALE_NAME: report.stale_count,
        METRIC_FAILED_NAME: report.failed_payment_ids.len(),
    });
    println!("{line}");
}

#[cfg(test)]
mod tests {
    use chrono::NaiveDate;
    use rust_decimal::Decimal;
    use uuid::Uuid;

    use super::*;
    use domain::{
        debt::{
            DebtError, LinkedCard, Loan, LoanName, LoanPayment, LoanPaymentIdempotencyPayload,
            LoanPaymentListFilter, LoanPaymentParams, LoanWithKind, PaymentPurpose,
            RecordLoanPaymentOutcome,
        },
        ledger::AccountAccess,
        shared_kernel::{
            AccountId, CurrencyCode, FamilyId, LoanId, MemberId, NonNegativeMoney, PositiveMoney,
            TransactionId, Updated,
        },
    };
    use infrastructure::events::SpyPublisher;

    struct OnePendingRepo(PendingLedgerizationPayment, LoanPaymentId);

    impl LoanRepository for OnePendingRepo {
        async fn find_by_id(
            &self,
            _: FamilyId,
            _: LoanId,
        ) -> Result<Option<LoanWithKind>, DomainError> {
            Ok(None)
        }
        async fn list_for_family(
            &self,
            _: FamilyId,
            _: bool,
        ) -> Result<Vec<LoanWithKind>, DomainError> {
            Ok(Vec::new())
        }
        async fn insert_new(&self, _: &Loan) -> Result<(), DomainError> {
            Ok(())
        }
        async fn register_linked<
            F: Fn(&AccountAccess) -> Result<(Loan, Vec<DomainEvent>), DomainError> + Send + Sync,
        >(
            &self,
            _: FamilyId,
            account_id: AccountId,
            _: F,
        ) -> Result<(Loan, Vec<DomainEvent>), DomainError> {
            Err(DomainError::AccountNotFound { account_id })
        }
        async fn link_account<
            F: Fn(&mut Loan, &AccountAccess) -> Result<Vec<DomainEvent>, DomainError> + Send + Sync,
        >(
            &self,
            _: FamilyId,
            id: LoanId,
            _: AccountId,
            _: F,
        ) -> Result<Updated<Loan>, DomainError> {
            Err(DomainError::Debt(DebtError::LoanNotFound { loan_id: id }))
        }
        async fn update<
            T: Send,
            F: Fn(&mut Loan) -> Result<(T, Vec<DomainEvent>), DomainError> + Send + Sync,
        >(
            &self,
            _: FamilyId,
            id: LoanId,
            _: F,
        ) -> Result<Updated<T>, DomainError> {
            Err(DomainError::Debt(DebtError::LoanNotFound { loan_id: id }))
        }
        async fn record_payment<
            F: Fn(
                    &mut Loan,
                    &AccountAccess,
                    Option<&LinkedCard>,
                    Option<NaiveDate>,
                ) -> Result<(LoanPayment, Vec<DomainEvent>), DomainError>
                + Send
                + Sync,
        >(
            &self,
            _: FamilyId,
            id: LoanId,
            _: AccountId,
            _: Uuid,
            _: &LoanPaymentIdempotencyPayload,
            _: F,
        ) -> Result<(RecordLoanPaymentOutcome, Vec<DomainEvent>), DomainError> {
            Err(DomainError::Debt(DebtError::LoanNotFound { loan_id: id }))
        }
        async fn list_payments_keyset(
            &self,
            _: FamilyId,
            _: LoanId,
            _: &LoanPaymentListFilter,
        ) -> Result<Vec<LoanPayment>, DomainError> {
            Ok(Vec::new())
        }
        async fn link_payment_transaction(
            &self,
            _: FamilyId,
            _: LoanPaymentId,
            _: TransactionId,
        ) -> Result<(), DomainError> {
            Ok(())
        }
        async fn claim_pending_ledgerization(
            &self,
            _: DateTime<Utc>,
            _: DateTime<Utc>,
            _: u32,
        ) -> Result<LedgerSweepClaim<PendingLedgerizationPayment>, DomainError> {
            Ok(LedgerSweepClaim {
                republish: vec![self.0.clone()],
                newly_failed: vec![self.1],
            })
        }
        async fn reverse_payment<
            F: Fn(
                    &mut Loan,
                    &mut LoanPayment,
                    Option<LoanPaymentId>,
                    &AccountAccess,
                ) -> Result<Vec<DomainEvent>, DomainError>
                + Send
                + Sync,
        >(
            &self,
            _: FamilyId,
            id: LoanId,
            _: LoanPaymentId,
            _: F,
        ) -> Result<(LoanPayment, Vec<DomainEvent>), DomainError> {
            Err(DomainError::Debt(DebtError::LoanNotFound { loan_id: id }))
        }
        async fn link_payment_reversal_transaction(
            &self,
            _: FamilyId,
            _: LoanPaymentId,
            _: TransactionId,
        ) -> Result<(), DomainError> {
            Ok(())
        }
        async fn claim_pending_reversal_ledgerization(
            &self,
            _: DateTime<Utc>,
            _: DateTime<Utc>,
            _: u32,
        ) -> Result<LedgerSweepClaim<LoanPayment>, DomainError> {
            Ok(LedgerSweepClaim {
                republish: Vec::new(),
                newly_failed: Vec::new(),
            })
        }
    }

    #[tokio::test]
    async fn sweep_builds_stale_report_even_when_eventbridge_publish_fails() {
        let now = Utc::now();
        let eur = CurrencyCode::try_new("EUR").unwrap();
        let pending = PendingLedgerizationPayment {
            payment: LoanPayment::reconstitute(LoanPaymentParams {
                id: LoanPaymentId::now_v7(),
                loan_id: LoanId::new_v4(),
                family_id: FamilyId::new_v4(),
                source_account_id: AccountId::new_v4(),
                destination_account_id: None,
                recorded_by: MemberId::new_v4(),
                paid_date: NaiveDate::from_ymd_opt(2026, 12, 10).unwrap(),
                amount: PositiveMoney::new(Decimal::new(10_000, 2), eur.clone()).unwrap(),
                source_amount: None,
                principal_portion: NonNegativeMoney::new(Decimal::new(9_000, 2), eur.clone())
                    .unwrap(),
                interest_portion: NonNegativeMoney::new(Decimal::new(1_000, 2), eur.clone())
                    .unwrap(),
                remaining_balance: NonNegativeMoney::new(Decimal::new(91_000, 2), eur).unwrap(),
                purpose: PaymentPurpose::Installment,
                prev_next_payment_date: NaiveDate::from_ymd_opt(2026, 12, 15).unwrap(),
                prev_payment_due_day: 15,
                linked_transaction_id: None,
                idempotency_key: Uuid::new_v4(),
                created_at: now - TimeDelta::hours(2),
                reversed_at: None,
                reversed_by: None,
                reversal_transaction_id: None,
                ledger_attempts: 1,
                ledger_failed_at: None,
            }),
            loan_name: LoanName::try_new("Car Loan").unwrap(),
        };
        let repo = OnePendingRepo(pending, LoanPaymentId::now_v7());
        let publisher = SpyPublisher::failing("eventbridge down");
        let mut emitted = Vec::new();
        let err = run_reconciliation_sweep_with_emitter(&repo, &publisher, now, |report, _| {
            emitted.push((
                report.pending_count,
                report.stale_count,
                report.failed_payment_ids.len(),
            ));
        })
        .await;
        assert!(err.is_err());
        assert_eq!(emitted, vec![(1, 1, 1)]);
    }
}
