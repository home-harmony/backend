//! Layer 2b integration tests for `snapshot_worker` (SQS coalescing, partial failure, sweeps).

use std::{
    collections::{BTreeSet, HashSet},
    sync::Arc,
};

use chrono::{DateTime, TimeZone, Utc};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use uuid::Uuid;

use domain::{
    entities::{
        AccountBalanceSnapshot, AccountBalanceSnapshotParams, PaymentAccount, PaymentAccountParams,
        WATERMARK_LAG,
    },
    errors::DomainError,
    events::DomainEvent,
    ports::{
        AccountSnapshotRepository, ActiveAccountTarget, LedgerMovement, RebuildScope,
        SnapshotMaintenanceReader, StaleSnapshotAccount,
    },
    value_objects::{
        AccountId, AccountKind, AccountName, CurrencyCode, FamilyId, MemberId, PositiveMoney,
        SignedMoney, SnapshotId, TransactionId, TransactionKind, YearMonth,
    },
};
use infrastructure::events::SpyPublisher;
use snapshot_worker::{
    RebuildStats, TriggerKind, WorkerDeps, WorkerOutput, build_emf_payload, handle_payload,
};

#[derive(Default)]
struct InMemoryWorkerStore {
    accounts: Mutex<Vec<PaymentAccount>>,
    snapshots: Mutex<Vec<AccountBalanceSnapshot>>,
    movements: Mutex<Vec<(FamilyId, LedgerMovement)>>,
    failing_accounts: Mutex<HashSet<AccountId>>,
    rebuild_calls: Mutex<Vec<(AccountId, YearMonth, RebuildScope)>>,
}

impl InMemoryWorkerStore {
    fn new(
        accounts: Vec<PaymentAccount>,
        snapshots: Vec<AccountBalanceSnapshot>,
        movements: Vec<(FamilyId, LedgerMovement)>,
    ) -> Self {
        Self {
            accounts: Mutex::new(accounts),
            snapshots: Mutex::new(snapshots),
            movements: Mutex::new(movements),
            failing_accounts: Mutex::new(HashSet::new()),
            rebuild_calls: Mutex::new(Vec::new()),
        }
    }

    async fn fail_for_account(&self, account_id: AccountId) {
        self.failing_accounts.lock().await.insert(account_id);
    }

    async fn all_snapshots(&self) -> Vec<AccountBalanceSnapshot> {
        self.snapshots.lock().await.clone()
    }

    async fn rebuild_calls(&self) -> Vec<(AccountId, YearMonth, RebuildScope)> {
        self.rebuild_calls.lock().await.clone()
    }

    async fn upsert_snapshot(&self, snapshot: &AccountBalanceSnapshot) -> AccountBalanceSnapshot {
        let mut guard = self.snapshots.lock().await;
        if let Some(existing) = guard.iter_mut().find(|s| {
            s.account_id() == snapshot.account_id() && s.year_month() == snapshot.year_month()
        }) {
            let persisted = AccountBalanceSnapshot::reconstitute(AccountBalanceSnapshotParams {
                id: existing.id(),
                account_id: snapshot.account_id(),
                family_id: snapshot.family_id(),
                year_month: snapshot.year_month(),
                closing_balance: snapshot.closing_balance().clone(),
                as_of: snapshot.as_of(),
                computed_at: snapshot.computed_at(),
            });
            *existing = persisted.clone();
            persisted
        } else {
            guard.push(snapshot.clone());
            snapshot.clone()
        }
    }
}

impl AccountSnapshotRepository for InMemoryWorkerStore {
    async fn find_latest(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
    ) -> Result<Option<AccountBalanceSnapshot>, DomainError> {
        Ok(self
            .snapshots
            .lock()
            .await
            .iter()
            .filter(|s| s.family_id() == family_id && s.account_id() == account_id)
            .max_by_key(|s| s.year_month())
            .cloned())
    }

