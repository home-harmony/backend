//! HTTP handlers and shared path/event helpers for `debt_planner_service`.

mod loan_kinds;

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};

use api::errors::ApiError;
use domain::{
    events::DomainEvent,
    shared_kernel::{EventPublisher, LoanKindId},
};

pub use loan_kinds::{delete_loan_kind, get_loan_kinds, post_loan_kinds, put_loan_kind};

fn parse_path_loan_kind_id(raw_id: &str) -> Result<LoanKindId, Box<Response>> {
    raw_id.parse::<LoanKindId>().map_err(|_| {
        Box::new(
            ApiError::problem(
                StatusCode::BAD_REQUEST,
                "INVALID_LOAN_KIND_ID",
                "Invalid loan kind ID path parameter; expected UUID v4",
            )
            .into_response(),
        )
    })
}

async fn publish_best_effort<P: EventPublisher>(publisher: &P, events: &[DomainEvent]) {
    if events.is_empty() {
        return;
    }
    if let Err(err) = publisher.publish(events).await {
        let detail_types: Vec<&str> = events.iter().map(DomainEvent::detail_type).collect();
        tracing::error!(
            error = %err,
            family_id = %events[0].family_id(),
            event_count = events.len(),
            ?detail_types,
            "Best-effort EventBridge publish failed after DB commit"
        );
    }
}
