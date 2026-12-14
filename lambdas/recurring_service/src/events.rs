//! `recurring_events` SQS consumer and scheduled reconciliation sweep (`RC-33`, `RC-34`).

use aws_lambda_events::event::sqs::{SqsBatchResponse, SqsEvent};
use chrono::{DateTime, TimeDelta, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::info;

use domain::{
    errors::DomainError,
    events::DomainEvent,
    ledger::LedgerEvent,
    recurring::{PendingRecordLedgerization, RecordSweepClaim, RecurringPaymentRepository},
    shared_kernel::{EventPublisher, RecurringPaymentRecordId},
};
use infrastructure::events::consumer::{self, EventHandler};

const METRIC_NAMESPACE: &str = "FamilyLedger/Recurring";
const METRIC_PENDING_NAME: &str = "PendingRecurringRecords";
const METRIC_STALE_NAME: &str = "StalePendingRecurringRecords";
/// Records marked `ledger_failed_at` by this sweep run (`RC-34`); alarmed at `>= 1`.
const METRIC_FAILED_NAME: &str = "FailedRecurringRecordLedgerizations";
const PENDING_THRESHOLD_MINUTES: i64 = 10;
const STALE_THRESHOLD_HOURS: i64 = 1;
const SWEEP_SCAN_LIMIT: u32 = 500;

/// Ports borrowed for a single `recurring_events` Lambda invocation.
pub struct Ports<'a, R, P> {
    pub recurring: &'a R,
    pub publisher: &'a P,
}

/// SQS event handler linking ledgerized transactions back onto recurring payment records.
pub struct RecurringEventConsumer<'a, R> {
    pub recurring: &'a R,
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

/// Summary returned by [`run_reconciliation_sweep`] for observability and testing (`RC-34`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SweepReport {
    /// Records and reversals republished by this run.
    pub pending_count: usize,
    /// Republished entries pending for more than one hour.
    pub stale_count: usize,
    /// Records whose `RecurringPaymentRecorded` was republished.
    pub republished_record_ids: Vec<RecurringPaymentRecordId>,
    /// Records whose `RecurringPaymentRecordReversed` was republished.
    pub republished_reversal_record_ids: Vec<RecurringPaymentRecordId>,
    /// Records this run marked `ledger_failed_at` after `MAX_LEDGER_ATTEMPTS` republishes.
    pub failed_record_ids: Vec<RecurringPaymentRecordId>,
}

impl<R> RecurringEventConsumer<'_, R>
where
    R: RecurringPaymentRepository,
{
    /// Processes one [`DomainEvent`]; unrelated events are acknowledged without action.
    pub async fn handle_event(&self, event: &DomainEvent) -> Result<(), DomainError> {
        match event {
            DomainEvent::Ledger(LedgerEvent::RecurringPaymentLedgerized {
                family_id,
                record_id,
                transaction_id,
                ..
            }) => {
                self.recurring
                    .link_record_transaction(*family_id, *record_id, *transaction_id)
                    .await
            }
            DomainEvent::Ledger(LedgerEvent::RecurringPaymentReversalLedgerized {
                family_id,
                record_id,
                reversal_transaction_id,
                ..
            }) => {
                self.recurring
                    .link_record_reversal_transaction(
                        *family_id,
                        *record_id,
                        *reversal_transaction_id,
                    )
                    .await
            }
            _ => Ok(()),
        }
    }
}

impl<R> EventHandler for RecurringEventConsumer<'_, R>
where
    R: RecurringPaymentRepository,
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

/// Dispatches one `recurring_events` invocation and returns the serialized response payload.
pub async fn handle<R, P>(
    ports: &Ports<'_, R, P>,
    input: WorkerInput,
    now: DateTime<Utc>,
) -> Result<Value, DomainError>
where
    R: RecurringPaymentRepository,
    P: EventPublisher,
{
    match input {
        WorkerInput::Sqs(event) => {
            let response = handle_sqs_batch(ports.recurring, &event).await;
            serde_json::to_value(response).map_err(|err| DomainError::Internal {
                message: format!("Cannot serialize SQS batch response: {err}"),
            })
        }
        WorkerInput::Job(ScheduledJob {
            job: JobKind::ReconciliationSweep,
        }) => {
            let report = run_reconciliation_sweep(ports.recurring, ports.publisher, now).await?;
            Ok(json!({
                "job": "reconciliation_sweep",
                "pending_count": report.pending_count,
                "stale_count": report.stale_count,
                "republished_record_ids": report.republished_record_ids,
                "republished_reversal_record_ids": report.republished_reversal_record_ids,
                "failed_record_ids": report.failed_record_ids,
            }))
        }
    }
}

/// Handles one SQS batch for `recurring_events` (`RC-33`).
pub async fn handle_sqs_batch<R>(recurring: &R, event: &SqsEvent) -> SqsBatchResponse
where
    R: RecurringPaymentRepository,
{
    let handler = RecurringEventConsumer { recurring };
    consumer::consume_batch(&handler, &event.records).await
}

