//! Layer 2a integration & offline SQS tests for `ledger_events` (`LD-28`, `LD-29`, `LD-36`,
//! `LD-39`).
//!
//! Run offline unit tests:
//! `cargo test -p ledger_service --test ledger_events_pg`
//! Run Docker PG16 tests:
//! `cargo test -p ledger_service --test ledger_events_pg -- --ignored`

use anyhow::{Context, Result};
use aws_lambda_events::event::sqs::{SqsEvent, SqsMessage};
use chrono::{DateTime, NaiveDate, SubsecRound, Utc};
use rust_decimal::Decimal;
use serde_json::json;
use sqlx::{PgPool, postgres::PgPoolOptions};
use testcontainers_modules::{
    postgres::Postgres,
    testcontainers::{ContainerAsync, ImageExt, runners::AsyncRunner},
};
use uuid::Uuid;

use domain::{
    accounts::{
        AccountKind, AccountName, PaymentAccount, PaymentAccountRepository, RegisterAccountParams,
    },
    debt::{DebtEvent, LoanName},
    errors::DomainError,
    events::DomainEvent,
    family::{Family, FamilyName, FamilyRepository, MemberDisplayName},
    ledger::{
        AccountAccess, AmendOutcome, AmendedPair, Category, CategoryKind, CategoryName,
        CategoryRepository, CreateCategoryParams, LedgerEvent, ListedTransaction,
        MutationTargetState, RecordOutcome, RecordTransactionContext, ReverseLoanPaymentOutcome,
        Transaction, TransactionIdempotencyPayload, TransactionKind, TransactionListFilter,
        TransactionRepository, derive_goal_contribution_idempotency_key,
        derive_goal_contribution_reversal_idempotency_key, derive_loan_payment_idempotency_key,
        derive_recurring_record_idempotency_key, derive_recurring_record_reversal_idempotency_key,
    },
    planning::{GoalName, PlanningEvent},
    recurring::{RecurringEvent, RecurringName},
    shared_kernel::{
        AccountId, CategoryId, CurrencyCode, FamilyActor, FamilyId, GoalContributionId, GoalId,
        LoanId, LoanPaymentId, MemberId, NonNegativeMoney, PositiveMoney, RecurringPaymentId,
        RecurringPaymentRecordId, Role, SignedMoney, TransactionId, UserId,
    },
};
use infrastructure::{
    db::{migrations::run_postgres_migrations, seed::seed_system_loan_kinds},
    events::SpyPublisher,
    repositories::{
        DsqlCategoryRepository, DsqlFamilyRepository, DsqlPaymentAccountRepository,
        DsqlTransactionRepository,
    },
};
use ledger_service::events::{LedgerEventConsumer, handle_sqs_batch};

struct EmptyTxRepo;

impl TransactionRepository for EmptyTxRepo {
    async fn find_by_id(
        &self,
        _family_id: FamilyId,
        _transaction_id: TransactionId,
    ) -> Result<Option<Transaction>, DomainError> {
        Ok(None)
    }

    async fn list_keyset(
        &self,
        _family_id: FamilyId,
        _filter: &TransactionListFilter,
    ) -> Result<Vec<ListedTransaction>, DomainError> {
        Ok(Vec::new())
    }

    async fn record<F>(
        &self,
        _family_id: FamilyId,
        _idempotency_key: Uuid,
        _expected: &TransactionIdempotencyPayload,
        _source_account_id: Option<AccountId>,
        _destination_account_id: Option<AccountId>,
        _category_id: Option<CategoryId>,
        _build: F,
    ) -> Result<(RecordOutcome, Vec<DomainEvent>), DomainError>
    where
        F: Fn(&RecordTransactionContext) -> Result<(Transaction, Vec<DomainEvent>), DomainError>
            + Send
            + Sync,
    {
        Err(DomainError::Internal {
            message: "unused in offline consumer test".to_owned(),
        })
    }

    async fn amend<F>(
        &self,
        _family_id: FamilyId,
        _original_id: TransactionId,
        _idempotency_key: Uuid,
        _expected: &TransactionIdempotencyPayload,
        _corrected_source_id: Option<AccountId>,
        _corrected_dest_id: Option<AccountId>,
        _corrected_category_id: Option<CategoryId>,
        _build: F,
    ) -> Result<(AmendOutcome, Vec<DomainEvent>), DomainError>
    where
        F: Fn(
                &Transaction,
                &MutationTargetState,
                &RecordTransactionContext,
            ) -> Result<(AmendedPair, Vec<DomainEvent>), DomainError>
            + Send
            + Sync,
    {
        Err(DomainError::Internal {
            message: "unused in offline consumer test".to_owned(),
        })
    }

    async fn soft_delete<F>(
        &self,
        _family_id: FamilyId,
        _transaction_id: TransactionId,
        _op: F,
    ) -> Result<Vec<DomainEvent>, DomainError>
    where
        F: Fn(&mut Transaction, &MutationTargetState) -> Result<Vec<DomainEvent>, DomainError>
            + Send
            + Sync,
    {
        Ok(Vec::new())
    }

    async fn reverse_by_idempotency_key<F>(
        &self,
        _family_id: FamilyId,
        _original_key: Uuid,
        _reversal_key: Uuid,
        _build: F,
    ) -> Result<(ReverseLoanPaymentOutcome, Vec<DomainEvent>), DomainError>
    where
        F: Fn(&Transaction, bool) -> Result<(Transaction, Vec<DomainEvent>), DomainError>
            + Send
            + Sync,
    {
        Ok((ReverseLoanPaymentOutcome::OriginalNotLedgerized, Vec::new()))
    }
}

struct RecordedTxRepo {
    account: AccountAccess,
}

impl TransactionRepository for RecordedTxRepo {
    async fn find_by_id(
        &self,
        _family_id: FamilyId,
        _transaction_id: TransactionId,
    ) -> Result<Option<Transaction>, DomainError> {
        Ok(None)
    }

