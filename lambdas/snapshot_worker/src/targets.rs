//! Which accounts a ledger event touches and the earliest business month it affects (ADR-0006).

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};

use domain::{
    errors::DomainError,
    events::DomainEvent,
    ledger::LedgerEvent,
    shared_kernel::{AccountId, FamilyId, YearMonth},
};

/// `(family_id, account_id)` — the unit a snapshot rebuild works on.
pub type AccountKey = (FamilyId, AccountId);

type LedgerFacts = (FamilyId, [Option<AccountId>; 2], DateTime<Utc>);

/// Returns every account `event` touches with the business month of the affected rows.
///
/// - `TransactionRecorded`: the row's `occurred_at` (also covers an amendment's Corrected row).
/// - `TransactionReversed`: the original's `original_occurred_at` (the Reversal's date, `LD-19`).
/// - `TransactionDeleted`: the deleted row's `original_occurred_at`.
///
/// Other events touch no snapshot and return an empty `Vec`.
pub fn affected_accounts(event: &DomainEvent) -> Result<Vec<(AccountKey, YearMonth)>, DomainError> {
    let Some((family_id, accounts, occurred_at)) = ledger_facts(event) else {
        return Ok(Vec::new());
    };
    let month = YearMonth::from_utc(occurred_at)?;
    Ok(accounts
        .into_iter()
        .flatten()
        .map(|account_id| ((family_id, account_id), month))
        .collect())
}

/// Keeps the earliest month per account (a batch collapses to one rebuild per account).
pub fn merge_earliest(
    targets: &mut BTreeMap<AccountKey, YearMonth>,
    key: AccountKey,
    month: YearMonth,
) {
    targets
        .entry(key)
        .and_modify(|existing| *existing = (*existing).min(month))
        .or_insert(month);
}

fn ledger_facts(event: &DomainEvent) -> Option<LedgerFacts> {
    if let DomainEvent::Ledger(LedgerEvent::TransactionRecorded {
        family_id,
        source_account_id,
        destination_account_id,
        occurred_at,
        ..
    }) = event
    {
        return Some((
            *family_id,
            [*source_account_id, *destination_account_id],
            *occurred_at,
        ));
    }
    reversal_or_delete_facts(event)
}

fn reversal_or_delete_facts(event: &DomainEvent) -> Option<LedgerFacts> {
    match event {
        DomainEvent::Ledger(
            LedgerEvent::TransactionReversed {
                family_id,
                source_account_id,
                destination_account_id,
                original_occurred_at,
                ..
            }
            | LedgerEvent::TransactionDeleted {
                family_id,
                source_account_id,
                destination_account_id,
                original_occurred_at,
                ..
            }
            | LedgerEvent::LoanPaymentReversalLedgerized {
                family_id,
                source_account_id,
                destination_account_id,
                original_occurred_at,
                ..
            }
            | LedgerEvent::RecurringPaymentReversalLedgerized {
                family_id,
                source_account_id,
                destination_account_id,
                original_occurred_at,
                ..
            }
            | LedgerEvent::GoalContributionReversalLedgerized {
                family_id,
                source_account_id,
                destination_account_id,
                original_occurred_at,
                ..
            },
        ) => Some((
            *family_id,
            [*source_account_id, *destination_account_id],
            *original_occurred_at,
        )),
        _ => None,
    }
}