/// Claims records awaiting a ledger row for `>= 10` minutes (bounded, fair order, failure
/// marking), republishes `RecurringPaymentRecorded` / `RecurringPaymentRecordReversed`, and
/// emits CloudWatch EMF count metrics for pending, `> 1h` stale and newly failed records
/// (`RC-34`).
pub async fn run_reconciliation_sweep<R, P>(
    recurring: &R,
    publisher: &P,
    now: DateTime<Utc>,
) -> Result<SweepReport, DomainError>
where
    R: RecurringPaymentRepository,
    P: EventPublisher,
{
    run_reconciliation_sweep_with_emitter(recurring, publisher, now, emit_sweep_metrics).await
}

async fn run_reconciliation_sweep_with_emitter<R, P, F>(
    recurring: &R,
    publisher: &P,
    now: DateTime<Utc>,
    mut emit_metrics: F,
) -> Result<SweepReport, DomainError>
where
    R: RecurringPaymentRepository,
    P: EventPublisher,
    F: FnMut(&SweepReport, DateTime<Utc>),
{
    let cutoff = now - TimeDelta::minutes(PENDING_THRESHOLD_MINUTES);
    let claim = recurring
        .claim_pending_ledgerization(now, cutoff, SWEEP_SCAN_LIMIT)
        .await?;
    let report = build_sweep_report(&claim, now);
    // Emit EMF counts before `PutEvents` so EventBridge/IAM outages never blind the alarms.
    emit_metrics(&report, now);
    let events = collect_sweep_events(&claim, now);
    if !events.is_empty() {
        publisher.publish(&events).await?;
    }
    info!(
        pending_count = report.pending_count,
        stale_count = report.stale_count,
        failed_count = report.failed_record_ids.len(),
        "recurring record reconciliation sweep completed"
    );
    Ok(report)
}

fn collect_sweep_events(claim: &RecordSweepClaim, now: DateTime<Utc>) -> Vec<DomainEvent> {
    claim
        .recorded
        .iter()
        .map(|entry| {
            entry
                .record
                .to_recorded_event(&entry.recurring_payment_name, now)
        })
        .chain(
            claim
                .reversed
                .iter()
                .filter_map(|record| record.to_reversed_event()),
        )
        .collect()
}

