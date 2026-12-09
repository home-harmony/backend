//! `ledger_events` SQS consumer: ledgerizes committed loan payments (`LD-28`, `LD-29`).

use aws_lambda_events::event::sqs::{SqsBatchResponse, SqsEvent};
use chrono::{DateTime, NaiveDate, SubsecRound, Utc};
use tracing::info;

use domain::{
    errors::DomainError,
    events::DomainEvent,
    ledger::{
        RecordLoanPaymentTxParams, RecordOutcome, Transaction, TransactionDescription,
        TransactionIdempotencyPayload, TransactionKind, TransactionRepository,
        loan_payment_occurred_at,
    },
    shared_kernel::{AccountId, EventPublisher, FamilyId, LoanPaymentId, MemberId, PositiveMoney},
};
use infrastructure::events::consumer::{self, EventHandler};

/// Ports borrowed for a single SQS batch or Lambda invocation.
pub struct LedgerEventConsumer<'a, T, P> {
    pub transactions: &'a T,
    pub publisher: &'a P,
    pub now: DateTime<Utc>,
}

struct RecordedPaymentEvent<'a> {
    family_id: FamilyId,
    payment_id: LoanPaymentId,
    recorded_by: MemberId,
    source_account_id: AccountId,
    paid_at: NaiveDate,
    amount: &'a PositiveMoney,
    description: Option<TransactionDescription>,
}

impl<T, P> LedgerEventConsumer<'_, T, P>
where
    T: TransactionRepository,
    P: EventPublisher,
{
    /// Processes one [`DomainEvent`]; unrelated events are acknowledged without action.
    pub async fn handle_event(&self, event: &DomainEvent) -> Result<(), DomainError> {
        let DomainEvent::LoanPaymentRecorded {
            family_id,
            loan_name,
            payment_id,
            recorded_by,
            source_account_id,
            paid_at,
            amount,
            ..
        } = event
        else {
            return Ok(());
        };

        let description = Some(TransactionDescription::try_new(loan_name.as_str())?);
        let input = RecordedPaymentEvent {
            family_id: *family_id,
            payment_id: *payment_id,
            recorded_by: *recorded_by,
            source_account_id: *source_account_id,
            paid_at: *paid_at,
            amount,
            description,
        };
        let (outcome, created_events) = self.persist_payment_transaction(&input).await?;
        self.publish_outcome(*family_id, *payment_id, outcome, &created_events)
            .await
    }

    async fn persist_payment_transaction(
        &self,
        input: &RecordedPaymentEvent<'_>,
    ) -> Result<(RecordOutcome, Vec<DomainEvent>), DomainError> {
        let expected = build_expected_payload(input);
        self.transactions
            .record(
                input.family_id,
                input.payment_id.into_inner(),
                &expected,
                Some(input.source_account_id),
                None,
                None,
                |ctx| {
                    let source_account =
                        ctx.source_account
                            .as_ref()
                            .ok_or(DomainError::AccountNotFound {
                                account_id: input.source_account_id,
                            })?;
                    Transaction::record_loan_payment_at(
                        RecordLoanPaymentTxParams {
                            family_id: input.family_id,
                            payment_id: input.payment_id,
                            recorded_by: input.recorded_by,
                            source_account,
                            paid_at: input.paid_at,
                            amount: input.amount.clone(),
                            description: input.description.clone(),
                        },
                        self.now,
                    )
                },
            )
            .await
    }

    async fn publish_outcome(
        &self,
        family_id: FamilyId,
        payment_id: LoanPaymentId,
        outcome: RecordOutcome,
        created_events: &[DomainEvent],
    ) -> Result<(), DomainError> {
        match outcome {
            RecordOutcome::Created(tx) => {
                info!(%family_id, %payment_id, transaction_id = %tx.id(), "ledgerized loan payment");
                self.publisher.publish(created_events).await
            }
            RecordOutcome::Replayed(existing) => {
                info!(
                    %family_id,
                    %payment_id,
                    transaction_id = %existing.id(),
                    "re-publishing LoanPaymentLedgerized on duplicate delivery"
                );
                let ledgerized = DomainEvent::LoanPaymentLedgerized {
                    family_id,
                    payment_id,
                    transaction_id: existing.id(),
                    occurred_at: self.now.trunc_subsecs(6),
                };
                self.publisher.publish(&[ledgerized]).await
            }
        }
    }
}

impl<T, P> EventHandler for LedgerEventConsumer<'_, T, P>
where
    T: TransactionRepository,
    P: EventPublisher,
{
    async fn handle(&self, event: &DomainEvent) -> Result<(), DomainError> {
        self.handle_event(event).await
    }
}

/// Handles one SQS batch from `ledger_events` and reports partial batch failures (`LD-29`).
pub async fn handle_sqs_batch<T, P>(
    transactions: &T,
    publisher: &P,
    event: &SqsEvent,
    now: DateTime<Utc>,
) -> SqsBatchResponse
where
    T: TransactionRepository,
    P: EventPublisher,
{
    let handler = LedgerEventConsumer {
        transactions,
        publisher,
        now,
    };
    consumer::consume_batch(&handler, &event.records).await
}

fn build_expected_payload(input: &RecordedPaymentEvent<'_>) -> TransactionIdempotencyPayload {
    TransactionIdempotencyPayload {
        recorded_by: input.recorded_by,
        kind: TransactionKind::LoanPayment,
        amount: input.amount.clone(),
        destination_amount: None,
        source_account_id: Some(input.source_account_id),
        destination_account_id: None,
        category_id: None,
        tags: Vec::new(),
        description: input.description.clone(),
        occurred_at: loan_payment_occurred_at(input.paid_at),
    }
}
