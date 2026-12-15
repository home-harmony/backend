//! `planning_events` SQS consumer and scheduled reconciliation sweep (`SG-35`, `SG-36`).

use aws_lambda_events::event::sqs::{SqsBatchResponse, SqsEvent};
use chrono::{DateTime, TimeDelta, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::info;

use domain::{
    errors::DomainError,
    events::DomainEvent,
    ledger::LedgerEvent,
    planning::{ContributionSweepClaim, PendingContributionLedgerization, SavingsGoalRepository},
    shared_kernel::{EventPublisher, GoalContributionId},
};
use infrastructure::events::consumer::{self, EventHandler};

const METRIC_NAMESPACE: &str = "FamilyLedger/Planning";
const METRIC_PENDING_NAME: &str = "PendingGoalContributions";
const METRIC_STALE_NAME: &str = "StalePendingGoalContributions";
/// Contributions marked `ledger_failed_at` by this sweep run (`SG-36`); alarmed at `>= 1`.
const METRIC_FAILED_NAME: &str = "FailedGoalContributionLedgerizations";
const PENDING_THRESHOLD_MINUTES: i64 = 10;
const STALE_THRESHOLD_HOURS: i64 = 1;
const SWEEP_SCAN_LIMIT: u32 = 500;

/// Ports borrowed for a single `planning_events` Lambda invocation.
pub struct Ports<'a, R, P> {
    pub planning: &'a R,
    pub publisher: &'a P,
}

/// SQS event handler linking ledgerized transactions back onto goal contributions (`SG-35`).
pub struct PlanningEventConsumer<'a, R> {
    pub planning: &'a R,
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

/// Summary returned by [`run_reconciliation_sweep`] for observability and testing (`SG-36`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SweepReport {
    /// Contributions and reversals republished by this run.
    pub pending_count: usize,
    /// Republished entries pending for more than one hour.
    pub stale_count: usize,
    /// Contributions whose `GoalContributionRecorded` was republished.
    pub republished_contribution_ids: Vec<GoalContributionId>,
    /// Contributions whose `GoalContributionReversed` was republished.
    pub republished_reversal_contribution_ids: Vec<GoalContributionId>,
    /// Contributions this run marked `ledger_failed_at` after `MAX_LEDGER_ATTEMPTS` republishes.
    pub failed_contribution_ids: Vec<GoalContributionId>,
}

impl<R> PlanningEventConsumer<'_, R>
where
    R: SavingsGoalRepository,
{
    /// Processes one [`DomainEvent`]; unrelated events are acknowledged without action.
    pub async fn handle_event(&self, event: &DomainEvent) -> Result<(), DomainError> {
        match event {
            DomainEvent::Ledger(LedgerEvent::GoalContributionLedgerized {
                family_id,
                contribution_id,
                transaction_id,
                ..
            }) => {
                self.planning
                    .link_contribution_transaction(*family_id, *contribution_id, *transaction_id)
                    .await
            }
            DomainEvent::Ledger(LedgerEvent::GoalContributionReversalLedgerized {
                family_id,
                contribution_id,
                reversal_transaction_id,
                ..
            }) => {
                self.planning
                    .link_contribution_reversal_transaction(
                        *family_id,
                        *contribution_id,
                        *reversal_transaction_id,
                    )
                    .await
            }
            _ => Ok(()),
        }
    }
}

impl<R> EventHandler for PlanningEventConsumer<'_, R>
where
    R: SavingsGoalRepository,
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

/// Dispatches one `planning_events` invocation and returns the serialized response payload.
pub async fn handle<R, P>(
    ports: &Ports<'_, R, P>,
    input: WorkerInput,
    now: DateTime<Utc>,
) -> Result<Value, DomainError>
where
    R: SavingsGoalRepository,
    P: EventPublisher,
{
    match input {
        WorkerInput::Sqs(event) => {
            let response = handle_sqs_batch(ports.planning, &event).await;
            serde_json::to_value(response).map_err(|err| DomainError::Internal {
                message: format!("Cannot serialize SQS batch response: {err}"),
            })
        }
        WorkerInput::Job(ScheduledJob {
            job: JobKind::ReconciliationSweep,
        }) => {
            let report = run_reconciliation_sweep(ports.planning, ports.publisher, now).await?;
            Ok(json!({
                "job": "reconciliation_sweep",
                "pending_count": report.pending_count,
                "stale_count": report.stale_count,
                "republished_contribution_ids": report.republished_contribution_ids,
                "republished_reversal_contribution_ids": report.republished_reversal_contribution_ids,
                "failed_contribution_ids": report.failed_contribution_ids,
            }))
        }
    }
}