    async fn list_keyset(
        &self,
        _family_id: FamilyId,
        _filter: &TransactionListFilter,
    ) -> Result<Vec<ListedTransaction>, DomainError> {
        Ok(Vec::new())
    }

    async fn record<F>(
        &self,
        _family_id: FamilyId,
        _idempotency_key: Uuid,
        _expected: &TransactionIdempotencyPayload,
        _source_account_id: Option<AccountId>,
        _destination_account_id: Option<AccountId>,
        _category_id: Option<CategoryId>,
        build: F,
    ) -> Result<(RecordOutcome, Vec<DomainEvent>), DomainError>
    where
        F: Fn(&RecordTransactionContext) -> Result<(Transaction, Vec<DomainEvent>), DomainError>
            + Send
            + Sync,
    {
        let ctx = RecordTransactionContext {
            source_account: Some(self.account.clone()),
            destination_account: None,
            category: None,
        };
        let (tx, events) = build(&ctx)?;
        Ok((RecordOutcome::Created(tx), events))
    }

    async fn amend<F>(
        &self,
        _family_id: FamilyId,
        _original_id: TransactionId,
        _idempotency_key: Uuid,
        _expected: &TransactionIdempotencyPayload,
        _corrected_source_id: Option<AccountId>,
        _corrected_dest_id: Option<AccountId>,
        _corrected_category_id: Option<CategoryId>,
        _build: F,
    ) -> Result<(AmendOutcome, Vec<DomainEvent>), DomainError>
    where
        F: Fn(
                &Transaction,
                &MutationTargetState,
                &RecordTransactionContext,
            ) -> Result<(AmendedPair, Vec<DomainEvent>), DomainError>
            + Send
            + Sync,
    {
        Err(DomainError::Internal {
            message: "unused".to_owned(),
        })
    }

    async fn soft_delete<F>(
        &self,
        _family_id: FamilyId,
        _transaction_id: TransactionId,
        _op: F,
    ) -> Result<Vec<DomainEvent>, DomainError>
    where
        F: Fn(&mut Transaction, &MutationTargetState) -> Result<Vec<DomainEvent>, DomainError>
            + Send
            + Sync,
    {
        Ok(Vec::new())
    }

    async fn reverse_by_idempotency_key<F>(
        &self,
        _family_id: FamilyId,
        _original_key: Uuid,
        _reversal_key: Uuid,
        _build: F,
    ) -> Result<(ReverseLoanPaymentOutcome, Vec<DomainEvent>), DomainError>
    where
        F: Fn(&Transaction, bool) -> Result<(Transaction, Vec<DomainEvent>), DomainError>
            + Send
            + Sync,
    {
        Ok((ReverseLoanPaymentOutcome::OriginalNotLedgerized, Vec::new()))
    }
}

#[tokio::test]
async fn ledger_events_acknowledges_unrelated_events_without_publishing() {
    let publisher = SpyPublisher::new();
    let consumer = LedgerEventConsumer {
        transactions: &EmptyTxRepo,
        publisher: &publisher,
        now: Utc::now().trunc_subsecs(6),
    };
    let unrelated = DomainEvent::Debt(DebtEvent::LoanPaidOff {
        family_id: FamilyId::new_v4(),
        loan_id: LoanId::new_v4(),
        occurred_at: Utc::now(),
    });
    consumer.handle_event(&unrelated).await.unwrap();
    assert!(publisher.events().await.is_empty());
}

