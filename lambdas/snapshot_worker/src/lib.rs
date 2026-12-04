//! FamilyLedger snapshot worker: keeps watermarked `AccountBalanceSnapshot`s close to the ledger
//! (ADR-0006). Balances are exact without it; the worker only shrinks the watermark delta.
//!
//! Triggers (see `infrastructure/sam/services-template.yaml`):
//! - EventBridge rule → Standard SQS queue (5 s batch window, `ReportBatchItemFailures`) + DLQ
//!   for `TransactionRecorded` / `TransactionReversed` / `TransactionDeleted`;
//! - EventBridge Scheduler `{"job": "nightly_sweep"}` (02:30 UTC);
//! - EventBridge Scheduler `{"job": "month_end_close"}` (1st of the month, 00:10 UTC).

pub mod targets;
pub mod worker;

pub use worker::{JobKind, Ports, ScheduledJob, WorkerInput, handle, parse_input};
