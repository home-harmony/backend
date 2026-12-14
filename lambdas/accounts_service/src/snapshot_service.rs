//! Watermarked `AccountBalanceSnapshot` rebuild service (ADR-0006, `D4`/`D6`/`D7`).
//!
//! Shared by the `snapshot_worker` Lambda (event rebuilds, nightly sweep, month-end close).

use chrono::{DateTime, Utc};

use domain::{
    accounts::{
        AccountBalanceSnapshot, AccountSnapshotRepository, PaymentAccount,
        PaymentAccountRepository, RebuildScope, compute_snapshots_forward, ensure_month_closed,
    },
    errors::DomainError,
    events::DomainEvent,
    shared_kernel::{AccountId, EventPublisher, FamilyId, YearMonth},
};

use crate::handlers::publish_best_effort;

/// Rebuilds one account's snapshots for `scope` from the full ledger, persists them, and
/// publishes one `AccountBalanceSnapshotted` per **persisted** row (`R6`).
///
/// Fails with [`domain::accounts::AccountsError::MonthNotClosed`] for a month-end close of a month that has not
/// ended plus `WATERMARK_LAG` (`D7`). Returns an empty `Vec` when `scope` selects no month.
#[allow(clippy::too_many_arguments)]
pub async fn rebuild_account_snapshots<R, S, P>(
    account_repo: &R,
    snapshot_repo: &S,
    publisher: &P,
    family_id: FamilyId,
    account_id: AccountId,
    scope: RebuildScope,
    now: DateTime<Utc>,
) -> Result<Vec<AccountBalanceSnapshot>, DomainError>
where
    R: PaymentAccountRepository,
    S: AccountSnapshotRepository,
    P: EventPublisher,
{
    if let RebuildScope::CloseMonth(month) = scope {
        ensure_month_closed(month, now)?;
    }
    let account = account_repo
        .find_by_id(family_id, account_id)
        .await?
        .ok_or(DomainError::AccountNotFound { account_id })?;
    let persisted = rebuild_loaded_account(snapshot_repo, &account, scope, now).await?;
    let events: Vec<DomainEvent> = persisted
        .iter()
        .map(AccountBalanceSnapshot::snapshotted_event)
        .collect();
    publish_best_effort(publisher, &events).await;
    Ok(persisted)
}

/// Month-end close of `target_month` for one account (thin wrapper, `RebuildScope::CloseMonth`).
#[allow(clippy::too_many_arguments)]
pub async fn compute_and_store_account_snapshot<R, S, P>(
    account_repo: &R,
    snapshot_repo: &S,
    publisher: &P,
    family_id: FamilyId,
    account_id: AccountId,
    target_month: YearMonth,
    now: DateTime<Utc>,
) -> Result<Vec<AccountBalanceSnapshot>, DomainError>
where
    R: PaymentAccountRepository,
    S: AccountSnapshotRepository,
    P: EventPublisher,
{
    let scope = RebuildScope::CloseMonth(target_month);
    rebuild_account_snapshots(
        account_repo,
        snapshot_repo,
        publisher,
        family_id,
        account_id,
        scope,
        now,
    )
    .await
}

/// Month-end close of `target_month` for every active account in a family.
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
    let mut snapshots = Vec::new();
    for account in &accounts {
        let scope = RebuildScope::CloseMonth(target_month);
        let persisted = rebuild_loaded_account(snapshot_repo, account, scope, now).await?;
        let events: Vec<DomainEvent> = persisted
            .iter()
            .map(AccountBalanceSnapshot::snapshotted_event)
            .collect();
        publish_best_effort(publisher, &events).await;
        snapshots.extend(persisted);
    }
    Ok(snapshots)
}

async fn rebuild_loaded_account<S>(
    snapshot_repo: &S,
    account: &PaymentAccount,
    scope: RebuildScope,
    now: DateTime<Utc>,
) -> Result<Vec<AccountBalanceSnapshot>, DomainError>
where
    S: AccountSnapshotRepository,
{
    snapshot_repo
        .rebuild_forward(account.family_id(), account.id(), scope, now, |inputs| {
            compute_snapshots_forward(
                account,
                inputs.from_month,
                inputs.through_month,
                &inputs.movements,
                inputs.as_of,
                now,
            )
            .map(|(snapshots, _)| snapshots)
        })
        .await
}