#[tokio::test]
async fn ledger_events_reports_malformed_and_publish_failures_for_sqs_retry() {
    let publisher = SpyPublisher::failing("eventbridge down");
    let account_id = AccountId::new_v4();
    let repo = RecordedTxRepo {
        account: AccountAccess {
            account_id,
            owner_member_id: MemberId::new_v4(),
            kind: AccountKind::BankAccount,
            currency: CurrencyCode::try_new("EUR").unwrap(),
            is_deleted: false,
        },
    };
    let valid_event = sample_loan_payment_recorded(
        FamilyId::new_v4(),
        LoanPaymentId::now_v7(),
        MemberId::new_v4(),
        account_id,
        Utc::now().trunc_subsecs(6),
    )
    .unwrap();
    let sqs = sqs_event(vec![
        sqs_record("bad-msg", "not-json"),
        sqs_record("pub-fail-msg", &eventbridge_envelope(&valid_event)),
    ]);

    let response = handle_sqs_batch(&repo, &publisher, &sqs, Utc::now()).await;
    let failed: Vec<&str> = response
        .batch_item_failures
        .iter()
        .map(|item| item.item_identifier.as_str())
        .collect();
    assert_eq!(failed, vec!["bad-msg", "pub-fail-msg"]);
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p ledger_service --test ledger_events_pg -- --ignored)"]
async fn ld_29_ledger_events_republishes_both_events_on_every_duplicate_delivery() -> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let fam_repo = DsqlFamilyRepository::new(pool.clone());
    let acct_repo = DsqlPaymentAccountRepository::new(pool.clone());
    let tx_repo = DsqlTransactionRepository::new(pool.clone());
    let (family_id, owner) = seed_family(&fam_repo, "Ledger Events Family").await?;
    let account = seed_eur_account(&acct_repo, family_id, owner, "Checking").await?;

    let payment_id = LoanPaymentId::now_v7();
    let now = Utc::now().trunc_subsecs(6);
    let event =
        sample_loan_payment_recorded(family_id, payment_id, owner.member_id(), account.id(), now)?;
    let publisher = SpyPublisher::new();
    let sqs = sqs_event(vec![sqs_record(
        "delivery-1",
        &eventbridge_envelope(&event),
    )]);

    for delivery in 0..3 {
        let res = handle_sqs_batch(&tx_repo, &publisher, &sqs, now).await;
        assert!(
            res.batch_item_failures.is_empty(),
            "delivery {delivery} must succeed without batch failure"
        );
    }

    let row_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM ledger_transactions \
         WHERE family_id = $1 AND kind = 'loan_payment' AND idempotency_key = $2",
    )
    .bind(family_id.into_inner())
    .bind(derive_loan_payment_idempotency_key(family_id, payment_id))
    .fetch_one(&pool)
    .await?;
    assert_eq!(
        row_count, 1,
        "LD-29: exactly 1 loan_payment row (LD-28 derived key)"
    );

    let published = publisher.events().await;
    assert_eq!(
        published.len(),
        6,
        "LD-29: 2 events on each of 3 deliveries"
    );
    let recorded_events: Vec<_> = published
        .iter()
        .filter(|e| {
            matches!(
                e,
                DomainEvent::Ledger(LedgerEvent::TransactionRecorded { .. })
            )
        })
        .collect();
    assert_eq!(
        recorded_events.len(),
        3,
        "LD-29 (revised): TransactionRecorded published on every delivery"
    );
    assert!(
        recorded_events.windows(2).all(|w| w[0] == w[1]),
        "LD-29: replayed TransactionRecorded is rebuilt from the stored row, identical to the first"
    );

    let ledgerized_tx_ids: Vec<_> = published
        .iter()
        .filter_map(|e| match e {
            DomainEvent::Ledger(LedgerEvent::LoanPaymentLedgerized { transaction_id, .. }) => {
                Some(*transaction_id)
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        ledgerized_tx_ids.len(),
        3,
        "LD-29: LoanPaymentLedgerized published on every delivery"
    );
    assert!(
        ledgerized_tx_ids.windows(2).all(|w| w[0] == w[1]),
        "LD-29: every LoanPaymentLedgerized carries the same transaction_id"
    );
    Ok(())
}

#[tokio::test]
async fn ledger_events_acknowledges_reversal_when_original_not_ledgerized_yet() {
    let publisher = SpyPublisher::new();
    let consumer = LedgerEventConsumer {
        transactions: &EmptyTxRepo,
        publisher: &publisher,
        now: Utc::now().trunc_subsecs(6),
    };
    let eur = CurrencyCode::try_new("EUR").unwrap();
    let rev = DomainEvent::Debt(DebtEvent::LoanPaymentReversed {
        family_id: FamilyId::new_v4(),
        loan_id: LoanId::new_v4(),
        payment_id: LoanPaymentId::now_v7(),
        source_account_id: AccountId::new_v4(),
        amount: PositiveMoney::new(Decimal::new(25_000, 2), eur.clone()).unwrap(),
        principal_portion: NonNegativeMoney::new(Decimal::new(24_000, 2), eur).unwrap(),
        reversed_by: MemberId::new_v4(),
        occurred_at: Utc::now(),
    });
    consumer.handle_event(&rev).await.unwrap();
    assert!(publisher.events().await.is_empty());
}

struct StatefulReplayTxRepo {
    account: AccountAccess,
    stored: tokio::sync::Mutex<Option<Transaction>>,
}

impl TransactionRepository for StatefulReplayTxRepo {
    async fn find_by_id(
        &self,
        _: FamilyId,
        _: TransactionId,
    ) -> Result<Option<Transaction>, DomainError> {
        Ok(None)
    }

    async fn list_keyset(
        &self,
        _: FamilyId,
        _: &TransactionListFilter,
    ) -> Result<Vec<ListedTransaction>, DomainError> {
        Ok(Vec::new())
    }

    async fn record<F>(
        &self,
        _family_id: FamilyId,
        idempotency_key: Uuid,
        expected: &TransactionIdempotencyPayload,
        _source_account_id: Option<AccountId>,
        _destination_account_id: Option<AccountId>,
        _category_id: Option<CategoryId>,
        build: F,
    ) -> Result<(RecordOutcome, Vec<DomainEvent>), DomainError>
    where
        F: Fn(&RecordTransactionContext) -> Result<(Transaction, Vec<DomainEvent>), DomainError>
            + Send
            + Sync,
    {
        let mut guard = self.stored.lock().await;
        if let Some(existing) = guard.as_ref()
            && existing.idempotency_key() == idempotency_key
        {
            existing.verify_idempotent_replay(expected)?;
            return Ok((RecordOutcome::Replayed(existing.clone()), Vec::new()));
        }
        let ctx = RecordTransactionContext {
            source_account: Some(self.account.clone()),
            destination_account: None,
            category: None,
        };
        let (tx, events) = build(&ctx)?;
        *guard = Some(tx.clone());
        Ok((RecordOutcome::Created(tx), events))
    }

    async fn amend<F>(
        &self,
        _: FamilyId,
        _: TransactionId,
        _: Uuid,
        _: &TransactionIdempotencyPayload,
        _: Option<AccountId>,
        _: Option<AccountId>,
        _: Option<CategoryId>,
        _: F,
    ) -> Result<(AmendOutcome, Vec<DomainEvent>), DomainError>
    where
        F: Fn(
                &Transaction,
                &MutationTargetState,
                &RecordTransactionContext,
            ) -> Result<(AmendedPair, Vec<DomainEvent>), DomainError>
            + Send
            + Sync,
    {
        Err(DomainError::Internal {
            message: "unused".to_owned(),
        })
    }

    async fn soft_delete<F>(
        &self,
        _: FamilyId,
        _: TransactionId,
        _: F,
    ) -> Result<Vec<DomainEvent>, DomainError>
    where
        F: Fn(&mut Transaction, &MutationTargetState) -> Result<Vec<DomainEvent>, DomainError>
            + Send
            + Sync,
    {
        Ok(Vec::new())
    }

    async fn reverse_by_idempotency_key<F>(
        &self,
        _: FamilyId,
        _: Uuid,
        _: Uuid,
        _: F,
    ) -> Result<(ReverseLoanPaymentOutcome, Vec<DomainEvent>), DomainError>
    where
        F: Fn(&Transaction, bool) -> Result<(Transaction, Vec<DomainEvent>), DomainError>
            + Send
            + Sync,
    {
        Ok((ReverseLoanPaymentOutcome::OriginalNotLedgerized, Vec::new()))
    }
}

#[tokio::test]
async fn ledger_events_replays_loan_payment_recorded_after_loan_rename() -> Result<()> {
    let eur = CurrencyCode::try_new("EUR")?;
    let family_id = FamilyId::new_v4();
    let payment_id = LoanPaymentId::now_v7();
    let recorded_by = MemberId::new_v4();
    let account_id = AccountId::new_v4();
    let now = Utc::now().trunc_subsecs(6);

    let repo = StatefulReplayTxRepo {
        account: AccountAccess {
            account_id,
            owner_member_id: recorded_by,
            kind: AccountKind::BankAccount,
            currency: eur.clone(),
            is_deleted: false,
        },
        stored: tokio::sync::Mutex::new(None),
    };
    let publisher = SpyPublisher::new();
    let consumer = LedgerEventConsumer {
        transactions: &repo,
        publisher: &publisher,
        now,
    };

    let first_event =
        sample_loan_payment_recorded(family_id, payment_id, recorded_by, account_id, now)?;
    consumer.handle_event(&first_event).await?;

    let mut renamed_event = first_event;
    if let DomainEvent::Debt(DebtEvent::LoanPaymentRecorded {
        ref mut loan_name, ..
    }) = renamed_event
    {
        *loan_name = LoanName::try_new("Toyota Corolla")?;
    }
    consumer.handle_event(&renamed_event).await?;

    let published = publisher.events().await;
    let ledgerized_ids: Vec<TransactionId> = published
        .iter()
        .filter_map(|e| match e {
            DomainEvent::Ledger(LedgerEvent::LoanPaymentLedgerized { transaction_id, .. }) => {
                Some(*transaction_id)
            }
            _ => None,
        })
        .collect();
    assert_eq!(ledgerized_ids.len(), 2);
    assert_eq!(ledgerized_ids[0], ledgerized_ids[1]);
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p ledger_service --test ledger_events_pg -- --ignored)"]
async fn ld_32_ledger_events_handles_duplicate_loan_payment_reversed_idempotently() -> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let fam_repo = DsqlFamilyRepository::new(pool.clone());
    let acct_repo = DsqlPaymentAccountRepository::new(pool.clone());
    let tx_repo = DsqlTransactionRepository::new(pool.clone());
    let (family_id, owner) = seed_family(&fam_repo, "Reversal Events Family").await?;
    let account = seed_eur_account(&acct_repo, family_id, owner, "Checking").await?;

    let payment_id = LoanPaymentId::now_v7();
    let now = Utc::now().trunc_subsecs(6);
    let recorded =
        sample_loan_payment_recorded(family_id, payment_id, owner.member_id(), account.id(), now)?;
    let pub_rec = SpyPublisher::new();
    let rec_sqs = sqs_event(vec![sqs_record("rec-1", &eventbridge_envelope(&recorded))]);
    let rec_res = handle_sqs_batch(&tx_repo, &pub_rec, &rec_sqs, now).await;
    assert!(rec_res.batch_item_failures.is_empty());

    let eur = CurrencyCode::try_new("EUR")?;
    let reversed = DomainEvent::Debt(DebtEvent::LoanPaymentReversed {
        family_id,
        loan_id: LoanId::new_v4(),
        payment_id,
        source_account_id: account.id(),
        amount: PositiveMoney::new(Decimal::new(25_000, 2), eur.clone())?,
        principal_portion: NonNegativeMoney::new(Decimal::new(24_000, 2), eur)?,
        reversed_by: owner.member_id(),
        occurred_at: now + chrono::Duration::minutes(5),
    });
    let pub_rev = SpyPublisher::new();
    let rev_sqs = sqs_event(vec![sqs_record("rev-1", &eventbridge_envelope(&reversed))]);

    for delivery in 0..2 {
        let res = handle_sqs_batch(&tx_repo, &pub_rev, &rev_sqs, now).await;
        assert!(
            res.batch_item_failures.is_empty(),
            "LD-32: delivery {delivery} must be acknowledged"
        );
    }

    let rev_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM ledger_transactions \
         WHERE family_id = $1 AND kind = 'reversal'",
    )
    .bind(family_id.into_inner())
    .fetch_one(&pool)
    .await?;
    assert_eq!(rev_count, 1, "LD-32: exactly 1 standalone Reversal row");

    let rev_ids: Vec<TransactionId> = pub_rev
        .events()
        .await
        .into_iter()
        .filter_map(|e| match e {
            DomainEvent::Ledger(LedgerEvent::LoanPaymentReversalLedgerized {
                reversal_transaction_id,
                ..
            }) => Some(reversal_transaction_id),
            _ => None,
        })
        .collect();
    assert_eq!(rev_ids.len(), 2);
    assert_eq!(rev_ids[0], rev_ids[1]);
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p ledger_service --test ledger_events_pg -- --ignored)"]
async fn ld_36_ledger_events_writes_one_expense_row_and_republishes_on_every_recurring_delivery()
-> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let tx_repo = DsqlTransactionRepository::new(pool.clone());
    let fixture = seed_recurring_fixture(&pool, "Recurring Events Family").await?;
    let record_id = RecurringPaymentRecordId::now_v7();
    let event = sample_recurring_payment_recorded(&fixture, record_id)?;
    let now = utc(2026, 12, 5, 18, 30)?;
    let sqs = sqs_event(vec![sqs_record(
        "recurring-delivery",
        &eventbridge_envelope(&event),
    )]);

    let mut per_delivery = Vec::new();
    for delivery in 0..3 {
        let publisher = SpyPublisher::new();
        let res = handle_sqs_batch(&tx_repo, &publisher, &sqs, now).await;
        assert!(
            res.batch_item_failures.is_empty(),
            "LD-36: delivery {delivery} must be acknowledged"
        );
        per_delivery.push(publisher.events().await);
    }

    let key = derive_recurring_record_idempotency_key(fixture.family_id, record_id);
    let row_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM ledger_transactions \
         WHERE family_id = $1 AND kind = 'expense' AND idempotency_key = $2",
    )
    .bind(fixture.family_id.into_inner())
    .bind(key)
    .fetch_one(&pool)
    .await?;
    assert_eq!(row_count, 1, "LD-36: exactly 1 expense row for the record");
    let total_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM ledger_transactions WHERE family_id = $1")
            .bind(fixture.family_id.into_inner())
            .fetch_one(&pool)
            .await?;
    assert_eq!(total_rows, 1, "LD-36: no other row is written");

    let mut transaction_ids = Vec::new();
    for (delivery, events) in per_delivery.iter().enumerate() {
        let [
            DomainEvent::Ledger(LedgerEvent::TransactionRecorded { transaction_id, .. }),
            DomainEvent::Ledger(LedgerEvent::RecurringPaymentLedgerized {
                family_id,
                recurring_payment_id,
                record_id: ledgerized_record_id,
                transaction_id: ledgerized_tx_id,
                ..
            }),
        ] = events.as_slice()
        else {
            anyhow::bail!(
                "LD-36: delivery {delivery} must publish [TransactionRecorded, \
                 RecurringPaymentLedgerized], got {events:?}"
            );
        };
        assert_eq!(*family_id, fixture.family_id);
        assert_eq!(*recurring_payment_id, fixture.recurring_payment_id);
        assert_eq!(*ledgerized_record_id, record_id);
        assert_eq!(
            transaction_id, ledgerized_tx_id,
            "LD-36: both events of delivery {delivery} carry the row id"
        );
        transaction_ids.push(*transaction_id);
    }
    assert!(
        transaction_ids.windows(2).all(|w| w[0] == w[1]),
        "LD-36: every delivery carries the same transaction_id"
    );
    assert!(
        per_delivery.windows(2).all(|w| w[0][0] == w[1][0]),
        "LD-36: replayed TransactionRecorded is rebuilt from the stored row, identical to the first"
    );

    let stored = tx_repo
        .find_by_id(fixture.family_id, transaction_ids[0])
        .await?
        .context("stored expense row")?;
    assert_eq!(stored.idempotency_key(), key);
    assert_eq!(stored.kind(), TransactionKind::Expense);
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p ledger_service --test ledger_events_pg -- --ignored)"]
async fn ld_39_ledger_events_reverses_recurring_record_once_across_duplicate_deliveries()
-> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let tx_repo = DsqlTransactionRepository::new(pool.clone());
    let fixture = seed_recurring_fixture(&pool, "Recurring Reversal Family").await?;
    let record_id = RecurringPaymentRecordId::now_v7();
    let recorded = sample_recurring_payment_recorded(&fixture, record_id)?;
    let rec_res = handle_sqs_batch(
        &tx_repo,
        &SpyPublisher::new(),
        &sqs_event(vec![sqs_record("rec", &eventbridge_envelope(&recorded))]),
        utc(2026, 12, 5, 18, 30)?,
    )
    .await;
    assert!(rec_res.batch_item_failures.is_empty());

    let reversed = sample_recurring_record_reversed(&fixture, record_id);
    let rev_sqs = sqs_event(vec![sqs_record("rev", &eventbridge_envelope(&reversed))]);
    let now = utc(2026, 12, 9, 8, 0)?;
    let publisher = SpyPublisher::new();
    for delivery in 0..2 {
        let res = handle_sqs_batch(&tx_repo, &publisher, &rev_sqs, now).await;
        assert!(
            res.batch_item_failures.is_empty(),
            "LD-39 (a): delivery {delivery} must be acknowledged"
        );
    }

    let reversal_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM ledger_transactions \
         WHERE family_id = $1 AND kind = 'reversal' AND idempotency_key = $2",
    )
    .bind(fixture.family_id.into_inner())
    .bind(derive_recurring_record_reversal_idempotency_key(
        fixture.family_id,
        record_id,
    ))
    .fetch_one(&pool)
    .await?;
    assert_eq!(reversal_count, 1, "LD-39 (a): exactly 1 Reversal row");
    let all_reversals: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM ledger_transactions WHERE family_id = $1 AND kind = 'reversal'",
    )
    .bind(fixture.family_id.into_inner())
    .fetch_one(&pool)
    .await?;
    assert_eq!(all_reversals, 1, "LD-39 (a): no other Reversal row");

    let published = publisher.events().await;
    let reversal_ids: Vec<TransactionId> = published
        .iter()
        .filter_map(|e| match e {
            DomainEvent::Ledger(LedgerEvent::RecurringPaymentReversalLedgerized {
                reversal_transaction_id,
                ..
            }) => Some(*reversal_transaction_id),
            _ => None,
        })
        .collect();
    assert_eq!(
        reversal_ids.len(),
        2,
        "LD-39 (a): RecurringPaymentReversalLedgerized published on both deliveries"
    );
    assert_eq!(
        reversal_ids[0], reversal_ids[1],
        "LD-39 (a): both deliveries carry the same reversal_transaction_id"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p ledger_service --test ledger_events_pg -- --ignored)"]
