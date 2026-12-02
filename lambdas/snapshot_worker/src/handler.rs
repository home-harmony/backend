//! Invocation dispatcher and workflows for `snapshot_worker` (SQS batch + scheduled triggers).

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Instant,
};

use anyhow::Result;
use aws_lambda_events::sqs::{BatchItemFailure, SqsBatchResponse, SqsEvent, SqsMessage};
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Value;
use tracing::{error, info, warn};

use domain::{
    entities::{AccountBalanceSnapshot, compute_snapshots_forward, ensure_month_closed},
    errors::DomainError,
    events::DomainEvent,
    ports::{AccountSnapshotRepository, EventPublisher, RebuildScope, SnapshotMaintenanceReader},
    value_objects::{AccountId, FamilyId, YearMonth},
};

use crate::{
    events::{ScheduledTrigger, extract_sqs_targets},
    metrics::{RebuildStats, TriggerKind, log_emf_metric},
};

/// Injected infrastructure dependencies for `snapshot_worker` handlers.
pub struct WorkerDeps<S, M, P> {
    pub snapshot_repo: Arc<S>,
    pub maintenance_reader: Arc<M>,
    pub publisher: Arc<P>,
}

/// Summary report returned for scheduled EventBridge invocations (`NightlySweep`, `MonthEndClose`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ScheduledRunReport {
    pub trigger: String,
    pub accounts_repaired: usize,
    pub snapshots_rebuilt: usize,
    pub skipped_unclosed_month: Option<YearMonth>,
    pub failures: usize,
}

/// Unified Lambda response serialized directly by `lambda_runtime`.
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum WorkerOutput {
    Sqs(SqsBatchResponse),
    Scheduled(ScheduledRunReport),
}

struct CoalescedTarget {
    from_month: YearMonth,
    message_ids: Vec<String>,
}

/// Dispatches an incoming Lambda payload as either an SQS batch or a scheduled trigger.
pub async fn handle_payload<S, M, P>(
    deps: &WorkerDeps<S, M, P>,
    payload: Value,
    now: DateTime<Utc>,
) -> Result<WorkerOutput>
where
    S: AccountSnapshotRepository,
    M: SnapshotMaintenanceReader,
    P: EventPublisher,
{
    if payload.get("Records").is_some() {
        let event: SqsEvent = serde_json::from_value(payload)?;
        return Ok(WorkerOutput::Sqs(handle_sqs_event(deps, event, now).await));
    }
    let trigger: ScheduledTrigger = serde_json::from_value(payload)?;
    Ok(WorkerOutput::Scheduled(
        handle_scheduled_trigger(deps, trigger, now).await?,
    ))
}

#[derive(Default)]
struct RunCounters {
    accounts_repaired: usize,
    snapshots_rebuilt: usize,
    failures: usize,
}

impl RunCounters {
    fn record_success(&mut self, count: usize) {
        self.snapshots_rebuilt += count;
        if count > 0 {
            self.accounts_repaired += 1;
        }
    }

    fn finish(
        self,
        trigger: TriggerKind,
        started: Instant,
        now: DateTime<Utc>,
    ) -> ScheduledRunReport {
        log_emf_metric(
            &RebuildStats {
                trigger,
                accounts_repaired: self.accounts_repaired,
                snapshots_rebuilt: self.snapshots_rebuilt,
                duration_ms: elapsed_ms(started),
            },
            now,
        );
        ScheduledRunReport {
            trigger: trigger.as_str().to_owned(),
            accounts_repaired: self.accounts_repaired,
            snapshots_rebuilt: self.snapshots_rebuilt,
            skipped_unclosed_month: None,
            failures: self.failures,
        }
    }
}

async fn handle_sqs_event<S, M, P>(
    deps: &WorkerDeps<S, M, P>,
    event: SqsEvent,
    now: DateTime<Utc>,
) -> SqsBatchResponse
where
    S: AccountSnapshotRepository,
    P: EventPublisher,
{
    let started = Instant::now();
    let (coalesced, mut failed_ids) = collect_sqs_targets(event.records);
    let mut counters = RunCounters::default();

    for ((family_id, account_id), target) in coalesced {
        process_sqs_target(
            deps,
            family_id,
            account_id,
            target,
            now,
            &mut counters,
            &mut failed_ids,
        )
        .await;
    }

    log_emf_metric(
        &RebuildStats {
            trigger: TriggerKind::SqsBatch,
            accounts_repaired: counters.accounts_repaired,
            snapshots_rebuilt: counters.snapshots_rebuilt,
            duration_ms: elapsed_ms(started),
        },
        now,
    );
    build_sqs_batch_response(failed_ids)
}

