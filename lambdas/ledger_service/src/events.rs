//! `ledger_events` SQS consumer: ledgerizes committed loan payments (`LD-28`, `LD-29`) and
//! recurring payment records (`LD-36`, `LD-39`).

use aws_lambda_events::event::sqs::{SqsBatchResponse, SqsEvent};
use chrono::{DateTime, NaiveDate, SubsecRound, Utc};
use tracing::{info, warn};

use domain::{
    debt::DebtEvent,
    errors::DomainError,
    events::DomainEvent,
    ledger::{
        LedgerEvent, RecordGoalContributionTxParams, RecordLoanPaymentTxParams, RecordOutcome,
        RecordRecurringExpenseTxParams, ReverseLoanPaymentOutcome, Transaction,
        TransactionDescription, TransactionIdempotencyPayload, TransactionKind,
        TransactionRepository, derive_goal_contribution_idempotency_key,
        derive_goal_contribution_reversal_idempotency_key, derive_loan_payment_idempotency_key,
        derive_recurring_record_idempotency_key, derive_recurring_record_reversal_idempotency_key,
        loan_payment_occurred_at, loan_payment_row_amounts,
    },
    planning::PlanningEvent,
    recurring::RecurringEvent,
    shared_kernel::{
        AccountId, CategoryId, EventPublisher, FamilyId, GoalContributionId, GoalId, LoanPaymentId,
        MemberId, PositiveMoney, RecurringPaymentId, RecurringPaymentRecordId, TransactionId,
    },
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

/// The fields of `RecurringPaymentRecorded` the `expense` row is built from (`LD-34`).
struct RecordedRecurringEvent<'a> {
    family_id: FamilyId,
    recurring_payment_id: RecurringPaymentId,
    record_id: RecurringPaymentRecordId,
    recorded_by: MemberId,
    payment_account_id: AccountId,
    category_id: CategoryId,
    paid_date: NaiveDate,
    amount: &'a PositiveMoney,
    /// The item's name at record time.
    description: Option<TransactionDescription>,
}

/// The fields of `RecurringPaymentRecordReversed` the `Reversal` row is built from (`LD-37`).
#[derive(Clone, Copy)]
struct ReversedRecurringEvent {
    family_id: FamilyId,
    recurring_payment_id: RecurringPaymentId,
    record_id: RecurringPaymentRecordId,
    reversed_by: MemberId,
}

/// The fields of `GoalContributionRecorded` the `transfer` row is built from (`LD-40`).
struct RecordedGoalContributionEvent<'a> {
    family_id: FamilyId,
    goal_id: GoalId,
    contribution_id: GoalContributionId,
    recorded_by: MemberId,
    source_account_id: AccountId,
    destination_account_id: AccountId,
    contributed_date: NaiveDate,
    amount: &'a PositiveMoney,
    description: Option<TransactionDescription>,
}

