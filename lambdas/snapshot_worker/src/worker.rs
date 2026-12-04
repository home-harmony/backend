//! Snapshot worker jobs (ADR-0006, `A6`): SQS event rebuilds, nightly sweep, month-end close.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use aws_lambda_events::event::sqs::{SqsEvent, SqsMessage};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{error, info, warn};

use accounts_service::rebuild_account_snapshots;
use domain::{
    accounts::{
        AccountBalanceSnapshot, AccountSnapshotRepository, PaymentAccountRepository, RebuildScope,
    },
    errors::DomainError,
    events::DomainEvent,
    shared_kernel::{EventPublisher, YearMonth},
};

use crate::targets::{AccountKey, affected_accounts, merge_earliest};

const METRIC_NAMESPACE: &str = "FamilyLedger/Snapshots";

/// Ports the worker needs; borrowed so one set of adapters serves every invocation.
pub struct Ports<'a, R, S, P> {
    pub accounts: &'a R,
    pub snapshots: &'a S,
    pub publisher: &'a P,
}

/// One Lambda invocation: an SQS batch or an EventBridge Scheduler job.
#[derive(Debug)]
pub enum WorkerInput {
    Sqs(SqsEvent),
    Job(ScheduledJob),
}

/// Scheduler payload, e.g. `{"job": "nightly_sweep"}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
pub struct ScheduledJob {
    pub job: JobKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobKind {
    NightlySweep,
    MonthEndClose,
}

/// The EventBridge envelope SQS delivers; only `detail` (the [`DomainEvent`]) is used.
#[derive(Debug, Deserialize)]
struct EventEnvelope {
    detail: DomainEvent,
}

/// Classifies a raw invocation payload: objects with a `job` key are scheduler jobs.
pub fn parse_input(payload: Value) -> Result<WorkerInput, serde_json::Error> {
    if payload.get("job").is_some() {
        return serde_json::from_value(payload).map(WorkerInput::Job);
    }
    serde_json::from_value(payload).map(WorkerInput::Sqs)
}

/// Dispatches one invocation and returns the Lambda response payload.
pub async fn handle<R, S, P>(
    ports: &Ports<'_, R, S, P>,
    input: WorkerInput,
    now: DateTime<Utc>,
) -> Result<Value, DomainError>
where
    R: PaymentAccountRepository,
    S: AccountSnapshotRepository,
    P: EventPublisher,
{
    match input {
        WorkerInput::Sqs(event) => Ok(handle_sqs_batch(ports, &event, now).await),
        WorkerInput::Job(ScheduledJob {
            job: JobKind::NightlySweep,
        }) => run_nightly_sweep(ports, now).await,
        WorkerInput::Job(ScheduledJob {
            job: JobKind::MonthEndClose,
        }) => run_month_end_close(ports, now).await,
    }
}

/// Collapses the batch to one `FromMonth` rebuild per account (earliest month wins) and reports
/// partial failures so SQS retries only the messages whose accounts failed.
pub async fn handle_sqs_batch<R, S, P>(
    ports: &Ports<'_, R, S, P>,
    event: &SqsEvent,
    now: DateTime<Utc>,
) -> Value
where
    R: PaymentAccountRepository,
    S: AccountSnapshotRepository,
    P: EventPublisher,
{
    let plan = plan_batch(&event.records);
    let mut failed = plan.unparseable;
    for (key, month) in &plan.targets {
        if rebuild(ports, *key, RebuildScope::FromMonth(*month), now)
            .await
            .is_err()
        {
            failed.extend(
                plan.messages_by_account
                    .get(key)
                    .into_iter()
                    .flatten()
                    .cloned(),
            );
        }
    }
    batch_response(&failed)
}

/// Repairs every account whose latest snapshot has unabsorbed rows (formula terms (b)/(c)).
/// A non-zero `repaired` count means events were lost or arrived late.
pub async fn run_nightly_sweep<R, S, P>(
    ports: &Ports<'_, R, S, P>,
    now: DateTime<Utc>,
) -> Result<Value, DomainError>
where
    R: PaymentAccountRepository,
    S: AccountSnapshotRepository,
    P: EventPublisher,
{
    let stale = ports.snapshots.find_stale_accounts(now).await?;
    let mut repaired = 0_usize;
    for account in &stale {
        let key = (account.family_id, account.account_id);
        let scope = RebuildScope::FromMonth(account.from_month);
        if rebuild(ports, key, scope, now).await.is_ok() {
            repaired += 1;
        }
    }
    emit_count_metric("StaleSnapshotAccountsRepaired", repaired);
    let failed = stale.len() - repaired;
    info!(
        stale = stale.len(),
        repaired, failed, "nightly snapshot sweep finished"
    );
    fail_if_any("nightly sweep", failed)?;
    Ok(json!({ "job": "nightly_sweep", "stale": stale.len(), "repaired": repaired }))
}

/// Closes the previous UTC month for every active account (`RebuildScope::CloseMonth`).
pub async fn run_month_end_close<R, S, P>(
    ports: &Ports<'_, R, S, P>,
    now: DateTime<Utc>,
) -> Result<Value, DomainError>
where
    R: PaymentAccountRepository,
    S: AccountSnapshotRepository,
    P: EventPublisher,
{
    let month = previous_month(now)?;
    let keys = ports.snapshots.list_active_account_keys().await?;
    let mut closed = 0_usize;
    for key in &keys {
        if rebuild(ports, *key, RebuildScope::CloseMonth(month), now)
            .await
            .is_ok()
        {
            closed += 1;
        }
    }
    let failed = keys.len() - closed;
    info!(%month, accounts = keys.len(), closed, failed, "month-end snapshot close finished");
    fail_if_any("month-end close", failed)?;
    Ok(json!({ "job": "month_end_close", "year_month": month, "closed": closed }))
}

/// The UTC calendar month before the one containing `now`.
pub fn previous_month(now: DateTime<Utc>) -> Result<YearMonth, DomainError> {
    let current = YearMonth::from_utc(now)?;
    if current.month() == 1 {
        return YearMonth::from_ym(current.year() - 1, 12);
    }
    YearMonth::from_ym(current.year(), current.month() - 1)
}

/// Rebuild targets for one SQS batch.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct BatchPlan {
    pub targets: BTreeMap<AccountKey, YearMonth>,
    pub messages_by_account: BTreeMap<AccountKey, BTreeSet<String>>,
    pub unparseable: BTreeSet<String>,
}

