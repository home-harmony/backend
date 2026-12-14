//! HTTP handlers and shared path/parsing/event helpers for `debt_planner_service`.

mod loan_kinds;
mod loans;
mod payments;
mod plans;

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
        CurrencyCode, EventPublisher, LoanId, LoanKindId, LoanPaymentId, NonNegativeMoney,
        PositiveMoney,
    },
};

use crate::dto::MoneyInput;

pub use loan_kinds::{delete_loan_kind, get_loan_kinds, post_loan_kinds, put_loan_kind};
pub use loans::{
    delete_loan, get_loan, get_loans, post_link_loan, post_loans, post_unlink_loan, put_loan,
};
pub use payments::{get_loan_payments, post_loan_payment, post_reverse_loan_payment};
pub use plans::{get_stored_repayment_plan, post_generate_repayment_plan};

const MAX_DECIMAL_SCALE: u32 = 4;
const MAX_NUMERIC_19_4_UNITS: u128 = 9_999_999_999_999_999_999;
const MAX_NUMERIC_19_4: Decimal = Decimal::from_parts(
    MAX_NUMERIC_19_4_UNITS as u32,
    (MAX_NUMERIC_19_4_UNITS >> 32) as u32,
    0,
    false,
    MAX_DECIMAL_SCALE,
);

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

fn parse_path_loan_id(raw_id: &str) -> Result<LoanId, Box<Response>> {
    raw_id.parse::<LoanId>().map_err(|_| {
        Box::new(
            ApiError::problem(
                StatusCode::BAD_REQUEST,
                "INVALID_LOAN_ID",
                "Invalid loan ID path parameter; expected UUID v4",
            )
            .into_response(),
        )
    })
}

fn parse_path_loan_payment_id(raw_id: &str) -> Result<LoanPaymentId, Box<Response>> {
    raw_id.parse::<LoanPaymentId>().map_err(|_| {
        Box::new(
            ApiError::problem(
                StatusCode::BAD_REQUEST,
                "INVALID_LOAN_PAYMENT_ID",
                "Invalid loan payment ID path parameter; expected UUID v7",
            )
            .into_response(),
        )
    })
}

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

fn parse_positive_money(input: &MoneyInput, field: &str) -> Result<PositiveMoney, DomainError> {
    let amount = parse_numeric_19_4(&input.amount, field)?;
    let currency = CurrencyCode::try_new(&input.currency)?;
    PositiveMoney::new(amount, currency)
}

fn parse_non_negative_money(
    input: &MoneyInput,
    field: &str,
) -> Result<NonNegativeMoney, DomainError> {
    let amount = parse_numeric_19_4(&input.amount, field)?;
    let currency = CurrencyCode::try_new(&input.currency)?;
    NonNegativeMoney::new(amount, currency)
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
            parse_numeric_19_4("999999999999999.9999", "principal").unwrap(),
            dec!(999999999999999.9999)
        );
        assert_eq!(
            parse_numeric_19_4("10.50000", "principal").unwrap(),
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
            assert!(
                matches!(
                    parse_numeric_19_4(raw, "principal"),
                    Err(DomainError::InvariantViolation { .. })
                ),
                "raw={raw}"
            );
        }
    }
}