async fn ld_39_ledger_events_leaves_recurring_reversal_unacknowledged_without_expense_row()
-> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let tx_repo = DsqlTransactionRepository::new(pool.clone());
    let fixture = seed_recurring_fixture(&pool, "Recurring Early Reversal").await?;
    let record_id = RecurringPaymentRecordId::now_v7();
    let reversed = sample_recurring_record_reversed(&fixture, record_id);
    let publisher = SpyPublisher::new();

    let res = handle_sqs_batch(
        &tx_repo,
        &publisher,
        &sqs_event(vec![sqs_record(
            "early-rev",
            &eventbridge_envelope(&reversed),
        )]),
        utc(2026, 12, 9, 8, 0)?,
    )
    .await;

    let failed: Vec<&str> = res
        .batch_item_failures
        .iter()
        .map(|item| item.item_identifier.as_str())
        .collect();
    assert_eq!(
        failed,
        vec!["early-rev"],
        "LD-39 (b): the message is not acknowledged"
    );
    let rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM ledger_transactions WHERE family_id = $1")
            .bind(fixture.family_id.into_inner())
            .fetch_one(&pool)
            .await?;
    assert_eq!(rows, 0, "LD-39 (b): no Reversal row");
    assert!(
        publisher.events().await.is_empty(),
        "LD-39 (b): nothing published"
    );
    Ok(())
}

