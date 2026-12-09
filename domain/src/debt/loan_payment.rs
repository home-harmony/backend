//! `LoanPayment` child entity and payment value types (`ADR-0008`, `ADR-0009`).

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    errors::DomainError,
    events::DomainEvent,
    shared_kernel::{
        authz::FamilyActor,
        ids::{AccountId, FamilyId, LoanId, LoanPaymentId, MemberId, TransactionId},
        money::{NonNegativeMoney, PositiveMoney},
    },
};

const LEDGER_STATUS_LEDGERIZED: &str = "ledgerized";
const LEDGER_STATUS_PENDING: &str = "pending";

/// Parameters for recording a new payment against an active [`super::Loan`].
#[derive(Debug, Clone)]
pub struct RecordLoanPaymentParams {
    pub actor: FamilyActor,
    pub paid_at: NaiveDate,
    pub amount: PositiveMoney,
    pub principal_portion: NonNegativeMoney,
    pub interest_portion: NonNegativeMoney,
    pub idempotency_key: Uuid,
}

/// Parameters for reconstituting (or constructing) a [`LoanPayment`] child entity.
#[derive(Debug, Clone)]
pub struct LoanPaymentParams {
    pub id: LoanPaymentId,
    pub loan_id: LoanId,
    pub family_id: FamilyId,
    pub source_account_id: AccountId,
    pub recorded_by: MemberId,
    pub paid_at: NaiveDate,
    pub amount: PositiveMoney,
    pub principal_portion: NonNegativeMoney,
    pub interest_portion: NonNegativeMoney,
    pub remaining_balance: NonNegativeMoney,
    pub prev_next_payment_date: NaiveDate,
    pub linked_transaction_id: Option<TransactionId>,
    pub idempotency_key: Uuid,
    pub created_at: DateTime<Utc>,
    pub reversed_at: Option<DateTime<Utc>>,
    pub reversed_by: Option<MemberId>,
    pub reversal_transaction_id: Option<TransactionId>,
}

/// Normalized request payload compared when replaying an existing `idempotency_key`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoanPaymentIdempotencyPayload {
    pub loan_id: LoanId,
    pub recorded_by: MemberId,
    pub source_account_id: AccountId,
    pub paid_at: NaiveDate,
    pub amount: PositiveMoney,
    pub principal_portion: NonNegativeMoney,
    pub interest_portion: NonNegativeMoney,
}

/// Interest/principal breakdown returned by [`super::Loan::suggested_split`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuggestedPaymentSplit {
    pub principal_portion: NonNegativeMoney,
    pub interest_portion: NonNegativeMoney,
    pub excess: NonNegativeMoney,
}

/// Persisted payment child entity belonging to a [`super::Loan`] (`debt_loan_payments`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoanPayment {
    /// UUID v7 primary key — time-ordered for keyset pagination.
    id: LoanPaymentId,
    loan_id: LoanId,
    family_id: FamilyId,
    source_account_id: AccountId,
    recorded_by: MemberId,
    paid_at: NaiveDate,
    amount: PositiveMoney,
    principal_portion: NonNegativeMoney,
    interest_portion: NonNegativeMoney,
    remaining_balance: NonNegativeMoney,
    prev_next_payment_date: NaiveDate,
    linked_transaction_id: Option<TransactionId>,
    idempotency_key: Uuid,
    created_at: DateTime<Utc>,
    reversed_at: Option<DateTime<Utc>>,
    reversed_by: Option<MemberId>,
    reversal_transaction_id: Option<TransactionId>,
}

impl LoanPayment {
    /// Reconstitutes a persisted [`LoanPayment`] row from storage.
    #[must_use]
    pub fn reconstitute(params: LoanPaymentParams) -> Self {
        Self::new_recorded(params)
    }

    pub(super) fn new_recorded(params: LoanPaymentParams) -> Self {
        Self {
            id: params.id,
            loan_id: params.loan_id,
            family_id: params.family_id,
            source_account_id: params.source_account_id,
            recorded_by: params.recorded_by,
            paid_at: params.paid_at,
            amount: params.amount,
            principal_portion: params.principal_portion,
            interest_portion: params.interest_portion,
            remaining_balance: params.remaining_balance,
            prev_next_payment_date: params.prev_next_payment_date,
            linked_transaction_id: params.linked_transaction_id,
            idempotency_key: params.idempotency_key,
            created_at: params.created_at,
            reversed_at: params.reversed_at,
            reversed_by: params.reversed_by,
            reversal_transaction_id: params.reversal_transaction_id,
        }
    }

