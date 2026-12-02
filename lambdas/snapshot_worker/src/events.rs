//! EventBridge-to-SQS envelope and EventBridge Scheduler trigger parsing for `snapshot_worker`.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use domain::{
    events::DomainEvent,
    value_objects::{AccountId, FamilyId, YearMonth},
};

/// Scheduled maintenance triggers delivered by Amazon EventBridge Scheduler (`A6`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "trigger", rename_all = "snake_case")]
pub enum ScheduledTrigger {
    NightlySweep,
    MonthEndClose,
}

/// Affected `(family_id, account_id, from_month)` slice extracted from a ledger event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RebuildTarget {
    pub family_id: FamilyId,
    pub account_id: AccountId,
    pub from_month: YearMonth,
}

#[derive(Debug, Deserialize)]
struct EventBridgeSqsEnvelope {
    detail: DomainEvent,
}

/// Parses an SQS record body carrying an EventBridge `DomainEvent` envelope and returns all
/// affected `(family_id, account_id, from_month)` rebuild targets (`R5`, `A6`).
pub fn extract_sqs_targets(record_body: &str) -> Result<Vec<RebuildTarget>, String> {
    let envelope: EventBridgeSqsEnvelope = serde_json::from_str(record_body)
        .map_err(|err| format!("Invalid EventBridge SQS envelope: {err}"))?;
    targets_from_domain_event(&envelope.detail)
}

fn targets_from_domain_event(event: &DomainEvent) -> Result<Vec<RebuildTarget>, String> {
    match event {
        DomainEvent::TransactionRecorded {
            family_id,
            source_account_id,
            destination_account_id,
            occurred_at,
            ..
        } => targets_at_date(
            *family_id,
            *source_account_id,
            *destination_account_id,
            *occurred_at,
        ),
        DomainEvent::TransactionReversed {
            family_id,
            source_account_id,
            destination_account_id,
            original_occurred_at,
            corrected_occurred_at,
            ..
        } => {
            let earliest = (*original_occurred_at).min(*corrected_occurred_at);
            targets_at_date(
                *family_id,
                *source_account_id,
                *destination_account_id,
                earliest,
            )
        }
        DomainEvent::TransactionDeleted {
            family_id,
            source_account_id,
            destination_account_id,
            original_occurred_at,
            ..
        } => targets_at_date(
            *family_id,
            *source_account_id,
            *destination_account_id,
            *original_occurred_at,
        ),
        DomainEvent::FamilyCreated { .. }
        | DomainEvent::MemberInvited { .. }
        | DomainEvent::MemberJoined { .. }
        | DomainEvent::MemberRoleChanged { .. }
        | DomainEvent::MemberRemoved { .. }
        | DomainEvent::AccountRegistered { .. }
        | DomainEvent::AccountBalanceSnapshotted { .. } => Ok(Vec::new()),
    }
}

fn targets_at_date(
    family_id: FamilyId,
    source_account_id: Option<AccountId>,
    destination_account_id: Option<AccountId>,
    ts: DateTime<Utc>,
) -> Result<Vec<RebuildTarget>, String> {
    let from_month = YearMonth::from_utc(ts)
        .map_err(|err| format!("Timestamp {ts} outside YearMonth range: {err}"))?;
    Ok(build_targets(
        family_id,
        source_account_id,
        destination_account_id,
        from_month,
    ))
}

fn build_targets(
    family_id: FamilyId,
    source_account_id: Option<AccountId>,
    destination_account_id: Option<AccountId>,
    from_month: YearMonth,
) -> Vec<RebuildTarget> {
    let mut accounts = Vec::with_capacity(2);
    if let Some(src) = source_account_id {
        accounts.push(src);
    }
    if let Some(dst) = destination_account_id
        && !accounts.contains(&dst)
    {
        accounts.push(dst);
    }
    accounts
        .into_iter()
        .map(|account_id| RebuildTarget {
            family_id,
            account_id,
            from_month,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use rust_decimal_macros::dec;
    use uuid::Uuid;

    use domain::value_objects::{
        CurrencyCode, MemberId, PositiveMoney, TransactionId, TransactionKind,
    };

    use super::*;

    #[test]
    fn extract_sqs_targets_uses_min_month_across_original_and_corrected_for_reversed() {
        let family_id = FamilyId::new_v4();
        let account_id = AccountId::new_v4();
        let usd = CurrencyCode::try_new("USD").unwrap();
        let event = DomainEvent::TransactionReversed {
            family_id,
            reversal_transaction_id: TransactionId::now_v7(),
            corrected_transaction_id: TransactionId::now_v7(),
            amendment_of_id: TransactionId::now_v7(),
            original_kind: TransactionKind::Expense,
            category_id: None,
            source_account_id: None,
            destination_account_id: Some(account_id),
            amount: PositiveMoney::new(dec!(50.00), usd).unwrap(),
            destination_amount: None,
            original_occurred_at: Utc.with_ymd_and_hms(2026, 9, 15, 10, 0, 0).unwrap(),
            corrected_occurred_at: Utc.with_ymd_and_hms(2026, 11, 2, 10, 0, 0).unwrap(),
            reversed_by: MemberId::new_v4(),
            occurred_at: Utc.with_ymd_and_hms(2026, 9, 15, 10, 0, 0).unwrap(),
        };
        let envelope = serde_json::json!({
            "source": "familyledger.ledger_service",
            "detail-type": "TransactionReversed",
            "id": Uuid::new_v4().to_string(),
            "detail": event,
        });

        let targets = extract_sqs_targets(&envelope.to_string()).unwrap();
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].account_id, account_id);
        assert_eq!(targets[0].from_month, YearMonth::from_ym(2026, 9).unwrap());
    }
}