struct RecurringFixture {
    family_id: FamilyId,
    member_id: MemberId,
    recurring_payment_id: RecurringPaymentId,
    account_id: AccountId,
    category_id: CategoryId,
}

/// Family `F`, active `MDL` payment account `A`, active family expense category `C`.
async fn seed_recurring_fixture(pool: &PgPool, name: &str) -> Result<RecurringFixture> {
    let fam_repo = DsqlFamilyRepository::new(pool.clone());
    let acct_repo = DsqlPaymentAccountRepository::new(pool.clone());
    let cat_repo = DsqlCategoryRepository::new(pool.clone());
    let (family_id, owner) = seed_family(&fam_repo, name).await?;
    let account = seed_account_in(
        &acct_repo,
        family_id,
        owner,
        "Bills",
        CurrencyCode::try_new("MDL")?,
    )
    .await?;
    let category = Category::create_custom(CreateCategoryParams {
        family_id,
        actor: owner,
        name: CategoryName::try_new("Housing")?,
        kind: CategoryKind::Expense,
        icon: None,
        color: None,
    })?;
    cat_repo.insert_new(&category).await?;
    Ok(RecurringFixture {
        family_id,
        member_id: owner.member_id(),
        recurring_payment_id: RecurringPaymentId::new_v4(),
        account_id: account.id(),
        category_id: category.id(),
    })
}