    async fn find_latest_before(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
        before_month: YearMonth,
    ) -> Result<Option<AccountBalanceSnapshot>, DomainError> {
        Ok(self
            .snapshots
            .lock()
            .await
            .iter()
            .filter(|s| {
                s.family_id() == family_id
                    && s.account_id() == account_id
                    && s.year_month() < before_month
            })
            .max_by_key(|s| s.year_month())
            .cloned())
    }

    async fn list_for_account(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
        before_month: Option<YearMonth>,
        fetch_limit: u32,
    ) -> Result<Vec<AccountBalanceSnapshot>, DomainError> {
        let mut rows: Vec<_> = self
            .snapshots
            .lock()
            .await
            .iter()
            .filter(|s| {
                s.family_id() == family_id
                    && s.account_id() == account_id
                    && before_month.is_none_or(|m| s.year_month() < m)
            })
            .cloned()
            .collect();
        rows.sort_by_key(|s| std::cmp::Reverse(s.year_month()));
        rows.truncate(fetch_limit as usize);
        Ok(rows)
    }

    async fn upsert(
        &self,
        snapshot: &AccountBalanceSnapshot,
    ) -> Result<AccountBalanceSnapshot, DomainError> {
        Ok(self.upsert_snapshot(snapshot).await)
    }

    async fn rebuild_forward<F>(
        &self,
        family_id: FamilyId,
        account_id: AccountId,
        from_month: YearMonth,
        scope: RebuildScope,
        now: DateTime<Utc>,
        build: F,
    ) -> Result<Vec<AccountBalanceSnapshot>, DomainError>
    where
        F: Fn(
                &PaymentAccount,
                YearMonth,
                YearMonth,
                &[LedgerMovement],
                DateTime<Utc>,
                DateTime<Utc>,
            ) -> Result<(Vec<AccountBalanceSnapshot>, Vec<DomainEvent>), DomainError>
            + Send
            + Sync,
    {
        self.rebuild_calls
            .lock()
            .await
            .push((account_id, from_month, scope));
        if self.failing_accounts.lock().await.contains(&account_id) {
            return Err(DomainError::Internal {
                message: "simulated transient DSQL failure".to_owned(),
            });
        }
        let account = self
            .accounts
            .lock()
            .await
            .iter()
            .find(|a| a.family_id() == family_id && a.id() == account_id)
            .cloned()
            .ok_or(DomainError::AccountNotFound { account_id })?;

        let existing: BTreeSet<YearMonth> = self
            .snapshots
            .lock()
            .await
            .iter()
            .filter(|s| s.family_id() == family_id && s.account_id() == account_id)
            .map(AccountBalanceSnapshot::year_month)
            .collect();
        let mut targets: BTreeSet<YearMonth> = existing
            .iter()
            .copied()
            .filter(|&month| month >= from_month)
            .collect();
        if scope == RebuildScope::CloseMonth {
            targets.insert(from_month);
        }
        let (Some(&first_month), Some(&last_month)) = (targets.first(), targets.last()) else {
            return Ok(Vec::new());
        };

        let as_of = now - WATERMARK_LAG;
        let through_eom = last_month.end_of_month_utc();
        let visible: Vec<LedgerMovement> = self
            .movements
            .lock()
            .await
            .iter()
            .filter(|(fam, m)| {
                *fam == family_id
                    && (m.source_account_id == Some(account_id)
                        || m.destination_account_id == Some(account_id))
                    && m.occurred_at <= through_eom
                    && m.created_at <= as_of
                    && m.deleted_at.is_none_or(|d| d > as_of)
            })
            .map(|(_, m)| m.clone())
            .collect();

        let (computed, _) = build(&account, first_month, last_month, &visible, as_of, now)?;
        let mut persisted = Vec::new();
        for snap in computed {
            if targets.contains(&snap.year_month()) {
                persisted.push(self.upsert_snapshot(&snap).await);
            }
        }
        Ok(persisted)
    }
}

