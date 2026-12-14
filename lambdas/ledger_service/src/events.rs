//! `ledger_events` SQS consumer: ledgerizes committed loan payments (`LD-28`, `LD-29`).

use aws_lambda_events::event::sqs::{SqsBatchResponse, SqsEvent};
use chrono::{DateTime, NaiveDate, SubsecRound, Utc};
use tracing::info;

use domain::{
    debt::DebtEvent,
    errors::DomainError,
    events::DomainEvent,
    ledger::{
        LedgerEvent, RecordLoanPaymentTxParams, RecordOutcome, ReverseLoanPaymentOutcome,
        Transaction, TransactionDescription, TransactionIdempotencyPayload, TransactionKind,
        TransactionRepository, derive_loan_payment_idempotency_key, loan_payment_occurred_at,
        loan_payment_row_amounts,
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
    /// Linked credit card the payment goes into (`LD-33` (c)).
    destination_account_id: Option<AccountId>,
    paid_date: NaiveDate,
    /// In the loan's currency.
    amount: &'a PositiveMoney,
    /// In the payer's currency for a cross-currency payment (`LD-33` (b)/(d)).
    source_amount: Option<&'a PositiveMoney>,
    description: Option<TransactionDescription>,
}

impl<T, P> LedgerEventConsumer<'_, T, P>
where
    T: TransactionRepository,
    P: EventPublisher,
{
    /// Processes one [`DomainEvent`]; unrelated events are acknowledged without action.
    pub async fn handle_event(&self, event: &DomainEvent) -> Result<(), DomainError> {
        match event {
            DomainEvent::Debt(DebtEvent::LoanPaymentRecorded {
                family_id,
                loan_name,
                payment_id,
                recorded_by,
                source_account_id,
                destination_account_id,
                paid_date,
                amount,
                source_amount,
                ..
            }) => {
                let description = Some(TransactionDescription::try_new(loan_name.as_str())?);
                let input = RecordedPaymentEvent {
                    family_id: *family_id,
                    payment_id: *payment_id,
                    recorded_by: *recorded_by,
                    source_account_id: *source_account_id,
                    destination_account_id: *destination_account_id,
                    paid_date: *paid_date,
                    amount,
                    source_amount: source_amount.as_ref(),
                    description,
                };
                self.handle_recorded(&input).await
            }
            DomainEvent::Debt(DebtEvent::LoanPaymentReversed {
                family_id,
                payment_id,
                reversed_by,
                ..
            }) => {
                self.handle_reversed(*family_id, *payment_id, *reversed_by)
                    .await
            }
            _ => Ok(()),
        }
    }

    async fn handle_recorded(&self, input: &RecordedPaymentEvent<'_>) -> Result<(), DomainError> {
        let (outcome, created_events) = self.persist_payment_transaction(input).await?;
        self.publish_outcome(input.family_id, input.payment_id, outcome, &created_events)
            .await
    }

    async fn handle_reversed(
        &self,
        family_id: FamilyId,
        payment_id: LoanPaymentId,
        reversed_by: MemberId,
    ) -> Result<(), DomainError> {
        let (outcome, created_events) = self
            .transactions
            .reverse_loan_payment(family_id, payment_id, |orig, amended| {
                Transaction::reverse_loan_payment_at(
                    orig,
                    amended,
                    payment_id,
                    reversed_by,
                    self.now,
                )
            })
            .await?;
        self.publish_reversal_outcome(family_id, payment_id, outcome, &created_events)
            .await
    }

    async fn persist_payment_transaction(
        &self,
        input: &RecordedPaymentEvent<'_>,
    ) -> Result<(RecordOutcome, Vec<DomainEvent>), DomainError> {
        let expected = build_expected_payload(input)?;
        self.transactions
            .record(
                input.family_id,
                derive_loan_payment_idempotency_key(input.family_id, input.payment_id),
                &expected,
                Some(input.source_account_id),
                input.destination_account_id,
                None,
                |ctx| {
                    let source_account =
                        ctx.source_account
                            .as_ref()
                            .ok_or(DomainError::AccountNotFound {
                                account_id: input.source_account_id,
                            })?;
                    let destination_account = match input.destination_account_id {
                        Some(card_id) => Some(ctx.destination_account.as_ref().ok_or(
                            DomainError::AccountNotFound {
                                account_id: card_id,
                            },
                        )?),
                        None => None,
                    };
                    Transaction::record_loan_payment_at(
                        RecordLoanPaymentTxParams {
                            family_id: input.family_id,
                            payment_id: input.payment_id,
                            recorded_by: input.recorded_by,
                            source_account,
                            destination_account,
                            paid_date: input.paid_date,
                            amount: input.amount.clone(),
                            source_amount: input.source_amount.cloned(),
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
                    "re-publishing TransactionRecorded + LoanPaymentLedgerized on duplicate delivery"
                );
                // `LD-29` (revised 2026-12-09): both events on every delivery, the first rebuilt
                // from the stored row, so a lost first publish of either one is repaired.
                let ledgerized = DomainEvent::Ledger(LedgerEvent::LoanPaymentLedgerized {
                    family_id,
                    payment_id,
                    transaction_id: existing.id(),
                    occurred_at: self.now.trunc_subsecs(6),
                });
                self.publisher
                    .publish(&[existing.to_recorded_event(), ledgerized])
                    .await
            }
        }
    }

    async fn publish_reversal_outcome(
        &self,
        family_id: FamilyId,
        payment_id: LoanPaymentId,
        outcome: ReverseLoanPaymentOutcome,
        created_events: &[DomainEvent],
    ) -> Result<(), DomainError> {
        match outcome {
            ReverseLoanPaymentOutcome::Created(tx) => {
                info!(%family_id, %payment_id, reversal_transaction_id = %tx.id(), "ledgerized loan payment reversal");
                self.publisher.publish(created_events).await
            }
            ReverseLoanPaymentOutcome::Replayed(existing) => {
                info!(
                    %family_id,
                    %payment_id,
                    reversal_transaction_id = %existing.id(),
                    "re-publishing LoanPaymentReversalLedgerized on duplicate delivery"
                );
                let event = build_replayed_reversal_event(&existing, payment_id, self.now)?;
                self.publisher.publish(&[event]).await
            }
            ReverseLoanPaymentOutcome::OriginalNotLedgerized => {
                info!(
                    %family_id,
                    %payment_id,
                    "original loan payment not yet ledgerized; acknowledging reversal for sweep retry"
                );
                Ok(())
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

fn build_replayed_reversal_event(
    existing: &Transaction,
    payment_id: LoanPaymentId,
    now: DateTime<Utc>,
) -> Result<DomainEvent, DomainError> {
    let amendment_of_id = existing
        .amendment_of_id()
        .ok_or_else(|| DomainError::Internal {
            message: format!(
                "Reversal transaction {} missing amendment_of_id",
                existing.id()
            ),
        })?;
    Ok(DomainEvent::Ledger(
        LedgerEvent::LoanPaymentReversalLedgerized {
            family_id: existing.family_id(),
            payment_id,
            reversal_transaction_id: existing.id(),
            amendment_of_id,
            source_account_id: existing.source_account_id(),
            destination_account_id: existing.destination_account_id(),
            amount: existing.amount().clone(),
            original_occurred_at: existing.occurred_at(),
            reversed_by: existing.recorded_by(),
            occurred_at: now.trunc_subsecs(6),
        },
    ))
}

/// The payload a redelivered event's existing row must match; the amounts follow `LD-33`.
fn build_expected_payload(
    input: &RecordedPaymentEvent<'_>,
) -> Result<TransactionIdempotencyPayload, DomainError> {
    let (amount, destination_amount) = loan_payment_row_amounts(input.amount, input.source_amount)?;
    Ok(TransactionIdempotencyPayload {
        recorded_by: input.recorded_by,
        kind: TransactionKind::LoanPayment,
        amount,
        destination_amount,
        source_account_id: Some(input.source_account_id),
        destination_account_id: input.destination_account_id,
        category_id: None,
        tags: Vec::new(),
        description: input.description.clone(),
        occurred_at: loan_payment_occurred_at(input.paid_date),
    })
}