fn sample_recurring_payment_recorded(
    fixture: &RecurringFixture,
    record_id: RecurringPaymentRecordId,
) -> Result<DomainEvent> {
    Ok(DomainEvent::Recurring(
        RecurringEvent::RecurringPaymentRecorded {
            family_id: fixture.family_id,
            recurring_payment_id: fixture.recurring_payment_id,
            recurring_payment_name: RecurringName::try_new("Rent")?,
            record_id,
            payment_account_id: fixture.account_id,
            category_id: fixture.category_id,
            actual_amount: PositiveMoney::new(
                Decimal::new(125_000, 2),
                CurrencyCode::try_new("MDL")?,
            )?,
            paid_date: NaiveDate::from_ymd_opt(2026, 12, 5).context("valid date")?,
            recorded_by: fixture.member_id,
            occurred_at: utc(2026, 12, 5, 18, 0)?,
        },
    ))
}

fn sample_recurring_record_reversed(
    fixture: &RecurringFixture,
    record_id: RecurringPaymentRecordId,
) -> DomainEvent {
    DomainEvent::Recurring(RecurringEvent::RecurringPaymentRecordReversed {
        family_id: fixture.family_id,
        recurring_payment_id: fixture.recurring_payment_id,
        record_id,
        reversed_by: fixture.member_id,
        occurred_at: Utc::now().trunc_subsecs(6),
    })
}