fn build_sweep_report(claim: &RecordSweepClaim, now: DateTime<Utc>) -> SweepReport {
    let is_stale = |since: DateTime<Utc>| {
        now.signed_duration_since(since) > TimeDelta::hours(STALE_THRESHOLD_HOURS)
    };
    let stale_records = claim
        .recorded
        .iter()
        .filter(|entry| is_stale(entry.record.created_at()))
        .count();
    let stale_reversals = claim
        .reversed
        .iter()
        .filter(|record| record.reversed_at().is_some_and(is_stale))
        .count();
    SweepReport {
        pending_count: claim.recorded.len() + claim.reversed.len(),
        stale_count: stale_records + stale_reversals,
        republished_record_ids: claim
            .recorded
            .iter()
            .map(|entry: &PendingRecordLedgerization| entry.record.id())
            .collect(),
        republished_reversal_record_ids: claim.reversed.iter().map(|r| r.id()).collect(),
        failed_record_ids: claim.newly_failed.clone(),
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
        METRIC_FAILED_NAME: report.failed_record_ids.len(),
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
        ledger::{AccountAccess, Category},
        recurring::{
            RecordIdempotencyPayload, RecordListFilter, RecordPaymentOutcome, RecurringListFilter,
            RecurringName, RecurringPayment, RecurringPaymentRecord, RecurringPaymentRecordParams,
        },
        shared_kernel::{
            AccountId, CategoryId, CurrencyCode, FamilyId, MemberId, PositiveMoney,
            RecurringPaymentId, TransactionId, Updated,
        },
    };
    use infrastructure::events::SpyPublisher;

    struct OnePendingRepo(PendingRecordLedgerization, RecurringPaymentRecordId);

    fn not_found(id: RecurringPaymentId) -> DomainError {
        domain::recurring::RecurringError::RecurringPaymentNotFound {
            recurring_payment_id: id,
        }
        .into()
    }

    impl RecurringPaymentRepository for OnePendingRepo {
        async fn find_by_id(
            &self,
            _: FamilyId,
            _: RecurringPaymentId,
        ) -> Result<Option<RecurringPayment>, DomainError> {
            Ok(None)
        }
        async fn list_for_family(
            &self,
            _: FamilyId,
            _: RecurringListFilter,
        ) -> Result<Vec<RecurringPayment>, DomainError> {
            Ok(Vec::new())
        }
        async fn insert_new(&self, _: &RecurringPayment) -> Result<(), DomainError> {
            Ok(())
        }
        async fn update<
            T: Send,
            F: Fn(&mut RecurringPayment) -> Result<(T, Vec<DomainEvent>), DomainError> + Send + Sync,
        >(
            &self,
            _: FamilyId,
            id: RecurringPaymentId,
            _: F,
        ) -> Result<Updated<T>, DomainError> {
            Err(not_found(id))
        }
        async fn record_payment<
            F: Fn(
                    &mut RecurringPayment,
                    &AccountAccess,
                    &Category,
                )
                    -> Result<(RecurringPaymentRecord, Vec<DomainEvent>), DomainError>
                + Send
                + Sync,
        >(
            &self,
            _: FamilyId,
            id: RecurringPaymentId,
            _: Uuid,
            _: &RecordIdempotencyPayload,
            _: F,
        ) -> Result<(RecordPaymentOutcome, Vec<DomainEvent>), DomainError> {
            Err(not_found(id))
        }
        async fn reverse_record<
            F: Fn(
                    &mut RecurringPayment,
                    &mut RecurringPaymentRecord,
                    Option<RecurringPaymentRecordId>,
                    &AccountAccess,
                ) -> Result<Vec<DomainEvent>, DomainError>
                + Send
                + Sync,
        >(
            &self,
            _: FamilyId,
            id: RecurringPaymentId,
            _: RecurringPaymentRecordId,
            _: F,
        ) -> Result<(RecurringPaymentRecord, Vec<DomainEvent>), DomainError> {
            Err(not_found(id))
        }
        async fn list_records_keyset(
            &self,
            _: FamilyId,
            _: RecurringPaymentId,
            _: RecordListFilter,
        ) -> Result<Vec<RecurringPaymentRecord>, DomainError> {
            Ok(Vec::new())
        }
        async fn link_record_transaction(
            &self,
            _: FamilyId,
            _: RecurringPaymentRecordId,
            _: TransactionId,
        ) -> Result<(), DomainError> {
            Ok(())
        }
        async fn link_record_reversal_transaction(
            &self,
            _: FamilyId,
            _: RecurringPaymentRecordId,
            _: TransactionId,
        ) -> Result<(), DomainError> {
            Ok(())
        }
        async fn claim_pending_ledgerization(
            &self,
            _: DateTime<Utc>,
            _: DateTime<Utc>,
            _: u32,
        ) -> Result<RecordSweepClaim, DomainError> {
            Ok(RecordSweepClaim {
                recorded: vec![self.0.clone()],
                reversed: Vec::new(),
                newly_failed: vec![self.1],
            })
        }
    }

    #[test]
    fn parse_input_routes_scheduled_job_vs_sqs_batch() {
        let job = parse_input(json!({"job": "reconciliation_sweep"})).expect("job payload");
        assert!(matches!(
            job,
            WorkerInput::Job(ScheduledJob {
                job: JobKind::ReconciliationSweep
            })
        ));
        let sqs = parse_input(json!({"Records": []})).expect("sqs payload");
        assert!(matches!(sqs, WorkerInput::Sqs(_)));
        assert!(parse_input(json!({"job": "unknown"})).is_err());
    }

    #[tokio::test]
    async fn sweep_builds_stale_report_even_when_eventbridge_publish_fails() {
        let now = Utc::now();
        let eur = CurrencyCode::try_new("EUR").unwrap();
        let pending = PendingRecordLedgerization {
            record: RecurringPaymentRecord::reconstitute(RecurringPaymentRecordParams {
                id: RecurringPaymentRecordId::now_v7(),
                recurring_payment_id: RecurringPaymentId::new_v4(),
                family_id: FamilyId::new_v4(),
                actual_amount: PositiveMoney::new(Decimal::new(4_500, 2), eur).unwrap(),
                paid_date: NaiveDate::from_ymd_opt(2026, 12, 10).unwrap(),
                payment_account_id: AccountId::new_v4(),
                category_id: CategoryId::new_v4(),
                recorded_by: MemberId::new_v4(),
                prev_next_due_date: None,
                linked_transaction_id: None,
                idempotency_key: Uuid::new_v4(),
                created_at: now - TimeDelta::hours(2),
                reversed_at: None,
                reversed_by: None,
                reversal_transaction_id: None,
                ledger_attempts: 1,
                ledger_failed_at: None,
            }),
            recurring_payment_name: RecurringName::try_new("Water").unwrap(),
        };
        let repo = OnePendingRepo(pending, RecurringPaymentRecordId::now_v7());
        let publisher = SpyPublisher::failing("eventbridge down");
        let mut emitted = Vec::new();
        let err = run_reconciliation_sweep_with_emitter(&repo, &publisher, now, |report, _| {
            emitted.push((
                report.pending_count,
                report.stale_count,
                report.failed_record_ids.len(),
            ));
        })
        .await;
        assert!(err.is_err());
        assert_eq!(emitted, vec![(1, 1, 1)]);
    }
}
