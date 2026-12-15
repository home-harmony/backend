//! HTTP handlers and shared path / parsing / event helpers for `planning_service`.

mod contributions;
mod goals;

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
    shared_kernel::{CurrencyCode, EventPublisher, GoalContributionId, GoalId, SignedMoney},
};

use crate::dto::MoneyInput;

pub use contributions::{get_contributions, post_contribution, post_reverse_contribution};
pub use goals::{delete_goal, get_goal, get_goals, post_goal, put_goal};

const MAX_DECIMAL_SCALE: u32 = 4;
const MAX_NUMERIC_19_4_UNITS: u128 = 9_999_999_999_999_999_999;
const MAX_NUMERIC_19_4: Decimal = Decimal::from_parts(
    MAX_NUMERIC_19_4_UNITS as u32,
    (MAX_NUMERIC_19_4_UNITS >> 32) as u32,
    0,
    false,
    MAX_DECIMAL_SCALE,
);

fn parse_path_goal_id(raw_id: &str) -> Result<GoalId, Box<Response>> {
    raw_id.parse::<GoalId>().map_err(|_| {
        Box::new(
            ApiError::problem(
                StatusCode::BAD_REQUEST,
                "INVALID_GOAL_ID",
                "Invalid goal ID path parameter; expected UUID v4",
            )
            .into_response(),
        )
    })
}

fn parse_path_contribution_id(raw_id: &str) -> Result<GoalContributionId, Box<Response>> {
    raw_id.parse::<GoalContributionId>().map_err(|_| {
        Box::new(
            ApiError::problem(
                StatusCode::BAD_REQUEST,
                "INVALID_GOAL_CONTRIBUTION_ID",
                "Invalid goal contribution ID path parameter; expected UUID v7",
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

/// Any-sign money: the aggregate reports a non-positive amount itself in check order (`SG-03`,
/// `SG-11`, `SG-12`).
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
            parse_numeric_19_4("1200.00", "target_amount")
                .unwrap()
                .to_string(),
            "1200.00"
        );
        for raw in ["1000000000000000", "0.00001", "abc", ""] {
            assert!(
                matches!(
                    parse_numeric_19_4(raw, "target_amount"),
                    Err(DomainError::InvariantViolation { .. })
                ),
                "raw={raw}"
            );
        }
    }
}