async fn process_sqs_target<S, M, P>(
    deps: &WorkerDeps<S, M, P>,
    family_id: FamilyId,
    account_id: AccountId,
    target: CoalescedTarget,
    now: DateTime<Utc>,
    counters: &mut RunCounters,
    failed_ids: &mut BTreeSet<String>,
) where
    S: AccountSnapshotRepository,
    P: EventPublisher,
{
    match rebuild_and_publish(
        deps,
        family_id,
        account_id,
        target.from_month,
        RebuildScope::ExistingOnly,
        now,
    )
    .await
    {
        Ok(count) => counters.record_success(count),
        Err(_) => {
            for id in target.message_ids {
                record_failed_id(failed_ids, &id);
            }
        }
    }
}

async fn handle_scheduled_trigger<S, M, P>(
    deps: &WorkerDeps<S, M, P>,
    trigger: ScheduledTrigger,
    now: DateTime<Utc>,
) -> Result<ScheduledRunReport>
where
    S: AccountSnapshotRepository,
    M: SnapshotMaintenanceReader,
    P: EventPublisher,
{
    match trigger {
        ScheduledTrigger::NightlySweep => handle_nightly_sweep(deps, now).await,
        ScheduledTrigger::MonthEndClose => handle_month_end_close(deps, now).await,
    }
}

async fn handle_nightly_sweep<S, M, P>(
    deps: &WorkerDeps<S, M, P>,
    now: DateTime<Utc>,
) -> Result<ScheduledRunReport>
where
    S: AccountSnapshotRepository,
    M: SnapshotMaintenanceReader,
    P: EventPublisher,
{
    let started = Instant::now();
    let stale_accounts = deps
        .maintenance_reader
        .find_stale_snapshot_accounts()
        .await?;
    let mut counters = RunCounters::default();

    for item in stale_accounts {
        let from_month = YearMonth::from_utc(item.earliest_affected_occurred_at)?;
        let res = rebuild_and_publish(
            deps,
            item.family_id,
            item.account_id,
            from_month,
            RebuildScope::ExistingOnly,
            now,
        )
        .await;
        accumulate_result(&mut counters, res);
    }

    Ok(counters.finish(TriggerKind::NightlySweep, started, now))
}

async fn handle_month_end_close<S, M, P>(
    deps: &WorkerDeps<S, M, P>,
    now: DateTime<Utc>,
) -> Result<ScheduledRunReport>
where
    S: AccountSnapshotRepository,
    M: SnapshotMaintenanceReader,
    P: EventPublisher,
{
    let started = Instant::now();
    let target_month = YearMonth::from_utc(now)?.prev_month()?;
    if let Err(DomainError::MonthNotClosed { year_month }) = ensure_month_closed(target_month, now)
    {
        return Ok(skip_unclosed_month(year_month, started, now));
    }

    let targets = deps
        .maintenance_reader
        .list_active_accounts_for_close()
        .await?;
    let mut counters = RunCounters::default();
    for target in targets {
        let res = rebuild_and_publish(
            deps,
            target.family_id,
            target.account_id,
            target_month,
            RebuildScope::CloseMonth,
            now,
        )
        .await;
        accumulate_result(&mut counters, res);
    }

    Ok(counters.finish(TriggerKind::MonthEndClose, started, now))
}

fn skip_unclosed_month(
    year_month: YearMonth,
    started: Instant,
    now: DateTime<Utc>,
) -> ScheduledRunReport {
    info!(%year_month, %now, "Skipping month-end close inside WATERMARK_LAG");
    log_emf_metric(
        &RebuildStats {
            trigger: TriggerKind::MonthEndClose,
            accounts_repaired: 0,
            snapshots_rebuilt: 0,
            duration_ms: elapsed_ms(started),
        },
        now,
    );
    ScheduledRunReport {
        trigger: TriggerKind::MonthEndClose.as_str().to_owned(),
        accounts_repaired: 0,
        snapshots_rebuilt: 0,
        skipped_unclosed_month: Some(year_month),
        failures: 0,
    }
}

fn accumulate_result(counters: &mut RunCounters, res: Result<usize, DomainError>) {
    match res {
        Ok(count) => counters.record_success(count),
        Err(_) => counters.failures += 1,
    }
}

