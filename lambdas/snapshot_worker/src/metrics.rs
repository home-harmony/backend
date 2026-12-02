//! CloudWatch Embedded Metric Format (EMF) observability helpers for `snapshot_worker`.

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use tracing::info;

const EMF_NAMESPACE: &str = "HomeHarmony/SnapshotWorker";

/// Invocation mode dimension recorded in CloudWatch metrics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerKind {
    SqsBatch,
    NightlySweep,
    MonthEndClose,
}

/// Aggregated counts and elapsed wall-clock time for a single worker run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RebuildStats {
    pub trigger: TriggerKind,
    pub accounts_repaired: usize,
    pub snapshots_rebuilt: usize,
    pub duration_ms: u64,
}

impl TriggerKind {
    /// Returns the CloudWatch dimension value for this trigger.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SqsBatch => "sqs_batch",
            Self::NightlySweep => "nightly_sweep",
            Self::MonthEndClose => "month_end_close",
        }
    }
}

/// Builds a CloudWatch Embedded Metric Format v1 JSON object for `stats`.
#[must_use]
pub fn build_emf_payload(stats: &RebuildStats, now: DateTime<Utc>) -> Value {
    json!({
        "_aws": {
            "Timestamp": now.timestamp_millis(),
            "CloudWatchMetrics": [
                {
                    "Namespace": EMF_NAMESPACE,
                    "Dimensions": [["trigger"]],
                    "Metrics": [
                        { "Name": "AccountsRepaired", "Unit": "Count" },
                        { "Name": "SnapshotsRebuilt", "Unit": "Count" },
                        { "Name": "RebuildDurationMs", "Unit": "Milliseconds" }
                    ]
                }
            ]
        },
        "trigger": stats.trigger.as_str(),
        "AccountsRepaired": stats.accounts_repaired,
        "SnapshotsRebuilt": stats.snapshots_rebuilt,
        "RebuildDurationMs": stats.duration_ms
    })
}

/// Emits an EMF log line to stdout and records structured `tracing` observability fields.
pub fn log_emf_metric(stats: &RebuildStats, now: DateTime<Utc>) {
    let payload = build_emf_payload(stats, now);
    println!("{payload}");
    info!(
        trigger = stats.trigger.as_str(),
        accounts_repaired = stats.accounts_repaired,
        snapshots_rebuilt = stats.snapshots_rebuilt,
        duration_ms = stats.duration_ms,
        "snapshot_worker run completed"
    );
}
