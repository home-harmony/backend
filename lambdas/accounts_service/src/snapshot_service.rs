//! Month-end `AccountBalanceSnapshot` computation service (reusable by Sprint 6 EventBridge Scheduler).

use chrono::{DateTime, Utc};

use domain::{
    entities::{AccountBalanceSnapshot, PaymentAccount, compute_month_end_snapshot},
    errors::DomainError,
    ports::{
        AccountLedgerDeltaReader, AccountSnapshotRepository, EventPublisher,
        PaymentAccountRepository,
    },
    value_objects::{AccountId, FamilyId, YearMonth},
};

use crate::handlers::publish_best_effort;

/// Computes, upserts idempotently, and publishes `AccountBalanceSnapshotted` for one account.
#[allow(clippy::too_many_arguments)]
pub async fn compute_and_store_account_snapshot<R, S, L, P>(
    account_repo: &R,
    snapshot_repo: &S,
    delta_reader: &L,
    publisher: &P,
    family_id: FamilyId,
    account_id: AccountId,
    target_month: YearMonth,
    now: DateTime<Utc>,
) -> Result<AccountBalanceSnapshot, DomainError>
where
    R: PaymentAccountRepository,
    S: AccountSnapshotRepository,
    L: AccountLedgerDeltaReader,
    P: EventPublisher,
{
    let account = account_repo
        .find_by_id(family_id, account_id)
        .await?
        .ok_or(DomainError::AccountNotFound { account_id })?;
    compute_for_loaded_account(
        snapshot_repo,
        delta_reader,
        publisher,
        &account,
        target_month,
        now,
    )
    .await
}

/// Computes, upserts idempotently, and publishes month-end snapshots for every active account in a family.
#[allow(clippy::too_many_arguments)]
pub async fn compute_and_store_family_snapshots<R, S, L, P>(
    account_repo: &R,
    snapshot_repo: &S,
    delta_reader: &L,
    publisher: &P,
    family_id: FamilyId,
    target_month: YearMonth,
    now: DateTime<Utc>,
) -> Result<Vec<AccountBalanceSnapshot>, DomainError>
where
    R: PaymentAccountRepository,
    S: AccountSnapshotRepository,
    L: AccountLedgerDeltaReader,
    P: EventPublisher,
{
    let accounts = account_repo.list_for_family(family_id, false).await?;
    let mut snapshots = Vec::with_capacity(accounts.len());
    for account in &accounts {
        let snapshot = compute_for_loaded_account(
            snapshot_repo,
            delta_reader,
            publisher,
            account,
            target_month,
            now,
        )
        .await?;
        snapshots.push(snapshot);
    }
    Ok(snapshots)
}

async fn compute_for_loaded_account<S, L, P>(
    snapshot_repo: &S,
    delta_reader: &L,
    publisher: &P,
    account: &PaymentAccount,
    target_month: YearMonth,
    now: DateTime<Utc>,
) -> Result<AccountBalanceSnapshot, DomainError>
where
    S: AccountSnapshotRepository,
    L: AccountLedgerDeltaReader,
    P: EventPublisher,
{
    let family_id = account.family_id();
    let account_id = account.id();
    let prior = snapshot_repo
        .find_latest_before(family_id, account_id, target_month)
        .await?;
    let after_exclusive = prior.as_ref().map(|s| s.year_month().end_of_month_utc());
    let through_inclusive = Some(target_month.end_of_month_utc());
    let movements = delta_reader
        .list_active_movements_after(family_id, account_id, after_exclusive, through_inclusive)
        .await?;
    let (snapshot, events) =
        compute_month_end_snapshot(account, prior.as_ref(), target_month, &movements, now)?;
    snapshot_repo.upsert(&snapshot).await?;
    publish_best_effort(publisher, &events).await;
    Ok(snapshot)
}
