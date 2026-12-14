//! HTTP handlers and shared path / parsing / event helpers for `recurring_service`.

mod items;
mod records;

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
    shared_kernel::{
        CurrencyCode, EventPublisher, RecurringPaymentId, RecurringPaymentRecordId, SignedMoney,
    },
};

use crate::dto::MoneyInput;

pub use items::{
    delete_recurring_payment, get_recurring_payment, get_recurring_payments,
    post_recurring_payment, put_recurring_payment,
};
pub use records::{get_records, post_record, post_reverse_record};

const MAX_DECIMAL_SCALE: u32 = 4;
const MAX_NUMERIC_19_4_UNITS: u128 = 9_999_999_999_999_999_999;
const MAX_NUMERIC_19_4: Decimal = Decimal::from_parts(
    MAX_NUMERIC_19_4_UNITS as u32,
    (MAX_NUMERIC_19_4_UNITS >> 32) as u32,
    0,
    false,
    MAX_DECIMAL_SCALE,
);

fn parse_path_recurring_payment_id(raw_id: &str) -> Result<RecurringPaymentId, Box<Response>> {
    raw_id.parse::<RecurringPaymentId>().map_err(|_| {
        Box::new(
            ApiError::problem(
                StatusCode::BAD_REQUEST,
                "INVALID_RECURRING_PAYMENT_ID",
                "Invalid recurring payment ID path parameter; expected UUID v4",
            )
            .into_response(),
        )
    })
}

fn parse_path_record_id(raw_id: &str) -> Result<RecurringPaymentRecordId, Box<Response>> {
    raw_id.parse::<RecurringPaymentRecordId>().map_err(|_| {
        Box::new(
            ApiError::problem(
                StatusCode::BAD_REQUEST,
                "INVALID_RECURRING_RECORD_ID",
                "Invalid recurring payment record ID path parameter; expected UUID v7",
            )
            .into_response(),
        )
    })
}

/// A decimal string within `NUMERIC(19,4)`: at most 4 significant decimal places.
fn parse_numeric_19_4(raw: &str, field: &str) -> Result<Decimal, DomainError> {
    let parsed = Decimal::from_str(raw.trim()).map_err(|_| DomainError::InvariantViolation {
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

/// Any-sign money: the aggregate reports a non-positive amount itself, in its check order
/// (`RC-03`, `RC-23`, `RC-25`).
fn parse_signed_money(input: &MoneyInput, field: &str) -> Result<SignedMoney, DomainError> {
    let amount = parse_numeric_19_4(&input.amount, field)?;
    let currency = CurrencyCode::try_new(&input.currency)?;
    Ok(SignedMoney::new(amount, currency))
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
    use super::*;

    #[test]
    fn max_numeric_19_4_matches_aurora_dsql_column_bound() {
        assert_eq!(MAX_NUMERIC_19_4.to_string(), "999999999999999.9999");
    }

    #[test]
    fn parse_numeric_19_4_keeps_wire_scale_and_rejects_garbage() {
        assert_eq!(
            parse_numeric_19_4("450.00", "amount").unwrap().to_string(),
            "450.00"
        );
        assert_eq!(
            parse_numeric_19_4("10.50000", "amount")
                .unwrap()
                .to_string(),
            "10.5"
        );
        for raw in ["1000000000000000", "0.00001", "abc", ""] {
            assert!(
                matches!(
                    parse_numeric_19_4(raw, "amount"),
                    Err(DomainError::InvariantViolation { .. })
                ),
                "raw={raw}"
            );
        }
    }

    #[test]
    fn parse_signed_money_keeps_non_positive_amounts_for_the_domain() {
        let money = parse_signed_money(
            &MoneyInput {
                amount: "-10.00".to_owned(),
                currency: "MDL".to_owned(),
            },
            "amount",
        )
        .unwrap();
        assert_eq!(money.amount().to_string(), "-10.00");
    }
}