impl SnapshotMaintenanceReader for InMemoryWorkerStore {
    async fn find_stale_snapshot_accounts(&self) -> Result<Vec<StaleSnapshotAccount>, DomainError> {
        let accounts = self.accounts.lock().await.clone();
        let snapshots = self.snapshots.lock().await.clone();
        let movements = self.movements.lock().await.clone();
        let mut stale = Vec::new();

        for account in accounts {
            if account.is_deleted() {
                continue;
            }
            let Some(latest) = snapshots
                .iter()
                .filter(|s| s.family_id() == account.family_id() && s.account_id() == account.id())
                .max_by_key(|s| s.year_month())
            else {
                continue;
            };
            let cutoff = latest.year_month().end_of_month_utc();
            let as_of = latest.as_of();
            let earliest = movements
                .iter()
                .filter(|(fam, m)| {
                    *fam == account.family_id()
                        && (m.source_account_id == Some(account.id())
                            || m.destination_account_id == Some(account.id()))
                        && m.occurred_at <= cutoff
                        && ((m.deleted_at.is_none() && m.created_at > as_of)
                            || (m.created_at <= as_of && m.deleted_at.is_some_and(|d| d > as_of)))
                })
                .map(|(_, m)| m.occurred_at)
                .min();
            if let Some(ts) = earliest {
                stale.push(StaleSnapshotAccount {
                    family_id: account.family_id(),
                    account_id: account.id(),
                    earliest_affected_occurred_at: ts,
                });
            }
        }
        Ok(stale)
    }

    async fn list_active_accounts_for_close(
        &self,
    ) -> Result<Vec<ActiveAccountTarget>, DomainError> {
        Ok(self
            .accounts
            .lock()
            .await
            .iter()
            .filter(|a| !a.is_deleted())
            .map(|a| ActiveAccountTarget {
                family_id: a.family_id(),
                account_id: a.id(),
            })
            .collect())
    }
}

fn ts(year: i32, month: u32, day: u32, hour: u32, min: u32, sec: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(year, month, day, hour, min, sec)
        .unwrap()
}

fn currency(code: &str) -> Result<CurrencyCode, DomainError> {
    Ok(CurrencyCode::try_new(code)?)
}

fn sample_account(
    family_id: FamilyId,
    kind: AccountKind,
    code: &str,
    opening: Decimal,
    deleted: bool,
) -> Result<PaymentAccount, DomainError> {
    let curr = currency(code)?;
    Ok(PaymentAccount::reconstitute(PaymentAccountParams {
        id: AccountId::new_v4(),
        family_id,
        owner_member_id: MemberId::new_v4(),
        name: AccountName::try_new("Primary")?,
        kind,
        currency: curr.clone(),
        opening_balance: SignedMoney::new(opening, curr),
        credit_limit: None,
        last_four: None,
        bank_name: None,
        color: None,
        included_in_budget: true,
        created_at: ts(2026, 1, 1, 0, 0, 0),
        deleted_at: deleted.then(|| ts(2026, 10, 1, 0, 0, 0)),
    }))
}

fn seed_snapshot(
    family_id: FamilyId,
    account_id: AccountId,
    ym: &str,
    closing: Decimal,
    code: &str,
    computed_at: DateTime<Utc>,
) -> Result<AccountBalanceSnapshot, DomainError> {
    Ok(AccountBalanceSnapshot::reconstitute(
        AccountBalanceSnapshotParams {
            id: SnapshotId::now_v7(),
            account_id,
            family_id,
            year_month: YearMonth::try_new(ym)?,
            closing_balance: SignedMoney::new(closing, currency(code)?),
            as_of: computed_at - WATERMARK_LAG,
            computed_at,
        },
    ))
}

fn sqs_record(message_id: &str, event: &DomainEvent) -> Value {
    let envelope = json!({
        "source": "familyledger.ledger_service",
        "detail-type": event.detail_type(),
        "id": Uuid::new_v4().to_string(),
        "detail": event,
    });
    json!({
        "messageId": message_id,
        "body": envelope.to_string(),
    })
}