/// The fields of `GoalContributionReversed` the `Reversal` row is built from (`LD-44`).
#[derive(Clone, Copy)]
struct ReversedGoalContributionEvent {
    family_id: FamilyId,
    goal_id: GoalId,
    contribution_id: GoalContributionId,
    reversed_by: MemberId,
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
            DomainEvent::Recurring(RecurringEvent::RecurringPaymentRecorded {
                family_id,
                recurring_payment_id,
                recurring_payment_name,
                record_id,
                payment_account_id,
                category_id,
                actual_amount,
                paid_date,
                recorded_by,
                ..
            }) => {
                let description = Some(TransactionDescription::try_new(
                    recurring_payment_name.as_ref(),
                )?);
                let input = RecordedRecurringEvent {
                    family_id: *family_id,
                    recurring_payment_id: *recurring_payment_id,
                    record_id: *record_id,
                    recorded_by: *recorded_by,
                    payment_account_id: *payment_account_id,
                    category_id: *category_id,
                    paid_date: *paid_date,
                    amount: actual_amount,
                    description,
                };
                self.handle_recurring_recorded(&input).await
            }
            DomainEvent::Recurring(RecurringEvent::RecurringPaymentRecordReversed {
                family_id,
                recurring_payment_id,
                record_id,
                reversed_by,
                ..
            }) => {
                self.handle_recurring_reversed(ReversedRecurringEvent {
                    family_id: *family_id,
                    recurring_payment_id: *recurring_payment_id,
                    record_id: *record_id,
                    reversed_by: *reversed_by,
                })
                .await
            }
            DomainEvent::Planning(PlanningEvent::GoalContributionRecorded {
                family_id,
                goal_id,
                goal_name,
                contribution_id,
                source_account_id: Some(source_account_id),
                destination_account_id: Some(destination_account_id),
                amount,
                contributed_date,
                recorded_by,
                ..
            }) => {
                let description = Some(TransactionDescription::try_new(goal_name.as_str())?);
                let input = RecordedGoalContributionEvent {
                    family_id: *family_id,
                    goal_id: *goal_id,
                    contribution_id: *contribution_id,
                    recorded_by: *recorded_by,
                    source_account_id: *source_account_id,
                    destination_account_id: *destination_account_id,
                    contributed_date: *contributed_date,
                    amount,
                    description,
                };
                self.handle_goal_contribution_recorded(&input).await
            }
            DomainEvent::Planning(PlanningEvent::GoalContributionRecorded { .. }) => Ok(()),
            DomainEvent::Planning(PlanningEvent::GoalContributionReversed {
                family_id,
                goal_id,
                contribution_id,
                source_account_id: Some(_),
                destination_account_id: Some(_),
                reversed_by,
                ..
            }) => {
                self.handle_goal_contribution_reversed(ReversedGoalContributionEvent {
                    family_id: *family_id,
                    goal_id: *goal_id,
                    contribution_id: *contribution_id,
                    reversed_by: *reversed_by,
                })
                .await
            }
            DomainEvent::Planning(PlanningEvent::GoalContributionReversed { .. }) => Ok(()),
            _ => Ok(()),
        }
    }

    /// `LD-36`: one `expense` row per record; every delivery publishes `TransactionRecorded` +
    /// `RecurringPaymentLedgerized`, rebuilt from the stored row on replays.
    async fn handle_recurring_recorded(
        &self,
        input: &RecordedRecurringEvent<'_>,
    ) -> Result<(), DomainError> {
        let expected = build_recurring_expected_payload(input);
        let (outcome, created_events) = self
            .transactions
            .record(
                input.family_id,
                derive_recurring_record_idempotency_key(input.family_id, input.record_id),
                &expected,
                Some(input.payment_account_id),
                None,
                Some(input.category_id),
                |ctx| {
                    let source_account =
                        ctx.source_account
                            .as_ref()
                            .ok_or(DomainError::AccountNotFound {
                                account_id: input.payment_account_id,
                            })?;
                    let category = ctx.category.as_ref().ok_or(DomainError::CategoryNotFound {
                        category_id: input.category_id,
                    })?;
                    Transaction::record_recurring_expense_at(
                        RecordRecurringExpenseTxParams {
                            family_id: input.family_id,
                            recurring_payment_id: input.recurring_payment_id,
                            record_id: input.record_id,
                            recorded_by: input.recorded_by,
                            source_account,
                            category,
                            paid_date: input.paid_date,
                            amount: input.amount.clone(),
                            description: input.description.clone(),
                        },
                        self.now,
                    )
                },
            )
            .await?;
        let (family_id, record_id) = (input.family_id, input.record_id);
        match outcome {
            RecordOutcome::Created(tx) => {
                info!(%family_id, %record_id, transaction_id = %tx.id(), "ledgerized recurring payment record");
                self.publisher.publish(&created_events).await
            }
            RecordOutcome::Replayed(existing) => {
                info!(
                    %family_id,
                    %record_id,
                    transaction_id = %existing.id(),
                    "re-publishing TransactionRecorded + RecurringPaymentLedgerized on duplicate delivery"
                );
                let ledgerized = DomainEvent::Ledger(LedgerEvent::RecurringPaymentLedgerized {
                    family_id,
                    recurring_payment_id: input.recurring_payment_id,
                    record_id,
                    transaction_id: existing.id(),
                    occurred_at: self.now.trunc_subsecs(6),
                });
                self.publisher
                    .publish(&[existing.to_recorded_event(), ledgerized])
                    .await
            }
        }
    }

    /// `LD-39`: one `Reversal` row per record, republished with the same id on replays; a
    /// reversal whose `expense` row is not written yet is not acknowledged (retry, then DLQ).
    async fn handle_recurring_reversed(
        &self,
        input: ReversedRecurringEvent,
    ) -> Result<(), DomainError> {
        let ReversedRecurringEvent {
            family_id,
            recurring_payment_id,
            record_id,
            reversed_by,
        } = input;
        let (outcome, created_events) = self
            .transactions
            .reverse_by_idempotency_key(
                family_id,
                derive_recurring_record_idempotency_key(family_id, record_id),
                derive_recurring_record_reversal_idempotency_key(family_id, record_id),
                |orig, amended| {
                    Transaction::reverse_recurring_expense_at(
                        orig,
                        amended,
                        recurring_payment_id,
                        record_id,
                        reversed_by,
                        self.now,
                    )
                },
            )
            .await?;
        match outcome {
            ReverseLoanPaymentOutcome::Created(tx) => {
                info!(%family_id, %record_id, reversal_transaction_id = %tx.id(), "ledgerized recurring payment record reversal");
                self.publisher.publish(&created_events).await
            }
            ReverseLoanPaymentOutcome::Replayed(existing) => {
                info!(
                    %family_id,
                    %record_id,
                    reversal_transaction_id = %existing.id(),
                    "re-publishing RecurringPaymentReversalLedgerized on duplicate delivery"
                );
                let event = DomainEvent::Ledger(LedgerEvent::RecurringPaymentReversalLedgerized {
                    family_id: existing.family_id(),
                    recurring_payment_id,
                    record_id,
                    reversal_transaction_id: existing.id(),
                    amendment_of_id: reversal_amendment_of_id(&existing)?,
                    source_account_id: existing.source_account_id(),
                    destination_account_id: existing.destination_account_id(),
                    amount: existing.amount().clone(),
                    original_occurred_at: existing.occurred_at(),
                    reversed_by: existing.recorded_by(),
                    occurred_at: self.now.trunc_subsecs(6),
                });
                self.publisher.publish(&[event]).await
            }
            ReverseLoanPaymentOutcome::OriginalNotLedgerized => {
                warn!(
                    %family_id,
                    %record_id,
                    "recurring payment record not yet ledgerized; leaving reversal unacknowledged"
                );
                Err(DomainError::Internal {
                    message: format!(
                        "Recurring payment record {record_id} has no ledger row yet; reversal retried"
                    ),
                })
            }
        }
    }

    /// `LD-43`: one `transfer` row per contribution; every delivery publishes `TransactionRecorded`
    /// + `GoalContributionLedgerized`, rebuilt from the stored row on replays.
    async fn handle_goal_contribution_recorded(
        &self,
        input: &RecordedGoalContributionEvent<'_>,
    ) -> Result<(), DomainError> {
        let expected = build_goal_contribution_expected_payload(input);
        let (outcome, created_events) = self
            .transactions
            .record(
                input.family_id,
                derive_goal_contribution_idempotency_key(input.family_id, input.contribution_id),
                &expected,
                Some(input.source_account_id),
                Some(input.destination_account_id),
                None,
                |ctx| {
                    let source_account =
                        ctx.source_account
                            .as_ref()
                            .ok_or(DomainError::AccountNotFound {
                                account_id: input.source_account_id,
                            })?;
                    let destination_account =
                        ctx.destination_account
                            .as_ref()
                            .ok_or(DomainError::AccountNotFound {
                                account_id: input.destination_account_id,
                            })?;
                    Transaction::record_goal_contribution_at(
                        RecordGoalContributionTxParams {
                            family_id: input.family_id,
                            goal_id: input.goal_id,
                            contribution_id: input.contribution_id,
                            recorded_by: input.recorded_by,
                            source_account,
                            destination_account,
                            contributed_date: input.contributed_date,
                            amount: input.amount.clone(),
                            description: input.description.clone(),
                        },
                        self.now,
                    )
                },
            )
            .await?;
        let (family_id, contribution_id) = (input.family_id, input.contribution_id);
        match outcome {
            RecordOutcome::Created(tx) => {
                info!(%family_id, %contribution_id, transaction_id = %tx.id(), "ledgerized goal contribution");
                self.publisher.publish(&created_events).await
            }
            RecordOutcome::Replayed(existing) => {
                info!(
                    %family_id,
                    %contribution_id,
                    transaction_id = %existing.id(),
                    "re-publishing TransactionRecorded + GoalContributionLedgerized on duplicate delivery"
                );
                let ledgerized = DomainEvent::Ledger(LedgerEvent::GoalContributionLedgerized {
                    family_id,
                    goal_id: input.goal_id,
                    contribution_id,
                    transaction_id: existing.id(),
                    occurred_at: self.now.trunc_subsecs(6),
                });
                self.publisher
                    .publish(&[existing.to_recorded_event(), ledgerized])
                    .await
            }
        }
    }

    /// `LD-46`, `LD-47`: one `Reversal` row per contribution, republished with the same id on
    /// replays; a reversal whose `transfer` row is not written yet is not acknowledged.
    async fn handle_goal_contribution_reversed(
        &self,
        input: ReversedGoalContributionEvent,
    ) -> Result<(), DomainError> {
        let ReversedGoalContributionEvent {
            family_id,
            goal_id,
            contribution_id,
            reversed_by,
        } = input;
        let (outcome, created_events) = self
            .transactions
            .reverse_by_idempotency_key(
                family_id,
                derive_goal_contribution_idempotency_key(family_id, contribution_id),
                derive_goal_contribution_reversal_idempotency_key(family_id, contribution_id),
                |orig, amended| {
                    Transaction::reverse_goal_contribution_at(
                        orig,
                        amended,
                        goal_id,
                        contribution_id,
                        reversed_by,
                        self.now,
                    )
                },
            )
            .await?;
        match outcome {
            ReverseLoanPaymentOutcome::Created(tx) => {
                info!(%family_id, %contribution_id, reversal_transaction_id = %tx.id(), "ledgerized goal contribution reversal");
                self.publisher.publish(&created_events).await
            }
            ReverseLoanPaymentOutcome::Replayed(existing) => {
                info!(
                    %family_id,
                    %contribution_id,
                    reversal_transaction_id = %existing.id(),
                    "re-publishing GoalContributionReversalLedgerized on duplicate delivery"
                );
                let event = DomainEvent::Ledger(LedgerEvent::GoalContributionReversalLedgerized {
                    family_id: existing.family_id(),
                    goal_id,
                    contribution_id,
                    reversal_transaction_id: existing.id(),
                    amendment_of_id: reversal_amendment_of_id(&existing)?,
                    source_account_id: existing.source_account_id(),
                    destination_account_id: existing.destination_account_id(),
                    amount: existing.amount().clone(),
                    original_occurred_at: existing.occurred_at(),
                    reversed_by: existing.recorded_by(),
                    occurred_at: self.now.trunc_subsecs(6),
                });
                self.publisher.publish(&[event]).await
            }
            ReverseLoanPaymentOutcome::OriginalNotLedgerized => {
                warn!(
                    %family_id,
                    %contribution_id,
                    "goal contribution not yet ledgerized; leaving reversal unacknowledged"
                );
                Err(DomainError::Internal {
                    message: format!(
                        "Goal contribution {contribution_id} has no ledger row yet; reversal retried"
                    ),
                })
            }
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

fn reversal_amendment_of_id(existing: &Transaction) -> Result<TransactionId, DomainError> {
    existing
        .amendment_of_id()
        .ok_or_else(|| DomainError::Internal {
            message: format!(
                "Reversal transaction {} missing amendment_of_id",
                existing.id()
            ),
        })
}

fn build_replayed_reversal_event(
    existing: &Transaction,
    payment_id: LoanPaymentId,
    now: DateTime<Utc>,
) -> Result<DomainEvent, DomainError> {
    Ok(DomainEvent::Ledger(
        LedgerEvent::LoanPaymentReversalLedgerized {
            family_id: existing.family_id(),
            payment_id,
            reversal_transaction_id: existing.id(),
            amendment_of_id: reversal_amendment_of_id(existing)?,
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

/// The payload a redelivered `RecurringPaymentRecorded`'s existing row must match (`LD-34`).
fn build_recurring_expected_payload(
    input: &RecordedRecurringEvent<'_>,
) -> TransactionIdempotencyPayload {
    TransactionIdempotencyPayload {
        recorded_by: input.recorded_by,
        kind: TransactionKind::Expense,
        amount: input.amount.clone(),
        destination_amount: None,
        source_account_id: Some(input.payment_account_id),
        destination_account_id: None,
        category_id: Some(input.category_id),
        tags: Vec::new(),
        description: input.description.clone(),
        occurred_at: loan_payment_occurred_at(input.paid_date),
    }
}

/// The payload a redelivered `GoalContributionRecorded`'s existing row must match (`LD-40`).
fn build_goal_contribution_expected_payload(
    input: &RecordedGoalContributionEvent<'_>,
) -> TransactionIdempotencyPayload {
    TransactionIdempotencyPayload {
        recorded_by: input.recorded_by,
        kind: TransactionKind::Transfer,
        amount: input.amount.clone(),
        destination_amount: None,
        source_account_id: Some(input.source_account_id),
        destination_account_id: Some(input.destination_account_id),
        category_id: None,
        tags: Vec::new(),
        description: input.description.clone(),
        occurred_at: loan_payment_occurred_at(input.contributed_date),
    }
}