fn utc(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> Result<DateTime<Utc>> {
    NaiveDate::from_ymd_opt(year, month, day)
        .and_then(|d| d.and_hms_opt(hour, minute, 0))
        .map(|dt| dt.and_utc())
        .context("valid UTC timestamp")
}

async fn start_migrated_postgres() -> Result<(ContainerAsync<Postgres>, PgPool)> {
    let container = Postgres::default().with_tag("16-alpine").start().await?;
    let host = container.get_host().await?;
    let port = container.get_host_port_ipv4(5432).await?;
    let url = format!("postgres://postgres:postgres@{host}:{port}/postgres");
    let pool = PgPoolOptions::new()
        .max_connections(6)
        .connect(&url)
        .await?;
    run_postgres_migrations(&pool).await?;
    seed_system_loan_kinds(&pool).await?;
    Ok((container, pool))
}

async fn seed_family(
    fam_repo: &DsqlFamilyRepository,
    name: &str,
) -> Result<(FamilyId, FamilyActor)> {
    let now = Utc::now().trunc_subsecs(6);
    let (family, _) = Family::create_at(
        FamilyName::try_new(name)?,
        CurrencyCode::try_new("EUR")?,
        UserId::new_v4(),
        MemberDisplayName::try_new("Owner")?,
        now,
    )?;
    let owner = FamilyActor::new(family.members()[0].id(), Role::Owner, &[]);
    let fid = family.id();
    fam_repo.insert_new(&family).await?;
    Ok((fid, owner))
}

async fn seed_eur_account(
    repo: &DsqlPaymentAccountRepository,
    family_id: FamilyId,
    owner: FamilyActor,
    name: &str,
) -> Result<PaymentAccount> {
    seed_account_in(repo, family_id, owner, name, CurrencyCode::try_new("EUR")?).await
}

async fn seed_account_in(
    repo: &DsqlPaymentAccountRepository,
    family_id: FamilyId,
    owner: FamilyActor,
    name: &str,
    currency: CurrencyCode,
) -> Result<PaymentAccount> {
    let (account, _) = PaymentAccount::register_at(
        RegisterAccountParams {
            family_id,
            actor: owner,
            owner_member_id: owner.member_id(),
            name: AccountName::try_new(name)?,
            kind: AccountKind::BankAccount,
            currency: currency.clone(),
            opening_balance: SignedMoney::zero(currency),
            credit_limit: None,
            last_four: None,
            bank_name: None,
            color: None,
            included_in_budget: true,
        },
        Utc::now().trunc_subsecs(6),
    )?;
    repo.insert_new(&account).await?;
    Ok(account)
}

fn sample_loan_payment_recorded(
    family_id: FamilyId,
    payment_id: LoanPaymentId,
    recorded_by: MemberId,
    source_account_id: AccountId,
    occurred_at: DateTime<Utc>,
) -> Result<DomainEvent> {
    let eur = CurrencyCode::try_new("EUR")?;
    let paid_date = NaiveDate::from_ymd_opt(2026, 12, 10).context("valid date")?;
    Ok(DomainEvent::Debt(DebtEvent::LoanPaymentRecorded {
        family_id,
        loan_id: LoanId::new_v4(),
        loan_name: LoanName::try_new("Mortgage")?,
        payment_id,
        recorded_by,
        source_account_id,
        destination_account_id: None,
        paid_date,
        amount: PositiveMoney::new(Decimal::new(25_000, 2), eur.clone())?,
        source_amount: None,
        principal_portion: NonNegativeMoney::new(Decimal::new(24_000, 2), eur.clone())?,
        interest_portion: NonNegativeMoney::new(Decimal::new(1_000, 2), eur.clone())?,
        remaining_balance: NonNegativeMoney::new(Decimal::new(76_000, 2), eur)?,
        occurred_at,
    }))
}

fn eventbridge_envelope(event: &DomainEvent) -> String {
    json!({
        "detail-type": event.detail_type(),
        "detail": event,
    })
    .to_string()
}

fn sqs_event(records: Vec<SqsMessage>) -> SqsEvent {
    let mut event = SqsEvent::default();
    event.records = records;
    event
}

fn sqs_record(message_id: &str, body: &str) -> SqsMessage {
    let mut msg = SqsMessage::default();
    msg.message_id = Some(message_id.to_owned());
    msg.body = Some(body.to_owned());
    msg
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p ledger_service --test ledger_events_pg -- --ignored)"]
async fn ld_42_43_ledger_events_handles_bookkeeping_and_replays_goal_contribution() -> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let tx_repo = DsqlTransactionRepository::new(pool.clone());
    let fx = seed_goal_fixture(&pool, "Goal Events 42 43").await?;
    let publisher = SpyPublisher::new();
    let now = Utc::now().trunc_subsecs(6);

    // LD-42 (a)-(c): bookkeeping-only contributions acknowledged with zero rows / events.
    for (idx, (src, dst)) in [
        (None, Some(fx.dst_account_id)),
        (Some(fx.src_account_id), None),
        (None, None),
    ]
    .into_iter()
    .enumerate()
    {
        let ev = sample_goal_contribution_recorded(&fx, GoalContributionId::now_v7(), src, dst)?;
        let res = handle_sqs_batch(
            &tx_repo,
            &publisher,
            &sqs_event(vec![sqs_record(
                &format!("bk-{idx}"),
                &eventbridge_envelope(&ev),
            )]),
            now,
        )
        .await;
        assert!(res.batch_item_failures.is_empty());
    }
    let count_after_bk: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM ledger_transactions WHERE family_id = $1")
            .bind(fx.family_id.into_inner())
            .fetch_one(&pool)
            .await?;
    assert_eq!(count_after_bk, 0);
    assert!(publisher.events().await.is_empty());

    // LD-43: 3 deliveries -> 1 transfer row, 3 identical pairs [TransactionRecorded, GoalContributionLedgerized].
    let q = GoalContributionId::now_v7();
    let ev = sample_goal_contribution_recorded(
        &fx,
        q,
        Some(fx.src_account_id),
        Some(fx.dst_account_id),
    )?;
    let sqs = sqs_event(vec![sqs_record("q-deliv", &eventbridge_envelope(&ev))]);
    for _ in 0..3 {
        let res = handle_sqs_batch(&tx_repo, &publisher, &sqs, now).await;
        assert!(res.batch_item_failures.is_empty());
    }
    let row_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM ledger_transactions \
         WHERE family_id = $1 AND kind = 'transfer' AND idempotency_key = $2",
    )
    .bind(fx.family_id.into_inner())
    .bind(derive_goal_contribution_idempotency_key(fx.family_id, q))
    .fetch_one(&pool)
    .await?;
    assert_eq!(row_count, 1);

    let published = publisher.events().await;
    assert_eq!(published.len(), 6);
    let ledgerized_tx_ids: Vec<TransactionId> = published
        .iter()
        .filter_map(|e| match e {
            DomainEvent::Ledger(LedgerEvent::GoalContributionLedgerized {
                transaction_id, ..
            }) => Some(*transaction_id),
            _ => None,
        })
        .collect();
    assert_eq!(ledgerized_tx_ids.len(), 3);
    assert!(ledgerized_tx_ids.windows(2).all(|w| w[0] == w[1]));
    let _ = ("LD-42", "LD-43");
    Ok(())
}