fn deps(
    store: Arc<InMemoryWorkerStore>,
    spy: Arc<SpyPublisher>,
) -> WorkerDeps<InMemoryWorkerStore, InMemoryWorkerStore, SpyPublisher> {
    WorkerDeps {
        snapshot_repo: Arc::clone(&store),
        maintenance_reader: store,
        publisher: spy,
    }
}

#[tokio::test]
async fn sqs_batch_coalesces_earliest_month_and_preserves_snapshot_ids_t7() {
    let family_id = FamilyId::new_v4();
    let member_id = MemberId::new_v4();
    let usd_card =
        sample_account(family_id, AccountKind::CreditCard, "USD", dec!(0.00), false).unwrap();
    let eur_bank = sample_account(
        family_id,
        AccountKind::BankAccount,
        "EUR",
        dec!(500.00),
        false,
    )
    .unwrap();

    // Seed stale Sep & Oct snapshots for usd_card and Oct snapshot for eur_bank (transfer used to be in Oct).
    let old_computed = ts(2026, 11, 1, 0, 10, 0);
    let usd_sep = seed_snapshot(
        family_id,
        usd_card.id(),
        "2026-09",
        dec!(0.00),
        "USD",
        old_computed,
    )
    .unwrap();
    let usd_oct = seed_snapshot(
        family_id,
        usd_card.id(),
        "2026-10",
        dec!(-100.00),
        "USD",
        old_computed,
    )
    .unwrap();
    let eur_oct = seed_snapshot(
        family_id,
        eur_bank.id(),
        "2026-10",
        dec!(592.00),
        "EUR",
        old_computed,
    )
    .unwrap();

    // Movements at worker run time (2026-12-02T10:00:00Z, as_of = 09:54:00Z):
    // 1. +200 income backdated to Sep 15 on usd_card
    // 2. Transfer 100 USD -> 92 EUR originally dated Oct 15, reversed in Oct and moved to Nov 05 (T7).
    let oct_tx = ts(2026, 10, 15, 10, 0, 0);
    let nov_tx = ts(2026, 11, 5, 10, 0, 0);
    let amend_created = ts(2026, 12, 2, 9, 0, 0);
    let usd = currency("USD").unwrap();
    let eur = currency("EUR").unwrap();
    let movements = vec![
        (
            family_id,
            LedgerMovement {
                occurred_at: ts(2026, 9, 15, 10, 0, 0),
                created_at: amend_created,
                deleted_at: None,
                source_account_id: None,
                destination_account_id: Some(usd_card.id()),
                amount: PositiveMoney::new(dec!(200.00), usd.clone()).unwrap(),
                destination_amount: None,
            },
        ),
        (
            family_id,
            LedgerMovement {
                occurred_at: oct_tx,
                created_at: oct_tx,
                deleted_at: None,
                source_account_id: Some(usd_card.id()),
                destination_account_id: Some(eur_bank.id()),
                amount: PositiveMoney::new(dec!(100.00), usd.clone()).unwrap(),
                destination_amount: Some(PositiveMoney::new(dec!(92.00), eur.clone()).unwrap()),
            },
        ),
        // Reversal dated oct_tx swaps legs (eur_bank -> usd_card)
        (
            family_id,
            LedgerMovement {
                occurred_at: oct_tx,
                created_at: amend_created,
                deleted_at: None,
                source_account_id: Some(eur_bank.id()),
                destination_account_id: Some(usd_card.id()),
                amount: PositiveMoney::new(dec!(92.00), eur.clone()).unwrap(),
                destination_amount: Some(PositiveMoney::new(dec!(100.00), usd.clone()).unwrap()),
            },
        ),
        // Corrected transfer dated nov_tx (outside Oct EOM)
        (
            family_id,
            LedgerMovement {
                occurred_at: nov_tx,
                created_at: amend_created,
                deleted_at: None,
                source_account_id: Some(usd_card.id()),
                destination_account_id: Some(eur_bank.id()),
                amount: PositiveMoney::new(dec!(100.00), usd.clone()).unwrap(),
                destination_amount: Some(PositiveMoney::new(dec!(92.00), eur.clone()).unwrap()),
            },
        ),
    ];

    let store = Arc::new(InMemoryWorkerStore::new(
        vec![usd_card.clone(), eur_bank.clone()],
        vec![usd_sep.clone(), usd_oct.clone(), eur_oct.clone()],
        movements,
    ));
    let spy = Arc::new(SpyPublisher::new());

    // Two events touching usd_card (Sep and Oct) + Reversal & Corrected for T7.
    let e_sep = DomainEvent::TransactionRecorded {
        family_id,
        transaction_id: TransactionId::now_v7(),
        recorded_by: member_id,
        kind: TransactionKind::Income,
        amount: PositiveMoney::new(dec!(200.00), usd.clone()).unwrap(),
        destination_amount: None,
        source_account_id: None,
        destination_account_id: Some(usd_card.id()),
        category_id: None,
        amendment_of_id: None,
        occurred_at: ts(2026, 9, 15, 10, 0, 0),
    };
    let e_rev = DomainEvent::TransactionReversed {
        family_id,
        reversal_transaction_id: TransactionId::now_v7(),
        corrected_transaction_id: TransactionId::now_v7(),
        amendment_of_id: TransactionId::now_v7(),
        original_kind: TransactionKind::Transfer,
        category_id: None,
        source_account_id: Some(eur_bank.id()),
        destination_account_id: Some(usd_card.id()),
        amount: PositiveMoney::new(dec!(92.00), eur).unwrap(),
        destination_amount: Some(PositiveMoney::new(dec!(100.00), usd).unwrap()),
        original_occurred_at: oct_tx,
        corrected_occurred_at: nov_tx,
        reversed_by: member_id,
        occurred_at: oct_tx,
    };

    let payload = json!({
        "Records": [
            sqs_record("msg-sep", &e_sep),
            sqs_record("msg-rev", &e_rev),
        ]
    });

    let now = ts(2026, 12, 2, 10, 0, 0);
    let WorkerOutput::Sqs(resp) =
        handle_payload(&deps(Arc::clone(&store), Arc::clone(&spy)), payload, now)
            .await
            .unwrap()
    else {
        panic!("expected SQS output");
    };
    assert!(resp.batch_item_failures.is_empty());

    // Coalesced into 1 rebuild call per account: usd_card starts at 2026-09 (not two calls).
    let calls = store.rebuild_calls().await;
    assert_eq!(calls.len(), 2);
    assert!(calls.contains(&(
        usd_card.id(),
        YearMonth::from_ym(2026, 9).unwrap(),
        RebuildScope::ExistingOnly
    )));
    assert!(calls.contains(&(
        eur_bank.id(),
        YearMonth::from_ym(2026, 10).unwrap(),
        RebuildScope::ExistingOnly
    )));

    // After worker runs, both accounts exclude the moved transfer in October, usd_card includes +200 in Sep & Oct, and IDs are preserved (R6).
    let all = store.all_snapshots().await;
    let usd_sep_after = all
        .iter()
        .find(|s| {
            s.account_id() == usd_card.id()
                && s.year_month() == YearMonth::from_ym(2026, 9).unwrap()
        })
        .unwrap();
    let usd_oct_after = all
        .iter()
        .find(|s| {
            s.account_id() == usd_card.id()
                && s.year_month() == YearMonth::from_ym(2026, 10).unwrap()
        })
        .unwrap();
    let eur_oct_after = all
        .iter()
        .find(|s| {
            s.account_id() == eur_bank.id()
                && s.year_month() == YearMonth::from_ym(2026, 10).unwrap()
        })
        .unwrap();
    assert_eq!(usd_sep_after.id(), usd_sep.id());
    assert_eq!(usd_sep_after.closing_balance().amount(), dec!(200.00));
    assert_eq!(usd_oct_after.id(), usd_oct.id());
    assert_eq!(usd_oct_after.closing_balance().amount(), dec!(200.00));
    assert_eq!(eur_oct_after.id(), eur_oct.id());
    assert_eq!(eur_oct_after.closing_balance().amount(), dec!(500.00));

    // Three AccountBalanceSnapshotted events published with persisted IDs.
    assert_eq!(spy.events().await.len(), 3);
}

