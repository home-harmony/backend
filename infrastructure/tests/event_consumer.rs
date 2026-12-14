//! Behaviour of the EventBridge → SQS consumer harness, using in-memory fakes (no AWS).

use std::collections::BTreeSet;
use std::sync::Mutex;

use aws_lambda_events::event::sqs::SqsMessage;
use chrono::{DateTime, Utc};
use serde_json::json;

use domain::{
    errors::DomainError,
    events::DomainEvent,
    family::FamilyEvent,
    shared_kernel::{FamilyId, MemberId},
};
use infrastructure::events::consumer::{EventHandler, batch_response, consume_batch};

/// Fails for every family id in `failing`; records the families it was called with.
struct FakeHandler {
    failing: BTreeSet<FamilyId>,
    seen: Mutex<Vec<FamilyId>>,
}

impl FakeHandler {
    fn new(failing: &[FamilyId]) -> Self {
        Self {
            failing: failing.iter().copied().collect(),
            seen: Mutex::new(Vec::new()),
        }
    }

    fn seen(&self) -> Vec<FamilyId> {
        self.seen
            .lock()
            .map(|seen| seen.clone())
            .unwrap_or_default()
    }
}

impl EventHandler for FakeHandler {
    async fn handle(&self, event: &DomainEvent) -> Result<(), DomainError> {
        let DomainEvent::Family(FamilyEvent::MemberRemoved { family_id, .. }) = event else {
            return Ok(());
        };
        if let Ok(mut seen) = self.seen.lock() {
            seen.push(*family_id);
        }
        if self.failing.contains(family_id) {
            return Err(DomainError::Internal {
                message: "boom".to_owned(),
            });
        }
        Ok(())
    }
}

fn event_for(family_id: FamilyId) -> DomainEvent {
    DomainEvent::Family(FamilyEvent::MemberRemoved {
        family_id,
        member_id: MemberId::new_v4(),
        removed_by: MemberId::new_v4(),
        occurred_at: DateTime::<Utc>::UNIX_EPOCH,
    })
}

fn record(message_id: &str, event: &DomainEvent) -> SqsMessage {
    let envelope = json!({
        "version": "0",
        "detail-type": event.detail_type(),
        "source": "familyledger.test",
        "detail": event,
    });
    raw_record(message_id, &envelope.to_string())
}

fn raw_record(message_id: &str, body: &str) -> SqsMessage {
    let mut message = SqsMessage::default();
    message.message_id = Some(message_id.to_owned());
    message.body = Some(body.to_owned());
    message
}

fn bodyless_record(message_id: &str) -> SqsMessage {
    let mut message = SqsMessage::default();
    message.message_id = Some(message_id.to_owned());
    message
}

fn failed_ids(failed: &aws_lambda_events::event::sqs::SqsBatchResponse) -> Vec<&str> {
    failed
        .batch_item_failures
        .iter()
        .map(|failure| failure.item_identifier.as_str())
        .collect()
}

#[tokio::test]
async fn all_ok_batch_reports_no_failures() {
    let families: Vec<FamilyId> = (0..3).map(|_| FamilyId::new_v4()).collect();
    let records: Vec<SqsMessage> = families
        .iter()
        .enumerate()
        .map(|(i, family)| record(&format!("m{i}"), &event_for(*family)))
        .collect();
    let handler = FakeHandler::new(&[]);

    let response = consume_batch(&handler, &records).await;

    assert!(response.batch_item_failures.is_empty());
    assert_eq!(handler.seen(), families, "handled once each, in order");
}

#[tokio::test]
async fn one_handler_error_reports_exactly_that_message() {
    let families: Vec<FamilyId> = (0..3).map(|_| FamilyId::new_v4()).collect();
    let records: Vec<SqsMessage> = families
        .iter()
        .enumerate()
        .map(|(i, family)| record(&format!("m{i}"), &event_for(*family)))
        .collect();
    let handler = FakeHandler::new(&[families[1]]);

    let response = consume_batch(&handler, &records).await;

    assert_eq!(failed_ids(&response), vec!["m1"]);
    assert_eq!(handler.seen().len(), 3, "a failure does not stop the batch");
}

#[tokio::test]
async fn malformed_bodies_are_reported_failed_without_calling_the_handler() {
    let family = FamilyId::new_v4();
    let unknown_type = json!({ "detail": { "event_type": "no_such_event" } }).to_string();
    let records = vec![
        raw_record("bad-json", "not json"),
        raw_record("unknown-type", &unknown_type),
        bodyless_record("no-body"),
        record("good", &event_for(family)),
    ];
    let handler = FakeHandler::new(&[]);

    let response = consume_batch(&handler, &records).await;

    assert_eq!(
        failed_ids(&response),
        vec!["bad-json", "no-body", "unknown-type"]
    );
    assert_eq!(handler.seen(), vec![family]);
}

#[test]
fn batch_response_serializes_to_the_lambda_wire_format() {
    let failed: BTreeSet<String> = ["b".to_owned(), "a".to_owned()].into();

    let value = serde_json::to_value(batch_response(&failed)).unwrap_or_default();

    assert_eq!(
        value,
        json!({ "batchItemFailures": [
            { "itemIdentifier": "a" },
            { "itemIdentifier": "b" },
        ]})
    );
}