#[tokio::test]
#[ignore = "requires Docker (run: cargo test -p ledger_service --test ledger_events_pg -- --ignored)"]
async fn ld_46_47_ledger_events_handles_goal_reversal_bookkeeping_early_and_replay() -> Result<()> {
    let (_container, pool) = start_migrated_postgres().await?;
    let tx_repo = DsqlTransactionRepository::new(pool.clone());
    let fx = seed_goal_fixture(&pool, "Goal Events 46 47").await?;
    let publisher = SpyPublisher::new();
    let now = Utc::now().trunc_subsecs(6);

    // LD-46 (a), (b): bookkeeping reversal acknowledged without row or event.
    for (idx, (src, dst)) in [
        (None, Some(fx.dst_account_id)),
        (Some(fx.src_account_id), None),
    ]
    .into_iter()
    .enumerate()
    {
        let rev = sample_goal_contribution_reversed(&fx, GoalContributionId::now_v7(), src, dst);
        let res = handle_sqs_batch(
            &tx_repo,
            &publisher,
            &sqs_event(vec![sqs_record(
                &format!("bk-rev-{idx}"),
                &eventbridge_envelope(&rev),
            )]),
            now,
        )
        .await;
        assert!(res.batch_item_failures.is_empty());
    }
    assert!(publisher.events().await.is_empty());

    // LD-46 (c): both accounts set, but transfer row missing -> NOT acknowledged.
    let q_early = GoalContributionId::now_v7();
    let early_rev = sample_goal_contribution_reversed(
        &fx,
        q_early,
        Some(fx.src_account_id),
        Some(fx.dst_account_id),
    );
    let early_res = handle_sqs_batch(
        &tx_repo,
        &publisher,
        &sqs_event(vec![sqs_record(
            "early-goal-rev",
            &eventbridge_envelope(&early_rev),
        )]),
        now,
    )
    .await;
    assert_eq!(early_res.batch_item_failures.len(), 1);
    assert_eq!(
        early_res.batch_item_failures[0].item_identifier,
        "early-goal-rev"
    );

    // LD-47: record contribution, then reverse twice -> 1 Reversal row, same reversal_transaction_id.
    let q = GoalContributionId::now_v7();
    let rec = sample_goal_contribution_recorded(
        &fx,
        q,
        Some(fx.src_account_id),
        Some(fx.dst_account_id),
    )?;
    let rec_res = handle_sqs_batch(
        &tx_repo,
        &publisher,
        &sqs_event(vec![sqs_record("goal-rec", &eventbridge_envelope(&rec))]),
        now,
    )
    .await;
    assert!(rec_res.batch_item_failures.is_empty());

    let rev =
        sample_goal_contribution_reversed(&fx, q, Some(fx.src_account_id), Some(fx.dst_account_id));
    let rev_sqs = sqs_event(vec![sqs_record("goal-rev", &eventbridge_envelope(&rev))]);
    for _ in 0..2 {
        let res = handle_sqs_batch(&tx_repo, &publisher, &rev_sqs, now).await;
        assert!(res.batch_item_failures.is_empty());
    }
    let reversal_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM ledger_transactions \
         WHERE family_id = $1 AND kind = 'reversal' AND idempotency_key = $2",
    )
    .bind(fx.family_id.into_inner())
    .bind(derive_goal_contribution_reversal_idempotency_key(
        fx.family_id,
        q,
    ))
    .fetch_one(&pool)
    .await?;
    assert_eq!(reversal_count, 1);

    let rev_tx_ids: Vec<TransactionId> = publisher
        .events()
        .await
        .iter()
        .filter_map(|e| match e {
            DomainEvent::Ledger(LedgerEvent::GoalContributionReversalLedgerized {
                reversal_transaction_id,
                ..
            }) => Some(*reversal_transaction_id),
            _ => None,
        })
        .collect();
    assert_eq!(rev_tx_ids.len(), 2);
    assert_eq!(rev_tx_ids[0], rev_tx_ids[1]);
    let _ = ("LD-46", "LD-47");
    Ok(())
}

struct GoalFixture {
    family_id: FamilyId,
    member_id: MemberId,
    goal_id: GoalId,
    src_account_id: AccountId,
    dst_account_id: AccountId,
}

async fn seed_goal_fixture(pool: &PgPool, name: &str) -> Result<GoalFixture> {
    let fam_repo = DsqlFamilyRepository::new(pool.clone());
    let acct_repo = DsqlPaymentAccountRepository::new(pool.clone());
    let (family_id, owner) = seed_family(&fam_repo, name).await?;
    let src = seed_eur_account(&acct_repo, family_id, owner, "Checking").await?;
    let dst = seed_eur_account(&acct_repo, family_id, owner, "Savings").await?;
    Ok(GoalFixture {
        family_id,
        member_id: owner.member_id(),
        goal_id: GoalId::new_v4(),
        src_account_id: src.id(),
        dst_account_id: dst.id(),
    })
}

fn sample_goal_contribution_recorded(
    fx: &GoalFixture,
    contribution_id: GoalContributionId,
    source_account_id: Option<AccountId>,
    destination_account_id: Option<AccountId>,
) -> Result<DomainEvent> {
    Ok(DomainEvent::Planning(
        PlanningEvent::GoalContributionRecorded {
            family_id: fx.family_id,
            goal_id: fx.goal_id,
            goal_name: GoalName::try_new("Vacation")?,
            contribution_id,
            source_account_id,
            destination_account_id,
            amount: PositiveMoney::new(Decimal::new(10_000, 2), CurrencyCode::try_new("EUR")?)?,
            contributed_date: NaiveDate::from_ymd_opt(2026, 12, 7).context("valid date")?,
            recorded_by: fx.member_id,
            occurred_at: utc(2026, 12, 7, 20, 0)?,
        },
    ))
}

fn sample_goal_contribution_reversed(
    fx: &GoalFixture,
    contribution_id: GoalContributionId,
    source_account_id: Option<AccountId>,
    destination_account_id: Option<AccountId>,
) -> DomainEvent {
    DomainEvent::Planning(PlanningEvent::GoalContributionReversed {
        family_id: fx.family_id,
        goal_id: fx.goal_id,
        contribution_id,
        source_account_id,
        destination_account_id,
        reversed_by: fx.member_id,
        occurred_at: Utc::now().trunc_subsecs(6),
    })
}