#[tokio::test]
async fn sqs_batch_reports_only_failed_and_malformed_items_and_skips_missing_accounts() {
    let family_id = FamilyId::new_v4();
    let member_id = MemberId::new_v4();
    let usd = currency("USD").unwrap();
    let ok_acc = sample_account(
        family_id,
        AccountKind::BankAccount,
        "USD",
        dec!(100.00),
        false,
    )
    .unwrap();
    let fail_acc = sample_account(family_id, AccountKind::Cash, "USD", dec!(50.00), false).unwrap();
    let missing_acc_id = AccountId::new_v4();
    let ok_oct = seed_snapshot(
        family_id,
        ok_acc.id(),
        "2026-10",
        dec!(100.00),
        "USD",
        ts(2026, 11, 1, 0, 10, 0),
    )
    .unwrap();
    let fail_oct = seed_snapshot(
        family_id,
        fail_acc.id(),
        "2026-10",
        dec!(50.00),
        "USD",
        ts(2026, 11, 1, 0, 10, 0),
    )
    .unwrap();

    let store = Arc::new(InMemoryWorkerStore::new(
        vec![ok_acc.clone(), fail_acc.clone()],
        vec![ok_oct, fail_oct],
        vec![],
    ));
    store.fail_for_account(fail_acc.id()).await;
    let spy = Arc::new(SpyPublisher::new());

    let mk_event = |aid: AccountId| DomainEvent::TransactionDeleted {
        family_id,
        transaction_id: TransactionId::now_v7(),
        kind: TransactionKind::Expense,
        amount: PositiveMoney::new(dec!(10.00), usd.clone()).unwrap(),
        destination_amount: None,
        category_id: None,
        source_account_id: Some(aid),
        destination_account_id: None,
        original_occurred_at: ts(2026, 10, 15, 10, 0, 0),
        deleted_by: member_id,
        occurred_at: ts(2026, 12, 2, 8, 0, 0),
    };

    let payload = json!({
        "Records": [
            sqs_record("msg-ok", &mk_event(ok_acc.id())),
            sqs_record("msg-fail", &mk_event(fail_acc.id())),
            sqs_record("msg-missing", &mk_event(missing_acc_id)),
            { "messageId": "msg-bad-json", "body": "{not valid json" },
            { "messageId": "msg-no-body" }
        ]
    });

    let WorkerOutput::Sqs(resp) =
        handle_payload(&deps(store, spy), payload, ts(2026, 12, 2, 10, 0, 0))
            .await
            .unwrap()
    else {
        panic!("expected SQS response");
    };
    let failed: Vec<&str> = resp
        .batch_item_failures
        .iter()
        .map(|f| f.item_identifier.as_str())
        .collect();
    assert_eq!(failed, vec!["msg-bad-json", "msg-fail", "msg-no-body"]);
}