    /// Verifies that an idempotent replay matches the original payment payload and caller.
    pub fn verify_idempotent_replay(
        &self,
        expected: &LoanPaymentIdempotencyPayload,
    ) -> Result<(), DomainError> {
        let matches = self.loan_id == expected.loan_id
            && self.recorded_by == expected.recorded_by
            && self.source_account_id == expected.source_account_id
            && self.paid_at == expected.paid_at
            && self.amount == expected.amount
            && self.principal_portion == expected.principal_portion
            && self.interest_portion == expected.interest_portion;

        if matches {
            return Ok(());
        }
        Err(DomainError::IdempotencyConflict {
            idempotency_key: self.idempotency_key,
        })
    }

    pub(super) fn mark_reversed(&mut self, reversed_at: DateTime<Utc>, reversed_by: MemberId) {
        self.reversed_at = Some(reversed_at);
        self.reversed_by = Some(reversed_by);
    }

    /// Builds [`DomainEvent::LoanPaymentReversed`] when this payment has been reversed (`LN-31`).
    #[must_use]
    pub fn to_reversed_event(&self) -> Option<DomainEvent> {
        let (Some(reversed_at), Some(reversed_by)) = (self.reversed_at, self.reversed_by) else {
            return None;
        };
        Some(DomainEvent::LoanPaymentReversed {
            family_id: self.family_id,
            loan_id: self.loan_id,
            payment_id: self.id,
            source_account_id: self.source_account_id,
            amount: self.amount.clone(),
            principal_portion: self.principal_portion.clone(),
            reversed_by,
            occurred_at: reversed_at,
        })
    }

    /// Returns `true` once a payment has been reversed (`LN-28`, `LN-29`).
    #[must_use]
    pub const fn is_reversed(&self) -> bool {
        self.reversed_at.is_some()
    }

    /// Returns `true` once `debt_events` has linked the asynchronous ledger row.
    #[must_use]
    pub const fn is_ledgerized(&self) -> bool {
        self.linked_transaction_id.is_some()
    }

    /// Returns `"ledgerized"` or `"pending"` for HTTP serialization.
    #[must_use]
    pub const fn ledger_status(&self) -> &'static str {
        if self.is_ledgerized() {
            LEDGER_STATUS_LEDGERIZED
        } else {
            LEDGER_STATUS_PENDING
        }
    }

    #[must_use]
    pub const fn id(&self) -> LoanPaymentId {
        self.id
    }

    #[must_use]
    pub const fn loan_id(&self) -> LoanId {
        self.loan_id
    }

    #[must_use]
    pub const fn family_id(&self) -> FamilyId {
        self.family_id
    }

    #[must_use]
    pub const fn source_account_id(&self) -> AccountId {
        self.source_account_id
    }

    #[must_use]
    pub const fn recorded_by(&self) -> MemberId {
        self.recorded_by
    }

    #[must_use]
    pub const fn paid_at(&self) -> NaiveDate {
        self.paid_at
    }

    #[must_use]
    pub const fn amount(&self) -> &PositiveMoney {
        &self.amount
    }

    #[must_use]
    pub const fn principal_portion(&self) -> &NonNegativeMoney {
        &self.principal_portion
    }

    #[must_use]
    pub const fn interest_portion(&self) -> &NonNegativeMoney {
        &self.interest_portion
    }

    #[must_use]
    pub const fn remaining_balance(&self) -> &NonNegativeMoney {
        &self.remaining_balance
    }

    #[must_use]
    pub const fn prev_next_payment_date(&self) -> NaiveDate {
        self.prev_next_payment_date
    }

    #[must_use]
    pub const fn linked_transaction_id(&self) -> Option<TransactionId> {
        self.linked_transaction_id
    }

    #[must_use]
    pub const fn idempotency_key(&self) -> Uuid {
        self.idempotency_key
    }

    #[must_use]
    pub const fn created_at(&self) -> DateTime<Utc> {
        self.created_at
    }

    #[must_use]
    pub const fn reversed_at(&self) -> Option<DateTime<Utc>> {
        self.reversed_at
    }

    #[must_use]
    pub const fn reversed_by(&self) -> Option<MemberId> {
        self.reversed_by
    }

    #[must_use]
    pub const fn reversal_transaction_id(&self) -> Option<TransactionId> {
        self.reversal_transaction_id
    }
}