/// Handles one SQS batch for `planning_events` (`SG-35`).
pub async fn handle_sqs_batch<R>(planning: &R, event: &SqsEvent) -> SqsBatchResponse
where
    R: SavingsGoalRepository,
{
    let handler = PlanningEventConsumer { planning };
    consumer::consume_batch(&handler, &event.records).await
}

/// Claims contributions expecting a ledger row for `>= 10` minutes, republishes
/// `GoalContributionRecorded` / `GoalContributionReversed`, and emits CloudWatch EMF count metrics
/// (`SG-36`).
pub async fn run_reconciliation_sweep<R, P>(
    planning: &R,
    publisher: &P,
    now: DateTime<Utc>,
) -> Result<SweepReport, DomainError>
where
    R: SavingsGoalRepository,
    P: EventPublisher,
{
    run_reconciliation_sweep_with_emitter(planning, publisher, now, emit_sweep_metrics).await
}

async fn run_reconciliation_sweep_with_emitter<R, P, F>(
    planning: &R,
    publisher: &P,
    now: DateTime<Utc>,
    mut emit_metrics: F,
) -> Result<SweepReport, DomainError>
where
    R: SavingsGoalRepository,
    P: EventPublisher,
    F: FnMut(&SweepReport, DateTime<Utc>),
{
    let cutoff = now - TimeDelta::minutes(PENDING_THRESHOLD_MINUTES);
    let claim = planning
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
        failed_count = report.failed_contribution_ids.len(),
        "goal contribution reconciliation sweep completed"
    );
    Ok(report)
}

fn collect_sweep_events(claim: &ContributionSweepClaim, now: DateTime<Utc>) -> Vec<DomainEvent> {
    claim
        .recorded
        .iter()
        .map(|entry| entry.contribution.to_recorded_event(&entry.goal_name, now))
        .chain(
            claim
                .reversed
                .iter()
                .filter_map(domain::planning::GoalContribution::to_reversed_event),
        )
        .collect()
}

