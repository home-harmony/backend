//! Month-end `AccountBalanceSnapshot` forward-rebuild service.

use chrono::{DateTime, Utc};

use domain::{
    entities::{AccountBalanceSnapshot, compute_snapshots_forward, ensure_month_closed},
    errors::DomainError,
    events::DomainEvent,
    ports::{AccountSnapshotRepository, EventPublisher, PaymentAccountRepository, RebuildScope},
    value_objects::{AccountId, FamilyId, YearMonth},
};

use crate::handlers::publish_best_effort;

/// Rebuilds `target_month` (and any later existing snapshots) forward in one transaction,
/// publishing `AccountBalanceSnapshotted` with persisted snapshot IDs (`R4`, `R6`, `D6`, `D7`).
pub async fn compute_and_store_account_snapshot<S, P>(
    snapshot_repo: &S,
    publisher: &P,
    family_id: FamilyId,
    account_id: AccountId,
    target_month: YearMonth,
    now: DateTime<Utc>,
) -> Result<AccountBalanceSnapshot, DomainError>
where
    S: AccountSnapshotRepository,
    P: EventPublisher,
{
    ensure_month_closed(target_month, now)?;
    let persisted = snapshot_repo
        .rebuild_forward(
            family_id,
            account_id,
            target_month,
            RebuildScope::CloseMonth,
            now,
            compute_snapshots_forward,
        )
        .await?;
    let events: Vec<DomainEvent> = persisted
        .iter()
        .map(AccountBalanceSnapshot::snapshotted_event)
        .collect();
    publish_best_effort(publisher, &events).await;
    persisted
        .into_iter()
        .find(|s| s.year_month() == target_month)
        .ok_or_else(|| DomainError::Internal {
            message: format!("Missing persisted snapshot for target month {target_month}"),
        })
}

/// Computes and stores month-end snapshots for every active account in `family_id`.
pub async fn compute_and_store_family_snapshots<R, S, P>(
    account_repo: &R,
    snapshot_repo: &S,
    publisher: &P,
    family_id: FamilyId,
    target_month: YearMonth,
    now: DateTime<Utc>,
) -> Result<Vec<AccountBalanceSnapshot>, DomainError>
where
    R: PaymentAccountRepository,
    S: AccountSnapshotRepository,
    P: EventPublisher,
{
    ensure_month_closed(target_month, now)?;
    let accounts = account_repo.list_for_family(family_id, false).await?;
    let mut snapshots = Vec::with_capacity(accounts.len());
    for account in &accounts {
        let snapshot = compute_and_store_account_snapshot(
            snapshot_repo,
            publisher,
            family_id,
            account.id(),
            target_month,
            now,
        )
        .await?;
        snapshots.push(snapshot);
    }
    Ok(snapshots)
}
