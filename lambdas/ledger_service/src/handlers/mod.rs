//! HTTP handlers and shared workflow helpers for `ledger_service`.

mod categories;
mod exchange_rates;
mod fx;
mod transactions;

use std::str::FromStr;

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
};
use rust_decimal::Decimal;

use api::errors::ApiError;
use domain::{
    errors::DomainError,
    events::DomainEvent,
    shared_kernel::{CategoryId, EventPublisher, TransactionId},
};

pub use categories::{delete_category, get_categories, post_categories, put_category};
pub use exchange_rates::get_exchange_rate;
pub use transactions::{
    delete_transaction, get_transactions, post_amend_transaction, post_transactions,
    put_transaction_not_allowed,
};

const MAX_DECIMAL_SCALE: u32 = 4;
const MAX_NUMERIC_19_4_UNITS: u128 = 9_999_999_999_999_999_999;
const MAX_NUMERIC_19_4: Decimal = Decimal::from_parts(
    MAX_NUMERIC_19_4_UNITS as u32,
    (MAX_NUMERIC_19_4_UNITS >> 32) as u32,
    0,
    false,
    MAX_DECIMAL_SCALE,
);

fn parse_path_category_id(raw_id: &str) -> Result<CategoryId, Box<Response>> {
    raw_id.parse::<CategoryId>().map_err(|_| {
        Box::new(
            ApiError::problem(
                StatusCode::BAD_REQUEST,
                "INVALID_CATEGORY_ID",
                "Invalid category ID path parameter; expected UUID v4",
            )
            .into_response(),
        )
    })
}

fn parse_path_transaction_id(raw_id: &str) -> Result<TransactionId, Box<Response>> {
    raw_id.parse::<TransactionId>().map_err(|_| {
        Box::new(
            ApiError::problem(
                StatusCode::BAD_REQUEST,
                "INVALID_TRANSACTION_ID",
                "Invalid transaction ID path parameter; expected UUID v7",
            )
            .into_response(),
        )
    })
}

fn parse_numeric_19_4(raw: &str, field: &str) -> Result<Decimal, DomainError> {
    let parsed = Decimal::from_str(raw).map_err(|_| DomainError::InvariantViolation {
        message: format!("Invalid decimal format for {field}"),
    })?;
    if parsed.abs() > MAX_NUMERIC_19_4 {
        return Err(DomainError::InvariantViolation {
            message: format!("{field} exceeds NUMERIC(19,4) maximum magnitude"),
        });
    }
    let normalized = parsed.normalize();
    if normalized.scale() > MAX_DECIMAL_SCALE {
        return Err(DomainError::InvariantViolation {
            message: format!("{field} exceeds maximum scale of {MAX_DECIMAL_SCALE} decimal places"),
        });
    }
    Ok(if parsed.scale() > MAX_DECIMAL_SCALE {
        normalized
    } else {
        parsed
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

#[cfg(test)]
mod tests {
    use rust_decimal_macros::dec;

    use super::*;

    #[test]
    fn max_numeric_19_4_matches_aurora_dsql_column_bound() {
        assert_eq!(MAX_NUMERIC_19_4.to_string(), "999999999999999.9999");
    }

    #[test]
    fn parse_numeric_19_4_accepts_bounds_and_normalizes_trailing_zero_scale() {
        assert_eq!(
            parse_numeric_19_4("999999999999999.9999", "amount").unwrap(),
            dec!(999999999999999.9999)
        );
        assert_eq!(
            parse_numeric_19_4("10.50000", "amount").unwrap(),
            dec!(10.5)
        );
    }

    #[test]
    fn parse_numeric_19_4_rejects_overflow_excessive_scale_and_garbage() {
        for raw in [
            "1000000000000000",
            "-1000000000000000",
            "0.00001",
            "10.12345",
            "abc",
            "",
        ] {
            let err = parse_numeric_19_4(raw, "amount").unwrap_err();
            assert!(
                matches!(err, DomainError::InvariantViolation { .. }),
                "raw={raw}"
            );
        }
    }
}
