//! Reusable EventBridge → SQS consumer harness with partial batch failures
//! (`ReportBatchItemFailures`).
//!
//! Each SQS record body is an EventBridge envelope whose `detail` is a [`DomainEvent`]. The
//! harness parses it, hands the event to an [`EventHandler`] and reports failed message ids in the
//! [`SqsBatchResponse`] so SQS retries only those messages (and, after `maxReceiveCount`, moves
//! them to the DLQ).
//!
//! Two entry points:
//! - [`consume_batch`]: one handler call per message, in delivery order (standard consumers);
//! - [`parse_domain_event`], [`message_id`] and [`batch_response`]: the building blocks for
//!   consumers that must correlate messages before acting (e.g. `snapshot_worker` collapses a
//!   batch to one rebuild per account and maps a failed rebuild back to its messages).
//!
//! Failure semantics (unchanged from the original `snapshot_worker`):
//! - body missing, not a valid envelope, or `detail` not a known [`DomainEvent`] (unknown
//!   `detail-type` included) → the message is reported as failed (retry → DLQ);
//! - handler returns `Err` → the message is reported as failed;
//! - handler returns `Ok` → the message is acknowledged. This is also how a handler "acks without
//!   action" when a precondition is not met yet or the event is irrelevant to it.

use std::collections::BTreeSet;
use std::future::Future;

use aws_lambda_events::event::sqs::{BatchItemFailure, SqsBatchResponse, SqsMessage};
use serde::Deserialize;
use tracing::warn;

use domain::{errors::DomainError, events::DomainEvent};

/// The EventBridge envelope SQS delivers; only `detail` (the [`DomainEvent`]) is used.
#[derive(Debug, Deserialize)]
struct EventEnvelope {
    detail: DomainEvent,
}

/// Reacts to one [`DomainEvent`] delivered through SQS.
///
/// `Err` marks the message as failed (SQS retry, then DLQ), so handlers must be idempotent.
/// `Ok(())` acknowledges the message, including the "nothing to do (yet)" case.
pub trait EventHandler {
    /// Handles one event; see the trait docs for the meaning of the result.
    fn handle(&self, event: &DomainEvent) -> impl Future<Output = Result<(), DomainError>> + Send;
}

/// Runs `handler` once per record (in order) and reports the records that failed to parse or
/// whose handler call returned an error.
pub async fn consume_batch<H: EventHandler>(
    handler: &H,
    records: &[SqsMessage],
) -> SqsBatchResponse {
    let mut failed = BTreeSet::new();
    for record in records {
        let id = message_id(record);
        if let Err(err) = consume_record(handler, record).await {
            warn!(message_id = %id, error = %err, "event consumer message failed");
            failed.insert(id);
        }
    }
    batch_response(&failed)
}

/// Parses a record body as an EventBridge envelope and returns its `detail`.
pub fn parse_domain_event(record: &SqsMessage) -> Result<DomainEvent, DomainError> {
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
    Ok(envelope.detail)
}

/// The record's SQS message id (empty when absent, as the original worker did).
pub fn message_id(record: &SqsMessage) -> String {
    record.message_id.clone().unwrap_or_default()
}

/// Builds the partial-batch-failure response; ids are reported in sorted order.
pub fn batch_response(failed: &BTreeSet<String>) -> SqsBatchResponse {
    let mut response = SqsBatchResponse::default();
    response.batch_item_failures = failed.iter().map(|id| failure(id)).collect();
    response
}

fn failure(id: &str) -> BatchItemFailure {
    let mut failure = BatchItemFailure::default();
    failure.item_identifier = id.to_owned();
    failure
}

async fn consume_record<H: EventHandler>(
    handler: &H,
    record: &SqsMessage,
) -> Result<(), DomainError> {
    let event = parse_domain_event(record)?;
    handler.handle(&event).await
}