fn build_sweep_report(claim: &ContributionSweepClaim, now: DateTime<Utc>) -> SweepReport {
    let is_stale = |since: DateTime<Utc>| {
        now.signed_duration_since(since) > TimeDelta::hours(STALE_THRESHOLD_HOURS)
    };
    let stale_contributions = claim
        .recorded
        .iter()
        .filter(|entry| is_stale(entry.contribution.created_at()))
        .count();
    let stale_reversals = claim
        .reversed
        .iter()
        .filter(|entry| entry.reversed_at().is_some_and(is_stale))
        .count();
    SweepReport {
        pending_count: claim.recorded.len() + claim.reversed.len(),
        stale_count: stale_contributions + stale_reversals,
        republished_contribution_ids: claim
            .recorded
            .iter()
            .map(|entry: &PendingContributionLedgerization| entry.contribution.id())
            .collect(),
        republished_reversal_contribution_ids: claim.reversed.iter().map(|c| c.id()).collect(),
        failed_contribution_ids: claim.newly_failed.clone(),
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
        METRIC_FAILED_NAME: report.failed_contribution_ids.len(),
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
        ledger::AccountAccess,
        planning::{
            ContributionIdempotencyPayload, ContributionListFilter, GoalContribution,
            GoalContributionParams, GoalName, RecordContributionOutcome, SavingsGoal,
        },
        shared_kernel::{
            AccountId, CurrencyCode, FamilyId, GoalId, MemberId, NonNegativeMoney, PositiveMoney,
            TransactionId, Updated,
        },
    };
    use infrastructure::events::SpyPublisher;

    struct OnePendingRepo(PendingContributionLedgerization, GoalContributionId);

    fn not_found(goal_id: GoalId) -> DomainError {
        domain::planning::PlanningError::GoalNotFound { goal_id }.into()
    }

    impl SavingsGoalRepository for OnePendingRepo {
        async fn find_by_id(
            &self,
            _: FamilyId,
            _: GoalId,
        ) -> Result<Option<SavingsGoal>, DomainError> {
            Ok(None)
        }
        async fn find_with_saved(
            &self,
            _: FamilyId,
            _: GoalId,
        ) -> Result<Option<(SavingsGoal, NonNegativeMoney)>, DomainError> {
            Ok(None)
        }
        async fn list_for_family(
            &self,
            _: FamilyId,
        ) -> Result<Vec<(SavingsGoal, NonNegativeMoney)>, DomainError> {
            Ok(Vec::new())
        }
        async fn insert_new(&self, _: &SavingsGoal) -> Result<(), DomainError> {
            Ok(())
        }
        async fn update<
            T: Send,
            F: Fn(
                    &mut SavingsGoal,
                    &NonNegativeMoney,
                ) -> Result<(T, Vec<DomainEvent>), DomainError>
                + Send
                + Sync,
        >(
            &self,
            _: FamilyId,
            id: GoalId,
            _: F,
        ) -> Result<Updated<T>, DomainError> {
            Err(not_found(id))
        }
        async fn record_contribution<
            F: Fn(
                    &mut SavingsGoal,
                    &NonNegativeMoney,
                    Option<&AccountAccess>,
                    Option<&AccountAccess>,
                ) -> Result<(GoalContribution, Vec<DomainEvent>), DomainError>
                + Send
                + Sync,
        >(
            &self,
            _: FamilyId,
            id: GoalId,
            _: Uuid,
            _: &ContributionIdempotencyPayload,
            _: F,
        ) -> Result<(RecordContributionOutcome, Vec<DomainEvent>), DomainError> {
            Err(not_found(id))
        }
        async fn reverse_contribution<
            F: Fn(
                    &mut SavingsGoal,
                    &NonNegativeMoney,
                    Option<GoalContributionId>,
                    &mut GoalContribution,
                    Option<&AccountAccess>,
                ) -> Result<Vec<DomainEvent>, DomainError>
                + Send
                + Sync,
        >(
            &self,
            _: FamilyId,
            id: GoalId,
            _: GoalContributionId,
            _: F,
        ) -> Result<(GoalContribution, Vec<DomainEvent>), DomainError> {
            Err(not_found(id))
        }
        async fn list_contributions_keyset(
            &self,
            _: FamilyId,
            _: GoalId,
            _: ContributionListFilter,
        ) -> Result<Vec<GoalContribution>, DomainError> {
            Ok(Vec::new())
        }
        async fn link_contribution_transaction(
            &self,
            _: FamilyId,
            _: GoalContributionId,
            _: TransactionId,
        ) -> Result<(), DomainError> {
            Ok(())
        }
        async fn link_contribution_reversal_transaction(
            &self,
            _: FamilyId,
            _: GoalContributionId,
            _: TransactionId,
        ) -> Result<(), DomainError> {
            Ok(())
        }
        async fn claim_pending_ledgerization(
            &self,
            _: DateTime<Utc>,
            _: DateTime<Utc>,
            _: u32,
        ) -> Result<ContributionSweepClaim, DomainError> {
            Ok(ContributionSweepClaim {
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
        let pending = PendingContributionLedgerization {
            contribution: GoalContribution::reconstitute(GoalContributionParams {
                id: GoalContributionId::now_v7(),
                goal_id: GoalId::new_v4(),
                family_id: FamilyId::new_v4(),
                amount: PositiveMoney::new(Decimal::new(10_000, 2), eur).unwrap(),
                contributed_date: NaiveDate::from_ymd_opt(2026, 12, 14).unwrap(),
                source_account_id: Some(AccountId::new_v4()),
                destination_account_id: Some(AccountId::new_v4()),
                recorded_by: MemberId::new_v4(),
                note: None,
                linked_transaction_id: None,
                idempotency_key: Uuid::new_v4(),
                created_at: now - TimeDelta::hours(2),
                reversed_at: None,
                reversed_by: None,
                reversal_transaction_id: None,
                ledger_attempts: 1,
                ledger_failed_at: None,
            }),
            goal_name: GoalName::try_new("Summer trip").unwrap(),
        };
        let repo = OnePendingRepo(pending, GoalContributionId::now_v7());
        let publisher = SpyPublisher::failing("eventbridge down");
        let mut emitted = Vec::new();
        let err = run_reconciliation_sweep_with_emitter(&repo, &publisher, now, |report, _| {
            emitted.push((
                report.pending_count,
                report.stale_count,
                report.failed_contribution_ids.len(),
            ));
        })
        .await;
        assert!(err.is_err());
        assert_eq!(emitted, vec![(1, 1, 1)]);
    }
}