#[tokio::test]
async fn nightly_sweep_repairs_dropped_event_drift_t16_and_month_end_close_respects_lag_t10() {
    let family_id = FamilyId::new_v4();
    let usd = currency("USD").unwrap();
    let active_acc = sample_account(
        family_id,
        AccountKind::BankAccount,
        "USD",
        dec!(1000.00),
        false,
    )
    .unwrap();
    let deleted_acc =
        sample_account(family_id, AccountKind::Cash, "USD", dec!(50.00), true).unwrap();

    // October snapshot sits at 1000, but a backdated -150 Oct expense occurred after its as_of (dropped event).
    let oct_snap = seed_snapshot(
        family_id,
        active_acc.id(),
        "2026-10",
        dec!(1000.00),
        "USD",
        ts(2026, 11, 1, 0, 10, 0),
    )
    .unwrap();
    let stale_movement = (
        family_id,
        LedgerMovement {
            occurred_at: ts(2026, 10, 20, 12, 0, 0),
            created_at: ts(2026, 11, 5, 9, 0, 0),
            deleted_at: None,
            source_account_id: Some(active_acc.id()),
            destination_account_id: None,
            amount: PositiveMoney::new(dec!(150.00), usd).unwrap(),
            destination_amount: None,
        },
    );
    let store = Arc::new(InMemoryWorkerStore::new(
        vec![active_acc.clone(), deleted_acc],
        vec![oct_snap.clone()],
        vec![stale_movement],
    ));
    let spy = Arc::new(SpyPublisher::new());

    // 1. Nightly sweep repairs the 1 stale account (`T16`).
    let WorkerOutput::Scheduled(sweep) = handle_payload(
        &deps(Arc::clone(&store), Arc::clone(&spy)),
        json!({ "trigger": "nightly_sweep" }),
        ts(2026, 11, 6, 2, 0, 0),
    )
    .await
    .unwrap() else {
        panic!("expected scheduled report");
    };
    assert_eq!(sweep.accounts_repaired, 1);
    assert_eq!(sweep.snapshots_rebuilt, 1);
    assert_eq!(sweep.failures, 0);

    let repaired = store
        .all_snapshots()
        .await
        .into_iter()
        .find(|s| {
            s.account_id() == active_acc.id()
                && s.year_month() == YearMonth::from_ym(2026, 10).unwrap()
        })
        .unwrap();
    assert_eq!(repaired.id(), oct_snap.id());
    assert_eq!(repaired.closing_balance().amount(), dec!(850.00));

    // 2. Month-end close at 2026-12-01T00:03:00Z skips November inside WATERMARK_LAG (`T10`).
    let WorkerOutput::Scheduled(early_close) = handle_payload(
        &deps(Arc::clone(&store), Arc::clone(&spy)),
        json!({ "trigger": "month_end_close" }),
        ts(2026, 12, 1, 0, 3, 0),
    )
    .await
    .unwrap() else {
        panic!("expected scheduled report");
    };
    assert_eq!(
        early_close.skipped_unclosed_month,
        Some(YearMonth::from_ym(2026, 11).unwrap())
    );
    assert_eq!(early_close.snapshots_rebuilt, 0);

    // 3. Month-end close at 2026-12-01T00:10:00Z creates November snapshot for active account only.
    let WorkerOutput::Scheduled(closed) = handle_payload(
        &deps(Arc::clone(&store), Arc::clone(&spy)),
        json!({ "trigger": "month_end_close" }),
        ts(2026, 12, 1, 0, 10, 0),
    )
    .await
    .unwrap() else {
        panic!("expected scheduled report");
    };
    assert_eq!(closed.skipped_unclosed_month, None);
    assert_eq!(closed.accounts_repaired, 1);
    assert_eq!(closed.snapshots_rebuilt, 1);

    // Verify EMF payload structure for AccountsRepaired.
    let emf = build_emf_payload(
        &RebuildStats {
            trigger: TriggerKind::NightlySweep,
            accounts_repaired: sweep.accounts_repaired,
            snapshots_rebuilt: sweep.snapshots_rebuilt,
            duration_ms: 12,
        },
        ts(2026, 11, 6, 2, 0, 0),
    );
    assert_eq!(emf["AccountsRepaired"], 1);
    assert_eq!(emf["trigger"], "nightly_sweep");
    assert_eq!(
        emf["_aws"]["CloudWatchMetrics"][0]["Namespace"],
        "HomeHarmony/SnapshotWorker"
    );
}