/// Parses every record and collapses the batch per account.
pub fn plan_batch(records: &[SqsMessage]) -> BatchPlan {
    let mut plan = BatchPlan::default();
    for record in records {
        let message_id = record.message_id.clone().unwrap_or_default();
        match parse_record(record) {
            Ok(affected) => add_to_plan(&mut plan, &message_id, affected),
            Err(err) => {
                warn!(%message_id, error = %err, "unparseable snapshot worker message");
                plan.unparseable.insert(message_id);
            }
        }
    }
    plan
}

fn add_to_plan(plan: &mut BatchPlan, message_id: &str, affected: Vec<(AccountKey, YearMonth)>) {
    for (key, month) in affected {
        merge_earliest(&mut plan.targets, key, month);
        plan.messages_by_account
            .entry(key)
            .or_default()
            .insert(message_id.to_owned());
    }
}

fn parse_record(record: &SqsMessage) -> Result<Vec<(AccountKey, YearMonth)>, DomainError> {
    let body = record
        .body
        .as_deref()
        .ok_or_else(|| DomainError::Internal {
            message: "SQS message has no body".to_owned(),
        })?;
    let envelope: EventEnvelope =
        serde_json::from_str(body).map_err(|err| DomainError::Internal {
            message: format!("Invalid EventBridge envelope: {err}"),
        })?;
    affected_accounts(&envelope.detail)
}

async fn rebuild<R, S, P>(
    ports: &Ports<'_, R, S, P>,
    (family_id, account_id): AccountKey,
    scope: RebuildScope,
    now: DateTime<Utc>,
) -> Result<Vec<AccountBalanceSnapshot>, DomainError>
where
    R: PaymentAccountRepository,
    S: AccountSnapshotRepository,
    P: EventPublisher,
{
    let started = Instant::now();
    let result = rebuild_account_snapshots(
        ports.accounts,
        ports.snapshots,
        ports.publisher,
        family_id,
        account_id,
        scope,
        now,
    )
    .await;
    let elapsed_ms = started.elapsed().as_millis();
    match &result {
        Ok(rows) => {
            info!(%family_id, %account_id, ?scope, rows = rows.len(), elapsed_ms, "snapshot rebuild")
        }
        Err(err) => {
            error!(%family_id, %account_id, ?scope, error = %err, elapsed_ms, "snapshot rebuild failed")
        }
    }
    result
}

fn batch_response(failed: &BTreeSet<String>) -> Value {
    let failures: Vec<Value> = failed
        .iter()
        .map(|id| json!({ "itemIdentifier": id }))
        .collect();
    json!({ "batchItemFailures": failures })
}

fn fail_if_any(job: &str, failed: usize) -> Result<(), DomainError> {
    if failed == 0 {
        return Ok(());
    }
    Err(DomainError::Internal {
        message: format!("{job}: {failed} account rebuild(s) failed"),
    })
}

/// Emits one CloudWatch Embedded Metric Format line (`Count`).
#[allow(clippy::print_stdout)]
fn emit_count_metric(name: &str, value: usize) {
    let environment = std::env::var("ENVIRONMENT").unwrap_or_else(|_| "dev".to_owned());
    let line = json!({
        "_aws": {
            "Timestamp": Utc::now().timestamp_millis(),
            "CloudWatchMetrics": [{
                "Namespace": METRIC_NAMESPACE,
                "Dimensions": [["Environment"]],
                "Metrics": [{ "Name": name, "Unit": "Count" }],
            }],
        },
        "Environment": environment,
        name: value,
    });
    println!("{line}");
}