fn collect_sqs_targets(
    records: Vec<SqsMessage>,
) -> (
    BTreeMap<(FamilyId, AccountId), CoalescedTarget>,
    BTreeSet<String>,
) {
    let mut coalesced: BTreeMap<(FamilyId, AccountId), CoalescedTarget> = BTreeMap::new();
    let mut failed_ids = BTreeSet::new();

    for record in records {
        let msg_id = record.message_id.unwrap_or_default();
        let Some(body) = record.body.as_deref() else {
            warn!(message_id = %msg_id, "SQS record missing body");
            record_failed_id(&mut failed_ids, &msg_id);
            continue;
        };
        let Ok(targets) = extract_sqs_targets(body) else {
            warn!(message_id = %msg_id, "Failed to parse SQS EventBridge message");
            record_failed_id(&mut failed_ids, &msg_id);
            continue;
        };
        insert_record_targets(&mut coalesced, &msg_id, targets);
    }
    (coalesced, failed_ids)
}

fn record_failed_id(failed_ids: &mut BTreeSet<String>, msg_id: &str) {
    if !msg_id.is_empty() {
        failed_ids.insert(msg_id.to_owned());
    }
}

fn insert_record_targets(
    coalesced: &mut BTreeMap<(FamilyId, AccountId), CoalescedTarget>,
    msg_id: &str,
    targets: Vec<crate::events::RebuildTarget>,
) {
    for target in targets {
        let entry = coalesced
            .entry((target.family_id, target.account_id))
            .or_insert_with(|| CoalescedTarget {
                from_month: target.from_month,
                message_ids: Vec::new(),
            });
        entry.from_month = entry.from_month.min(target.from_month);
        if !msg_id.is_empty() {
            entry.message_ids.push(msg_id.to_owned());
        }
    }
}

async fn rebuild_and_publish<S, M, P>(
    deps: &WorkerDeps<S, M, P>,
    family_id: FamilyId,
    account_id: AccountId,
    from_month: YearMonth,
    scope: RebuildScope,
    now: DateTime<Utc>,
) -> Result<usize, DomainError>
where
    S: AccountSnapshotRepository,
    P: EventPublisher,
{
    let result = deps
        .snapshot_repo
        .rebuild_forward(
            family_id,
            account_id,
            from_month,
            scope,
            now,
            compute_snapshots_forward,
        )
        .await;
    handle_rebuild_outcome(&*deps.publisher, family_id, account_id, from_month, result).await
}

async fn handle_rebuild_outcome<P: EventPublisher>(
    publisher: &P,
    family_id: FamilyId,
    account_id: AccountId,
    from_month: YearMonth,
    result: Result<Vec<AccountBalanceSnapshot>, DomainError>,
) -> Result<usize, DomainError> {
    match result {
        Ok(persisted) => {
            if !persisted.is_empty() {
                publish_best_effort(publisher, &persisted).await;
            }
            Ok(persisted.len())
        }
        Err(DomainError::AccountNotFound { .. }) => {
            info!(%family_id, %account_id, "Skipping snapshot rebuild for missing account");
            Ok(0)
        }
        Err(DomainError::MonthNotClosed { year_month }) => {
            info!(%family_id, %account_id, %year_month, "Skipping rebuild for unclosed month");
            Ok(0)
        }
        Err(err) => {
            error!(%family_id, %account_id, %from_month, error = %err, "Snapshot rebuild failed");
            Err(err)
        }
    }
}

async fn publish_best_effort<P: EventPublisher>(
    publisher: &P,
    snapshots: &[AccountBalanceSnapshot],
) {
    let events: Vec<DomainEvent> = snapshots
        .iter()
        .map(AccountBalanceSnapshot::snapshotted_event)
        .collect();
    if let Err(err) = publisher.publish(&events).await {
        warn!(error = %err, count = events.len(), "Best-effort EventBridge publish failed in snapshot_worker");
    }
}

fn build_sqs_batch_response(failed_ids: BTreeSet<String>) -> SqsBatchResponse {
    let failures = failed_ids
        .into_iter()
        .map(|item_identifier| {
            let mut item = BatchItemFailure::default();
            item.item_identifier = item_identifier;
            item
        })
        .collect();
    let mut resp = SqsBatchResponse::default();
    resp.batch_item_failures = failures;
    resp
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}
