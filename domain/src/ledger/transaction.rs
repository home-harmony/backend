//! `Transaction` aggregate root — immutable double-entry ledger movements and idempotency verification.
//!
//! # Invariants enforced:
//! - Every transaction leg carries strictly positive money (`PositiveMoney > 0`).
//! - `occurred_at` is normalized to microsecond precision (`trunc_subsecs(6)`) so
//!   PostgreSQL/Aurora DSQL `TIMESTAMPTZ` values round-trip identically on idempotent replays.
//! - Recording requires `RecordOwnTransactions` or `RecordAnyTransaction`; callers without
//!   `RecordAnyTransaction` may reference only accounts they own (`LD-12`).
//! - Referenced accounts and categories must be active (`deleted_at == None`, `LD-11`).
//! - `Income` requires `CategoryKind::Income`; `Expense` requires `CategoryKind::Expense`;
//!   `Transfer` and `CashWithdrawal` accept `None` or `Some(CategoryKind::Transfer)` (`LD-05`).
//! - `Transfer` and `CashWithdrawal` require distinct accounts (`LD-06`) and enforce
//!   same-currency / cross-currency `destination_amount` matching (`LD-08`, `LD-09`).
//! - `CashWithdrawal` requires a non-`Cash` source account and a `Cash` destination account (`LD-07`).
//! - Cross-currency movements expose pure `implied_rate` and `fx_spread` calculations (`LD-10`).
//! - Amendments leave the original active (`deleted_at == None`) and produce an atomic
//!   `(Reversal, Corrected)` pair with deterministic `Reversal.id < Corrected.id` (`LD-13`–`LD-15`, `LD-17`).
//! - Soft-deletion sets `deleted_at` on active un-amended non-reversal rows (`LD-16`, `LD-17`).
//! - Callers without `RecordAnyTransaction` may amend or soft-delete only rows they recorded
//!   whose every touched account they own, soft-deleted accounts included (`LD-21`).
//! - `LoanPayment` originals are never amended or soft-deleted here; the Debt & Loans context
//!   owns them (`LD-27`).
//! - `capabilities_for` is a read-only projection of the same original-row guard (`LD-25`, `LD-26`).
//! - Idempotent replay verifies exact normalized payload equality (`LD-18`).

use std::collections::BTreeMap;

use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime, SubsecRound, TimeDelta, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::{
    category::Category,
    errors::LedgerError,
    events::LedgerEvent,
    ports::AccountAccess,
    value_objects::{CategoryKind, Tag, TransactionDescription, TransactionKind},
};
use crate::{
    accounts::value_objects::AccountKind,
    errors::DomainError,
    events::DomainEvent,
    shared_kernel::{
        authz::{FamilyActor, FamilyMemberCapability},
        currency_code::CurrencyCode,
        ids::{
            AccountId, CategoryId, FamilyId, GoalContributionId, GoalId, LoanPaymentId, MemberId,
            RecurringPaymentId, RecurringPaymentRecordId, TransactionId,
        },
        money::{PositiveMoney, SignedMoney},
    },
};

const REVERSAL_IDEMPOTENCY_DOMAIN: &[u8] = b"home-harmony:reversal-idempotency:v1:";
const LOAN_PAYMENT_IDEMPOTENCY_DOMAIN: &[u8] = b"home-harmony:loan-payment-idempotency:v1:";
const RECURRING_RECORD_IDEMPOTENCY_DOMAIN: &[u8] = b"home-harmony:recurring-record-idempotency:v1:";
const RECURRING_RECORD_REVERSAL_IDEMPOTENCY_DOMAIN: &[u8] =
    b"home-harmony:recurring-record-reversal-idempotency:v1:";
const GOAL_CONTRIBUTION_IDEMPOTENCY_DOMAIN: &[u8] =
    b"home-harmony:goal-contribution-idempotency:v1:";
const GOAL_CONTRIBUTION_REVERSAL_IDEMPOTENCY_DOMAIN: &[u8] =
    b"home-harmony:goal-contribution-reversal-idempotency:v1:";
const TIMESTAMPTZ_SUBSEC_DIGITS: u16 = 6;
const RECORD_CAPABILITIES: [FamilyMemberCapability; 2] = [
    FamilyMemberCapability::RecordOwnTransactions,
    FamilyMemberCapability::RecordAnyTransaction,
];

/// Parameters for reconstituting a persisted [`Transaction`] aggregate.
#[derive(Debug, Clone)]
pub struct TransactionParams {
    pub id: TransactionId,
    pub family_id: FamilyId,
    pub recorded_by: MemberId,
    pub kind: TransactionKind,
    pub amount: PositiveMoney,
    pub destination_amount: Option<PositiveMoney>,
    pub source_account_id: Option<AccountId>,
    pub destination_account_id: Option<AccountId>,
    pub category_id: Option<CategoryId>,
    pub amendment_of_id: Option<TransactionId>,
    pub tags: Vec<Tag>,
    pub description: Option<TransactionDescription>,
    pub occurred_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub idempotency_key: Uuid,
    pub deleted_at: Option<DateTime<Utc>>,
    /// `source_type` / `source_id` (`LD-48`); `None` for rows of the transactions API.
    pub source: Option<TransactionSource>,
}

/// Parameters for recording an external [`TransactionKind::Income`] inflow.
#[derive(Debug, Clone)]
pub struct RecordIncomeParams<'a> {
    pub family_id: FamilyId,
    pub actor: FamilyActor,
    pub destination_account: &'a AccountAccess,
    pub category: Option<&'a Category>,
    pub amount: PositiveMoney,
    pub tags: Vec<Tag>,
    pub description: Option<TransactionDescription>,
    pub occurred_at: DateTime<Utc>,
    pub idempotency_key: Uuid,
}

/// Parameters for recording an external [`TransactionKind::Expense`] outflow.
#[derive(Debug, Clone)]
pub struct RecordExpenseParams<'a> {
    pub family_id: FamilyId,
    pub actor: FamilyActor,
    pub source_account: &'a AccountAccess,
    pub category: Option<&'a Category>,
    pub amount: PositiveMoney,
    pub tags: Vec<Tag>,
    pub description: Option<TransactionDescription>,
    pub occurred_at: DateTime<Utc>,
    pub idempotency_key: Uuid,
}

/// Parameters for recording an internal [`TransactionKind::Transfer`] or
/// [`TransactionKind::CashWithdrawal`] movement between two accounts.
#[derive(Debug, Clone)]
pub struct RecordTransferParams<'a> {
    pub family_id: FamilyId,
    pub actor: FamilyActor,
    pub source_account: &'a AccountAccess,
    pub destination_account: &'a AccountAccess,
    pub category: Option<&'a Category>,
    pub amount: PositiveMoney,
    pub destination_amount: Option<PositiveMoney>,
    pub tags: Vec<Tag>,
    pub description: Option<TransactionDescription>,
    pub occurred_at: DateTime<Utc>,
    pub idempotency_key: Uuid,
}

/// Type alias clarifying intent when calling [`Transaction::record_cash_withdrawal`].
pub type RecordCashWithdrawalParams<'a> = RecordTransferParams<'a>;

/// Parameters for ledgerizing a committed loan payment as a
/// [`TransactionKind::LoanPayment`] row (`LD-28`).
#[derive(Debug, Clone)]
pub struct RecordLoanPaymentTxParams<'a> {
    pub family_id: FamilyId,
    pub payment_id: LoanPaymentId,
    pub recorded_by: MemberId,
    pub source_account: &'a AccountAccess,
    /// The linked credit card the payment goes into (`LD-33` (c)); `None` for a manual loan.
    pub destination_account: Option<&'a AccountAccess>,
    pub paid_date: NaiveDate,
    /// The payment in the loan's currency.
    pub amount: PositiveMoney,
    /// What left the payer account, in its currency, for a cross-currency payment (`LD-33`
    /// (b)/(d)); `None` when the payer is in the loan's currency.
    pub source_amount: Option<PositiveMoney>,
    pub description: Option<TransactionDescription>,
}

/// Parameters for writing the `expense` row of a recurring payment record (`LD-34`), taken from
/// `RecurringPaymentRecorded`.
#[derive(Debug, Clone)]
pub struct RecordRecurringExpenseTxParams<'a> {
    pub family_id: FamilyId,
    pub recurring_payment_id: RecurringPaymentId,
    pub record_id: RecurringPaymentRecordId,
    pub recorded_by: MemberId,
    /// The record's payment account, soft-deleted included.
    pub source_account: &'a AccountAccess,
    /// The record's category, soft-deleted included.
    pub category: &'a Category,
    pub paid_date: NaiveDate,
    pub amount: PositiveMoney,
    /// The item's name at record time.
    pub description: Option<TransactionDescription>,
}

/// Parameters for writing the `transfer` row of a savings goal contribution (`LD-40`), taken from
/// `GoalContributionRecorded`.
#[derive(Debug, Clone)]
pub struct RecordGoalContributionTxParams<'a> {
    pub family_id: FamilyId,
    pub goal_id: GoalId,
    pub contribution_id: GoalContributionId,
    pub recorded_by: MemberId,
    /// Source account, soft-deleted included.
    pub source_account: &'a AccountAccess,
    /// Destination (goal's linked) account, soft-deleted included.
    pub destination_account: &'a AccountAccess,
    pub contributed_date: NaiveDate,
    pub amount: PositiveMoney,
    /// The goal's name at record time.
    pub description: Option<TransactionDescription>,
}

/// Parameters for amending an existing active [`Transaction`] via an atomic
/// `Reversal` + `Corrected` pair (`LD-13`–`LD-15`, `LD-17`).
#[derive(Debug, Clone)]
pub struct AmendTransactionParams<'a> {
    pub original: &'a Transaction,
    pub is_already_amended: bool,
    /// Accounts the **original** touches (source/destination), soft-deleted ones included (`LD-21`).
    pub original_accounts: &'a [AccountAccess],
    pub actor: FamilyActor,
    pub corrected_kind: TransactionKind,
    pub source_account: Option<&'a AccountAccess>,
    pub destination_account: Option<&'a AccountAccess>,
    pub category: Option<&'a Category>,
    pub amount: PositiveMoney,
    pub destination_amount: Option<PositiveMoney>,
    pub tags: Vec<Tag>,
    pub description: Option<TransactionDescription>,
    pub occurred_at: DateTime<Utc>,
    pub idempotency_key: Uuid,
}

/// What a caller may do with an existing transaction row right now (`LD-25`, `LD-26`).
///
/// Advisory read model for listings: it projects the exact original-row guard of
/// [`Transaction::amend_at`] and [`Transaction::soft_delete_at`]. `can_amend` does not judge a
/// specific corrected payload; that is still validated on submit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransactionCapabilities {
    pub can_amend: bool,
    pub can_delete: bool,
}

/// Atomic amendment pair produced by [`Transaction::amend`] / [`Transaction::amend_at`]:
/// a `Reversal` negating the original movement plus the `Corrected` replacement (`LD-13`, `LD-14`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AmendedPair {
    pub reversal: Transaction,
    pub corrected: Transaction,
}

/// Normalized request payload fields compared during idempotent replay verification (`LD-18`).
///
/// `recorded_by` is the calling member: a replay of another member's key is a conflict, never
/// a replay, so the response does not reveal the other member's transaction (`LD-22`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransactionIdempotencyPayload {
    pub recorded_by: MemberId,
    pub kind: TransactionKind,
    pub amount: PositiveMoney,
    pub destination_amount: Option<PositiveMoney>,
    pub source_account_id: Option<AccountId>,
    pub destination_account_id: Option<AccountId>,
    pub category_id: Option<CategoryId>,
    pub tags: Vec<Tag>,
    pub description: Option<TransactionDescription>,
    pub occurred_at: DateTime<Utc>,
}

/// The immutable `Transaction` aggregate root.
///
/// Represents a single double-entry compatible financial movement in a family's ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transaction {
    /// UUID v7 — time-ordered PK for sequential Aurora DSQL writes and keyset pagination.
    id: TransactionId,
    family_id: FamilyId,
    recorded_by: MemberId,
    kind: TransactionKind,
    amount: PositiveMoney,
    destination_amount: Option<PositiveMoney>,
    source_account_id: Option<AccountId>,
    destination_account_id: Option<AccountId>,
    category_id: Option<CategoryId>,
    amendment_of_id: Option<TransactionId>,
    tags: Vec<Tag>,
    description: Option<TransactionDescription>,
    occurred_at: DateTime<Utc>,
    created_at: DateTime<Utc>,
    idempotency_key: Uuid,
    /// Soft-delete timestamp. `None` means the transaction is active.
    deleted_at: Option<DateTime<Utc>>,
    /// What wrote the row, when it was not the transactions API (`LD-48`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<TransactionSource>,
}

/// The record a ledger row was written for (`LD-48`); stored as `source_type` + `source_id`.
/// Such a row changes only through its source's reverse (`LD-49`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", content = "id", rename_all = "snake_case")]
pub enum TransactionSource {
    /// A recurring payment record (`source_type = 'recurring_record'`).
    RecurringRecord(RecurringPaymentRecordId),
    /// A savings goal contribution (`source_type = 'goal_contribution'`).
    GoalContribution(GoalContributionId),
}

impl TransactionSource {
    /// Stored `source_type`.
    #[must_use]
    pub const fn type_str(self) -> &'static str {
        match self {
            Self::RecurringRecord(_) => "recurring_record",
            Self::GoalContribution(_) => "goal_contribution",
        }
    }

    /// Stored `source_id`.
    #[must_use]
    pub fn id(self) -> Uuid {
        match self {
            Self::RecurringRecord(id) => id.into_inner(),
            Self::GoalContribution(id) => id.into_inner(),
        }
    }

    /// Rebuilds the marker from `(source_type, source_id)`; `None` for an unknown type or an id
    /// that is not UUID v7.
    #[must_use]
    pub fn from_stored(source_type: &str, source_id: Uuid) -> Option<Self> {
        match source_type {
            "recurring_record" => RecurringPaymentRecordId::try_from_uuid(source_id)
                .ok()
                .map(Self::RecurringRecord),
            "goal_contribution" => GoalContributionId::try_from_uuid(source_id)
                .ok()
                .map(Self::GoalContribution),
            _ => None,
        }
    }
}

struct RecordedSpec {
    family_id: FamilyId,
    recorded_by: MemberId,
    kind: TransactionKind,
    amount: PositiveMoney,
    destination_amount: Option<PositiveMoney>,
    source_account_id: Option<AccountId>,
    destination_account_id: Option<AccountId>,
    category_id: Option<CategoryId>,
    amendment_of_id: Option<TransactionId>,
    tags: Vec<Tag>,
    description: Option<TransactionDescription>,
    occurred_at: DateTime<Utc>,
    created_at: DateTime<Utc>,
    idempotency_key: Uuid,
}

struct ValidatedCorrected {
    source_account_id: Option<AccountId>,
    destination_account_id: Option<AccountId>,
    category_id: Option<CategoryId>,
}

impl Transaction {
    /// Reconstitutes a `Transaction` aggregate from persisted state.
    #[must_use]
    pub fn reconstitute(params: TransactionParams) -> Self {
        Self {
            id: params.id,
            family_id: params.family_id,
            recorded_by: params.recorded_by,
            kind: params.kind,
            amount: params.amount,
            destination_amount: params.destination_amount,
            source_account_id: params.source_account_id,
            destination_account_id: params.destination_account_id,
            category_id: params.category_id,
            amendment_of_id: params.amendment_of_id,
            tags: params.tags,
            description: params.description,
            occurred_at: normalize_timestamp(params.occurred_at),
            created_at: normalize_timestamp(params.created_at),
            idempotency_key: params.idempotency_key,
            deleted_at: params.deleted_at,
            source: params.source,
        }
    }

    /// Records a new [`TransactionKind::Income`] transaction using `Utc::now()` as `created_at`.
    pub fn record_income(
        params: RecordIncomeParams<'_>,
    ) -> Result<(Self, Vec<DomainEvent>), DomainError> {
        Self::record_income_at(params, Utc::now())
    }

    /// Records a new [`TransactionKind::Income`] transaction at an explicit `now` timestamp.
    pub fn record_income_at(
        params: RecordIncomeParams<'_>,
        now: DateTime<Utc>,
    ) -> Result<(Self, Vec<DomainEvent>), DomainError> {
        authorize_account_recording(params.actor, params.destination_account)?;
        ensure_account_active(params.destination_account)?;
        let category_id = validate_required_category(params.category, CategoryKind::Income)?;
        validate_currency(
            &params.destination_account.currency,
            params.amount.currency(),
        )?;

        Ok(build_recorded_transaction(RecordedSpec {
            family_id: params.family_id,
            recorded_by: params.actor.member_id(),
            kind: TransactionKind::Income,
            amount: params.amount,
            destination_amount: None,
            source_account_id: None,
            destination_account_id: Some(params.destination_account.account_id),
            category_id: Some(category_id),
            amendment_of_id: None,
            tags: params.tags,
            description: params.description,
            occurred_at: params.occurred_at,
            created_at: now,
            idempotency_key: params.idempotency_key,
        }))
    }

    /// Records a new [`TransactionKind::Expense`] transaction using `Utc::now()` as `created_at`.
    pub fn record_expense(
        params: RecordExpenseParams<'_>,
    ) -> Result<(Self, Vec<DomainEvent>), DomainError> {
        Self::record_expense_at(params, Utc::now())
    }

    /// Records a new [`TransactionKind::Expense`] transaction at an explicit `now` timestamp.
    pub fn record_expense_at(
        params: RecordExpenseParams<'_>,
        now: DateTime<Utc>,
    ) -> Result<(Self, Vec<DomainEvent>), DomainError> {
        authorize_account_recording(params.actor, params.source_account)?;
        ensure_account_active(params.source_account)?;
        let category_id = validate_required_category(params.category, CategoryKind::Expense)?;
        validate_currency(&params.source_account.currency, params.amount.currency())?;

        Ok(build_recorded_transaction(RecordedSpec {
            family_id: params.family_id,
            recorded_by: params.actor.member_id(),
            kind: TransactionKind::Expense,
            amount: params.amount,
            destination_amount: None,
            source_account_id: Some(params.source_account.account_id),
            destination_account_id: None,
            category_id: Some(category_id),
            amendment_of_id: None,
            tags: params.tags,
            description: params.description,
            occurred_at: params.occurred_at,
            created_at: now,
            idempotency_key: params.idempotency_key,
        }))
    }

    /// Records a new [`TransactionKind::Transfer`] transaction using `Utc::now()` as `created_at`.
    pub fn record_transfer(
        params: RecordTransferParams<'_>,
    ) -> Result<(Self, Vec<DomainEvent>), DomainError> {
        Self::record_transfer_at(params, Utc::now())
    }

    /// Records a new [`TransactionKind::Transfer`] transaction at an explicit `now` timestamp.
    pub fn record_transfer_at(
        params: RecordTransferParams<'_>,
        now: DateTime<Utc>,
    ) -> Result<(Self, Vec<DomainEvent>), DomainError> {
        record_two_account_movement(params, TransactionKind::Transfer, false, now)
    }

    /// Records a new [`TransactionKind::CashWithdrawal`] transaction using `Utc::now()` as `created_at`.
    pub fn record_cash_withdrawal(
        params: RecordCashWithdrawalParams<'_>,
    ) -> Result<(Self, Vec<DomainEvent>), DomainError> {
        Self::record_cash_withdrawal_at(params, Utc::now())
    }

    /// Records a new [`TransactionKind::CashWithdrawal`] transaction at an explicit `now` timestamp.
    pub fn record_cash_withdrawal_at(
        params: RecordCashWithdrawalParams<'_>,
        now: DateTime<Utc>,
    ) -> Result<(Self, Vec<DomainEvent>), DomainError> {
        record_two_account_movement(params, TransactionKind::CashWithdrawal, true, now)
    }

    /// Ledgerizes a committed loan payment as a [`TransactionKind::LoanPayment`] row using
    /// `Utc::now()` as `created_at` (`LD-28`).
    pub fn record_loan_payment(
        params: RecordLoanPaymentTxParams<'_>,
    ) -> Result<(Self, Vec<DomainEvent>), DomainError> {
        Self::record_loan_payment_at(params, Utc::now())
    }

    /// Ledgerizes a committed loan payment at an explicit `now` timestamp (`LD-28`).
    pub fn record_loan_payment_at(
        params: RecordLoanPaymentTxParams<'_>,
        now: DateTime<Utc>,
    ) -> Result<(Self, Vec<DomainEvent>), DomainError> {
        ensure_account_active(params.source_account)?;
        if let Some(card) = params.destination_account {
            ensure_account_active(card)?;
            validate_currency(&card.currency, params.amount.currency())?;
        }
        let (amount, destination_amount) =
            loan_payment_row_amounts(&params.amount, params.source_amount.as_ref())?;
        validate_currency(&params.source_account.currency, amount.currency())?;
        let created_at = normalize_timestamp(now);
        let (transaction, recorded) = build_transaction_with_id(
            TransactionId::now_v7(),
            RecordedSpec {
                family_id: params.family_id,
                recorded_by: params.recorded_by,
                kind: TransactionKind::LoanPayment,
                amount,
                destination_amount,
                source_account_id: Some(params.source_account.account_id),
                destination_account_id: params.destination_account.map(|card| card.account_id),
                category_id: None,
                amendment_of_id: None,
                tags: Vec::new(),
                description: params.description,
                occurred_at: loan_payment_occurred_at(params.paid_date),
                created_at,
                idempotency_key: derive_loan_payment_idempotency_key(
                    params.family_id,
                    params.payment_id,
                ),
            },
        );
        let ledgerized = DomainEvent::Ledger(LedgerEvent::LoanPaymentLedgerized {
            family_id: params.family_id,
            payment_id: params.payment_id,
            transaction_id: transaction.id,
            occurred_at: created_at,
        });
        Ok((transaction, vec![recorded, ledgerized]))
    }

    /// Creates a standalone [`TransactionKind::Reversal`] entry for a reversed `LoanPayment`
    /// transaction using `Utc::now()` (`LD-31`, `LD-32`).
    pub fn reverse_loan_payment(
        original: &Transaction,
        is_already_amended: bool,
        payment_id: LoanPaymentId,
        reversed_by: MemberId,
    ) -> Result<(Self, Vec<DomainEvent>), DomainError> {
        Self::reverse_loan_payment_at(
            original,
            is_already_amended,
            payment_id,
            reversed_by,
            Utc::now(),
        )
    }

    /// Creates a standalone [`TransactionKind::Reversal`] entry for a reversed `LoanPayment`
    /// transaction at an explicit `now` timestamp (`LD-31`, `LD-32`).
    pub fn reverse_loan_payment_at(
        original: &Transaction,
        is_already_amended: bool,
        payment_id: LoanPaymentId,
        reversed_by: MemberId,
        now: DateTime<Utc>,
    ) -> Result<(Self, Vec<DomainEvent>), DomainError> {
        guard_loan_payment_reversal(original, is_already_amended, payment_id)?;
        let created_at = normalize_timestamp(now);
        let reversal = build_reversal_transaction(
            TransactionId::now_v7(),
            original,
            reversed_by,
            payment_id.into_inner(),
            created_at,
        );
        let event = build_loan_payment_reversal_ledgerized_event(
            original,
            &reversal,
            payment_id,
            reversed_by,
            created_at,
        );
        Ok((reversal, vec![event]))
    }

    /// Writes the `expense` row of a recurring payment record at an explicit `now` (`LD-34`,
    /// `LD-35`, `LD-48`): dated `paid_date` at 12:00 UTC, described with the item's name, keyed
    /// by [`derive_recurring_record_idempotency_key`] and marked with its source.
    pub fn record_recurring_expense_at(
        params: RecordRecurringExpenseTxParams<'_>,
        now: DateTime<Utc>,
    ) -> Result<(Self, Vec<DomainEvent>), DomainError> {
        ensure_account_active(params.source_account)?;
        let category_id = validate_required_category(Some(params.category), CategoryKind::Expense)?;
        validate_currency(&params.source_account.currency, params.amount.currency())?;
        let created_at = normalize_timestamp(now);
        let (mut transaction, recorded) = build_transaction_with_id(
            TransactionId::now_v7(),
            RecordedSpec {
                family_id: params.family_id,
                recorded_by: params.recorded_by,
                kind: TransactionKind::Expense,
                amount: params.amount,
                destination_amount: None,
                source_account_id: Some(params.source_account.account_id),
                destination_account_id: None,
                category_id: Some(category_id),
                amendment_of_id: None,
                tags: Vec::new(),
                description: params.description,
                occurred_at: loan_payment_occurred_at(params.paid_date),
                created_at,
                idempotency_key: derive_recurring_record_idempotency_key(
                    params.family_id,
                    params.record_id,
                ),
            },
        );
        transaction.source = Some(TransactionSource::RecurringRecord(params.record_id));
        let ledgerized = DomainEvent::Ledger(LedgerEvent::RecurringPaymentLedgerized {
            family_id: params.family_id,
            recurring_payment_id: params.recurring_payment_id,
            record_id: params.record_id,
            transaction_id: transaction.id,
            occurred_at: created_at,
        });
        Ok((transaction, vec![recorded, ledgerized]))
    }

    /// Writes the `Reversal` row of a reversed recurring payment record at an explicit `now`
    /// (`LD-37`, `LD-38`): mirrors `original`, keeps its date and category, has no source and no
    /// corrected row, and emits only `RecurringPaymentReversalLedgerized`.
    pub fn reverse_recurring_expense_at(
        original: &Transaction,
        is_already_amended: bool,
        recurring_payment_id: RecurringPaymentId,
        record_id: RecurringPaymentRecordId,
        reversed_by: MemberId,
        now: DateTime<Utc>,
    ) -> Result<(Self, Vec<DomainEvent>), DomainError> {
        guard_recurring_expense_reversal(original, is_already_amended, record_id)?;
        let created_at = normalize_timestamp(now);
        let mut reversal = build_reversal_transaction(
            TransactionId::now_v7(),
            original,
            reversed_by,
            record_id.into_inner(),
            created_at,
        );
        reversal.idempotency_key =
            derive_recurring_record_reversal_idempotency_key(original.family_id, record_id);
        let event = DomainEvent::Ledger(LedgerEvent::RecurringPaymentReversalLedgerized {
            family_id: original.family_id,
            recurring_payment_id,
            record_id,
            reversal_transaction_id: reversal.id,
            amendment_of_id: original.id,
            source_account_id: reversal.source_account_id,
            destination_account_id: reversal.destination_account_id,
            amount: reversal.amount.clone(),
            original_occurred_at: original.occurred_at,
            reversed_by,
            occurred_at: created_at,
        });
        Ok((reversal, vec![event]))
    }

    /// Writes the `transfer` row of a savings goal contribution at an explicit `now` (`LD-40`,
    /// `LD-41`, `LD-48`): dated `contributed_date` at 12:00 UTC, described with the goal's name,
    /// keyed by [`derive_goal_contribution_idempotency_key`] and marked with its source.
    pub fn record_goal_contribution_at(
        params: RecordGoalContributionTxParams<'_>,
        now: DateTime<Utc>,
    ) -> Result<(Self, Vec<DomainEvent>), DomainError> {
        ensure_account_active(params.source_account)?;
        ensure_account_active(params.destination_account)?;
        ensure_distinct_accounts(
            params.source_account.account_id,
            params.destination_account.account_id,
        )?;
        validate_currency(&params.source_account.currency, params.amount.currency())?;
        validate_currency(
            &params.destination_account.currency,
            params.amount.currency(),
        )?;
        let created_at = normalize_timestamp(now);
        let (mut transaction, recorded) = build_transaction_with_id(
            TransactionId::now_v7(),
            RecordedSpec {
                family_id: params.family_id,
                recorded_by: params.recorded_by,
                kind: TransactionKind::Transfer,
                amount: params.amount,
                destination_amount: None,
                source_account_id: Some(params.source_account.account_id),
                destination_account_id: Some(params.destination_account.account_id),
                category_id: None,
                amendment_of_id: None,
                tags: Vec::new(),
                description: params.description,
                occurred_at: loan_payment_occurred_at(params.contributed_date),
                created_at,
                idempotency_key: derive_goal_contribution_idempotency_key(
                    params.family_id,
                    params.contribution_id,
                ),
            },
        );
        transaction.source = Some(TransactionSource::GoalContribution(params.contribution_id));
        let ledgerized = DomainEvent::Ledger(LedgerEvent::GoalContributionLedgerized {
            family_id: params.family_id,
            goal_id: params.goal_id,
            contribution_id: params.contribution_id,
            transaction_id: transaction.id,
            occurred_at: created_at,
        });
        Ok((transaction, vec![recorded, ledgerized]))
    }

    /// Writes the `Reversal` row of a reversed goal contribution at an explicit `now` (`LD-44`,
    /// `LD-45`): mirrors `original`, keeps its date, has no source and no corrected row, and emits
    /// only `GoalContributionReversalLedgerized`.
    pub fn reverse_goal_contribution_at(
        original: &Transaction,
        is_already_amended: bool,
        goal_id: GoalId,
        contribution_id: GoalContributionId,
        reversed_by: MemberId,
        now: DateTime<Utc>,
    ) -> Result<(Self, Vec<DomainEvent>), DomainError> {
        guard_goal_contribution_reversal(original, is_already_amended, contribution_id)?;
        let created_at = normalize_timestamp(now);
        let mut reversal = build_reversal_transaction(
            TransactionId::now_v7(),
            original,
            reversed_by,
            contribution_id.into_inner(),
            created_at,
        );
        reversal.idempotency_key =
            derive_goal_contribution_reversal_idempotency_key(original.family_id, contribution_id);
        let event = DomainEvent::Ledger(LedgerEvent::GoalContributionReversalLedgerized {
            family_id: original.family_id,
            goal_id,
            contribution_id,
            reversal_transaction_id: reversal.id,
            amendment_of_id: original.id,
            source_account_id: reversal.source_account_id,
            destination_account_id: reversal.destination_account_id,
            amount: reversal.amount.clone(),
            original_occurred_at: original.occurred_at,
            reversed_by,
            occurred_at: created_at,
        });
        Ok((reversal, vec![event]))
    }

    /// Amends an active, un-amended non-reversal transaction using `Utc::now()` as `created_at`
    /// (`LD-13`–`LD-15`, `LD-17`).
    pub fn amend(
        params: AmendTransactionParams<'_>,
    ) -> Result<(AmendedPair, Vec<DomainEvent>), DomainError> {
        Self::amend_at(params, Utc::now())
    }

    /// Amends an active, un-amended non-reversal transaction at an explicit `now` timestamp,
    /// leaving `original` untouched and returning an atomic `(Reversal, Corrected)` pair
    /// (`LD-13`–`LD-15`, `LD-17`).
    ///
    /// Dating rule (`LD-19`, ADR-0012): the `Reversal` keeps `original.occurred_at` and
    /// `original.category_id`, so original + Reversal cancel inside the original month; the
    /// `Corrected` entry uses the client's `occurred_at` (any month). Both rows get
    /// `created_at == now` (`LD-24`).
    pub fn amend_at(
        params: AmendTransactionParams<'_>,
        now: DateTime<Utc>,
    ) -> Result<(AmendedPair, Vec<DomainEvent>), DomainError> {
        guard_mutable_target(
            params.original,
            params.is_already_amended,
            params.original_accounts,
            params.actor,
        )?;
        let validated = validate_corrected_payload(&params)?;
        let (reversal_id, corrected_id) = mint_ordered_transaction_ids();
        let occurred_at = normalize_timestamp(params.occurred_at);
        let created_at = normalize_timestamp(now);
        let original_id = params.original.id;
        let original_kind = params.original.kind;
        let reversal = build_reversal_transaction(
            reversal_id,
            params.original,
            params.actor.member_id(),
            params.idempotency_key,
            created_at,
        );
        let (corrected, recorded_event) =
            build_corrected_transaction(corrected_id, params, validated, occurred_at, created_at);
        let reversed_event =
            build_reversed_event(&reversal, &corrected, original_id, original_kind);
        Ok((
            AmendedPair {
                reversal,
                corrected,
            },
            vec![reversed_event, recorded_event],
        ))
    }

    /// Soft-deletes this active, un-amended non-reversal transaction using `Utc::now()`
    /// (`LD-16`, `LD-17`, `LD-21`, `LD-27`). `target_accounts` are the accounts this transaction
    /// touches, soft-deleted ones included.
    pub fn soft_delete(
        &mut self,
        actor: FamilyActor,
        is_already_amended: bool,
        target_accounts: &[AccountAccess],
    ) -> Result<Vec<DomainEvent>, DomainError> {
        self.soft_delete_at(actor, is_already_amended, target_accounts, Utc::now())
    }

    /// Soft-deletes this active, un-amended non-reversal transaction at an explicit `now`
    /// timestamp (`LD-16`, `LD-17`, `LD-21`, `LD-27`).
    pub fn soft_delete_at(
        &mut self,
        actor: FamilyActor,
        is_already_amended: bool,
        target_accounts: &[AccountAccess],
        now: DateTime<Utc>,
    ) -> Result<Vec<DomainEvent>, DomainError> {
        guard_mutable_target(self, is_already_amended, target_accounts, actor)?;
        let deleted_at = normalize_timestamp(now);
        self.deleted_at = Some(deleted_at);
        Ok(vec![DomainEvent::Ledger(LedgerEvent::TransactionDeleted {
            family_id: self.family_id,
            transaction_id: self.id,
            kind: self.kind,
            amount: self.amount.clone(),
            destination_amount: self.destination_amount.clone(),
            category_id: self.category_id,
            source_account_id: self.source_account_id,
            destination_account_id: self.destination_account_id,
            original_occurred_at: self.occurred_at,
            deleted_by: actor.member_id(),
            occurred_at: deleted_at,
        })])
    }

    /// Projects the mutation guard for `actor` onto this row without changing it (`LD-25`, `LD-26`).
    /// `touched_accounts` are the accounts this transaction touches, soft-deleted ones included.
    #[must_use]
    pub fn capabilities_for(
        &self,
        is_already_amended: bool,
        touched_accounts: &[AccountAccess],
        actor: FamilyActor,
    ) -> TransactionCapabilities {
        let allowed =
            guard_mutable_target(self, is_already_amended, touched_accounts, actor).is_ok();
        TransactionCapabilities {
            can_amend: allowed,
            can_delete: allowed,
        }
    }

    /// Verifies that an incoming request with the same `(family_id, idempotency_key)` is an
    /// exact replay of this active, non-amendment transaction (`LD-18`).
    pub fn verify_idempotent_replay(
        &self,
        candidate: &TransactionIdempotencyPayload,
    ) -> Result<(), DomainError> {
        let is_original_active = self.amendment_of_id.is_none() && self.deleted_at.is_none();
        if is_original_active && self.matches_idempotency_payload(candidate) {
            return Ok(());
        }
        Err(DomainError::IdempotencyConflict {
            idempotency_key: self.idempotency_key,
        })
    }

    /// Verifies that an incoming amendment request with the same `(family_id, idempotency_key)`
    /// is an exact replay of this active `Corrected` amendment for `target_original_id` (`LD-18`).
    pub fn verify_amendment_replay(
        &self,
        target_original_id: TransactionId,
        candidate: &TransactionIdempotencyPayload,
    ) -> Result<(), DomainError> {
        let is_matching_amendment = self.amendment_of_id == Some(target_original_id)
            && self.deleted_at.is_none()
            && self.kind != TransactionKind::Reversal;
        if is_matching_amendment && self.matches_idempotency_payload(candidate) {
            return Ok(());
        }
        Err(DomainError::IdempotencyConflict {
            idempotency_key: self.idempotency_key,
        })
    }

    /// Computes the implied cross-currency exchange rate (`destination_amount / amount`),
    /// returning `None` when `destination_amount` is absent (`LD-10`).
    #[must_use]
    pub fn implied_rate(&self) -> Option<Decimal> {
        let dest = self.destination_amount.as_ref()?;
        dest.amount().checked_div(self.amount.amount())
    }

    /// Computes the realized FX spread in `home_currency` (`source_in_home - dest_in_home`),
    /// where `rates` maps each quote currency to `1 quote = rate home_currency` (`LD-10`).
    ///
    /// Returns `None` for single-currency transactions, when a required rate is missing or
    /// non-positive, or on decimal arithmetic overflow.
    #[must_use]
    pub fn fx_spread(
        &self,
        home_currency: &CurrencyCode,
        rates: &BTreeMap<CurrencyCode, Decimal>,
    ) -> Option<SignedMoney> {
        let dest = self.destination_amount.as_ref()?;
        let source_in_home = convert_leg_to_home(&self.amount, home_currency, rates)?;
        let dest_in_home = convert_leg_to_home(dest, home_currency, rates)?;
        let spread = source_in_home.checked_sub(dest_in_home)?;
        Some(SignedMoney::new(spread, home_currency.clone()))
    }

    #[must_use]
    pub fn id(&self) -> TransactionId {
        self.id
    }

    #[must_use]
    pub fn family_id(&self) -> FamilyId {
        self.family_id
    }

    #[must_use]
    pub fn recorded_by(&self) -> MemberId {
        self.recorded_by
    }

    #[must_use]
    pub fn kind(&self) -> TransactionKind {
        self.kind
    }

    #[must_use]
    pub fn amount(&self) -> &PositiveMoney {
        &self.amount
    }

    #[must_use]
    pub fn destination_amount(&self) -> Option<&PositiveMoney> {
        self.destination_amount.as_ref()
    }

    #[must_use]
    pub fn source_account_id(&self) -> Option<AccountId> {
        self.source_account_id
    }

    #[must_use]
    pub fn destination_account_id(&self) -> Option<AccountId> {
        self.destination_account_id
    }

    #[must_use]
    pub fn category_id(&self) -> Option<CategoryId> {
        self.category_id
    }

    #[must_use]
    pub fn amendment_of_id(&self) -> Option<TransactionId> {
        self.amendment_of_id
    }

    #[must_use]
    pub fn tags(&self) -> &[Tag] {
        &self.tags
    }

    #[must_use]
    pub fn description(&self) -> Option<&TransactionDescription> {
        self.description.as_ref()
    }

    #[must_use]
    pub fn occurred_at(&self) -> DateTime<Utc> {
        self.occurred_at
    }

    #[must_use]
    pub fn created_at(&self) -> DateTime<Utc> {
        self.created_at
    }

    #[must_use]
    pub fn idempotency_key(&self) -> Uuid {
        self.idempotency_key
    }

    #[must_use]
    pub fn deleted_at(&self) -> Option<DateTime<Utc>> {
        self.deleted_at
    }

    /// What wrote this row, when it was not the transactions API (`LD-48`).
    #[must_use]
    pub const fn source(&self) -> Option<TransactionSource> {
        self.source
    }

    #[must_use]
    pub fn is_deleted(&self) -> bool {
        self.deleted_at.is_some()
    }

    /// Rebuilds the [`LedgerEvent::TransactionRecorded`] this row emitted when it was created.
    ///
    /// Deterministic (business `occurred_at`), so re-publishing it on a replay (`LD-29`) is
    /// idempotent for snapshot and projection consumers.
    #[must_use]
    pub fn to_recorded_event(&self) -> DomainEvent {
        DomainEvent::Ledger(LedgerEvent::TransactionRecorded {
            family_id: self.family_id,
            transaction_id: self.id,
            recorded_by: self.recorded_by,
            kind: self.kind,
            amount: self.amount.clone(),
            destination_amount: self.destination_amount.clone(),
            source_account_id: self.source_account_id,
            destination_account_id: self.destination_account_id,
            category_id: self.category_id,
            amendment_of_id: self.amendment_of_id,
            occurred_at: self.occurred_at,
        })
    }

    fn matches_idempotency_payload(&self, candidate: &TransactionIdempotencyPayload) -> bool {
        // Loan names are mutable on `Loan`, so a sweep replay after a rename carries the new
        // `loan_name` in `description` while all immutable financial fields match (`H1`).
        // Recurring items are renameable too: a sourced row's key is derived from its source
        // record, so the key match already pins the record and the name may differ.
        let description_matches = (self.kind == TransactionKind::LoanPayment
            && candidate.kind == TransactionKind::LoanPayment)
            || self.source.is_some()
            || self.description == candidate.description;
        self.recorded_by == candidate.recorded_by
            && self.kind == candidate.kind
            && self.amount == candidate.amount
            && self.destination_amount == candidate.destination_amount
            && self.source_account_id == candidate.source_account_id
            && self.destination_account_id == candidate.destination_account_id
            && self.category_id == candidate.category_id
            && self.tags == candidate.tags
            && description_matches
            && normalize_timestamp(self.occurred_at) == normalize_timestamp(candidate.occurred_at)
    }
}

/// Maps a payment business date (`NaiveDate`) to the deterministic ledger timestamp
/// `YYYY-MM-DDT12:00:00Z` used for `TransactionKind::LoanPayment` (`LD-28`).
#[must_use]
pub fn loan_payment_occurred_at(paid_date: NaiveDate) -> DateTime<Utc> {
    (NaiveDateTime::new(paid_date, NaiveTime::MIN) + TimeDelta::hours(12)).and_utc()
}

/// Deterministically derives an RFC 9562 UUID v8 reversal idempotency key domain-separated
/// by `family_id` from a client amendment `key` (`LD-18`).
#[must_use]
pub fn derive_reversal_idempotency_key(family_id: FamilyId, key: Uuid) -> Uuid {
    derive_domain_separated_key(REVERSAL_IDEMPOTENCY_DOMAIN, family_id, key)
}

/// Deterministically derives the RFC 9562 UUID v8 idempotency key of the `loan_payment` ledger
/// row for `payment_id`, domain-separated from client keys and reversal keys (`LD-28`).
#[must_use]
pub fn derive_loan_payment_idempotency_key(family_id: FamilyId, payment_id: LoanPaymentId) -> Uuid {
    derive_domain_separated_key(
        LOAN_PAYMENT_IDEMPOTENCY_DOMAIN,
        family_id,
        payment_id.into_inner(),
    )
}

/// The RFC 9562 UUID v8 idempotency key of the `expense` row written for a recurring payment
/// record (`LD-34`), with its own domain separator.
#[must_use]
pub fn derive_recurring_record_idempotency_key(
    family_id: FamilyId,
    record_id: RecurringPaymentRecordId,
) -> Uuid {
    derive_domain_separated_key(
        RECURRING_RECORD_IDEMPOTENCY_DOMAIN,
        family_id,
        record_id.into_inner(),
    )
}

/// The RFC 9562 UUID v8 idempotency key of the `Reversal` row of a recurring payment record
/// (`LD-37`), with its own domain separator.
#[must_use]
pub fn derive_recurring_record_reversal_idempotency_key(
    family_id: FamilyId,
    record_id: RecurringPaymentRecordId,
) -> Uuid {
    derive_domain_separated_key(
        RECURRING_RECORD_REVERSAL_IDEMPOTENCY_DOMAIN,
        family_id,
        record_id.into_inner(),
    )
}

/// The RFC 9562 UUID v8 idempotency key of the `transfer` row written for a goal contribution
/// (`LD-40`), with its own domain separator.
#[must_use]
pub fn derive_goal_contribution_idempotency_key(
    family_id: FamilyId,
    contribution_id: GoalContributionId,
) -> Uuid {
    derive_domain_separated_key(
        GOAL_CONTRIBUTION_IDEMPOTENCY_DOMAIN,
        family_id,
        contribution_id.into_inner(),
    )
}

/// The RFC 9562 UUID v8 idempotency key of the `Reversal` row of a goal contribution (`LD-44`),
/// with its own domain separator.
#[must_use]
pub fn derive_goal_contribution_reversal_idempotency_key(
    family_id: FamilyId,
    contribution_id: GoalContributionId,
) -> Uuid {
    derive_domain_separated_key(
        GOAL_CONTRIBUTION_REVERSAL_IDEMPOTENCY_DOMAIN,
        family_id,
        contribution_id.into_inner(),
    )
}

fn derive_domain_separated_key(domain: &[u8], family_id: FamilyId, key: Uuid) -> Uuid {
    let mut hasher = Sha256::new();
    hasher.update(domain);
    hasher.update(family_id.as_uuid().as_bytes());
    hasher.update(key.as_bytes());
    let digest = hasher.finalize();

    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

/// Verifies that `actor` has ledger recording rights on `account` (`LD-12`, `LD-21`).
///
/// Requires `RecordAnyTransaction`, or `RecordOwnTransactions` when `actor` owns `account`.
/// Reused by the Debt context (`S4-P0-16`) when validating payer accounts on loan payments.
pub fn authorize_account_recording(
    actor: FamilyActor,
    account: &AccountAccess,
) -> Result<(), DomainError> {
    actor.require_any(&RECORD_CAPABILITIES)?;
    if actor.can(FamilyMemberCapability::RecordAnyTransaction)
        || actor.is_member(account.owner_member_id)
    {
        return Ok(());
    }
    Err(DomainError::InsufficientRole { role: actor.role() })
}

fn record_two_account_movement(
    params: RecordTransferParams<'_>,
    kind: TransactionKind,
    require_cash_withdrawal: bool,
    now: DateTime<Utc>,
) -> Result<(Transaction, Vec<DomainEvent>), DomainError> {
    validate_two_accounts(
        params.actor,
        params.source_account,
        params.destination_account,
        require_cash_withdrawal,
    )?;
    let category_id = validate_optional_transfer_category(params.category)?;
    validate_transfer_amounts(
        &params.source_account.currency,
        &params.destination_account.currency,
        &params.amount,
        params.destination_amount.as_ref(),
    )?;

    Ok(build_recorded_transaction(RecordedSpec {
        family_id: params.family_id,
        recorded_by: params.actor.member_id(),
        kind,
        amount: params.amount,
        destination_amount: params.destination_amount,
        source_account_id: Some(params.source_account.account_id),
        destination_account_id: Some(params.destination_account.account_id),
        category_id,
        amendment_of_id: None,
        tags: params.tags,
        description: params.description,
        occurred_at: params.occurred_at,
        created_at: now,
        idempotency_key: params.idempotency_key,
    }))
}

/// Shared original-row guard of `amend_at` and `soft_delete_at` (`LD-15`–`LD-17`, `LD-21`, `LD-27`).
/// `capabilities_for` projects the same guard, so the two can never disagree (`LD-26`).
fn guard_mutable_target(
    target: &Transaction,
    is_already_amended: bool,
    target_accounts: &[AccountAccess],
    actor: FamilyActor,
) -> Result<(), DomainError> {
    match target.kind {
        TransactionKind::Reversal => {
            return Err(DomainError::Ledger(LedgerError::CannotAmendReversal));
        }
        TransactionKind::LoanPayment => {
            return Err(DomainError::Ledger(LedgerError::CannotMutateLoanPayment));
        }
        _ => {}
    }
    if target.source.is_some() {
        return Err(DomainError::Ledger(
            LedgerError::CannotMutateSourcedTransaction,
        ));
    }
    if target.is_deleted() {
        return Err(DomainError::Ledger(LedgerError::TransactionDeleted {
            transaction_id: target.id,
        }));
    }
    if is_already_amended {
        return Err(DomainError::Ledger(
            LedgerError::TransactionAlreadyAmended {
                transaction_id: target.id,
            },
        ));
    }
    authorize_transaction_mutation(target, target_accounts, actor)
}

/// `RecordAnyTransaction` callers may mutate any row; others only rows they recorded **and** whose
/// every touched account they own, soft-deleted accounts included (`LD-17`, `LD-21`). A touched
/// account missing from `target_accounts` fails closed.
fn authorize_transaction_mutation(
    target: &Transaction,
    target_accounts: &[AccountAccess],
    actor: FamilyActor,
) -> Result<(), DomainError> {
    let denied = DomainError::InsufficientRole { role: actor.role() };
    actor.require_any(&RECORD_CAPABILITIES)?;
    if actor.can(FamilyMemberCapability::RecordAnyTransaction) {
        return Ok(());
    }
    if !actor.is_member(target.recorded_by) {
        return Err(denied);
    }
    let owns_all_touched = touched_account_ids(target).all(|account_id| {
        target_accounts
            .iter()
            .any(|acc| acc.account_id == account_id && actor.is_member(acc.owner_member_id))
    });
    if owns_all_touched {
        Ok(())
    } else {
        Err(denied)
    }
}

fn touched_account_ids(tx: &Transaction) -> impl Iterator<Item = AccountId> {
    tx.source_account_id
        .into_iter()
        .chain(tx.destination_account_id)
}

fn validate_corrected_payload(
    params: &AmendTransactionParams<'_>,
) -> Result<ValidatedCorrected, DomainError> {
    match params.corrected_kind {
        TransactionKind::Income => validate_corrected_income(params),
        TransactionKind::Expense => validate_corrected_expense(params),
        TransactionKind::Transfer => validate_corrected_transfer(params, false),
        TransactionKind::CashWithdrawal => validate_corrected_transfer(params, true),
        TransactionKind::Reversal | TransactionKind::LoanPayment => {
            Err(DomainError::InvariantViolation {
                message: format!(
                    "Cannot amend transaction into kind '{}'",
                    params.corrected_kind
                ),
            })
        }
    }
}

fn validate_corrected_income(
    params: &AmendTransactionParams<'_>,
) -> Result<ValidatedCorrected, DomainError> {
    if params.source_account.is_some() || params.destination_amount.is_some() {
        return Err(DomainError::InvariantViolation {
            message: "Income transaction must not specify source_account or destination_amount"
                .to_owned(),
        });
    }
    let Some(destination_account) = params.destination_account else {
        return Err(DomainError::InvariantViolation {
            message: "Income transaction requires destination_account".to_owned(),
        });
    };
    authorize_account_recording(params.actor, destination_account)?;
    ensure_account_active(destination_account)?;
    let category_id = validate_required_category(params.category, CategoryKind::Income)?;
    validate_currency(&destination_account.currency, params.amount.currency())?;
    Ok(ValidatedCorrected {
        source_account_id: None,
        destination_account_id: Some(destination_account.account_id),
        category_id: Some(category_id),
    })
}

fn validate_corrected_expense(
    params: &AmendTransactionParams<'_>,
) -> Result<ValidatedCorrected, DomainError> {
    if params.destination_account.is_some() || params.destination_amount.is_some() {
        return Err(DomainError::InvariantViolation {
            message:
                "Expense transaction must not specify destination_account or destination_amount"
                    .to_owned(),
        });
    }
    let Some(source_account) = params.source_account else {
        return Err(DomainError::InvariantViolation {
            message: "Expense transaction requires source_account".to_owned(),
        });
    };
    authorize_account_recording(params.actor, source_account)?;
    ensure_account_active(source_account)?;
    let category_id = validate_required_category(params.category, CategoryKind::Expense)?;
    validate_currency(&source_account.currency, params.amount.currency())?;
    Ok(ValidatedCorrected {
        source_account_id: Some(source_account.account_id),
        destination_account_id: None,
        category_id: Some(category_id),
    })
}

fn validate_corrected_transfer(
    params: &AmendTransactionParams<'_>,
    require_cash_withdrawal: bool,
) -> Result<ValidatedCorrected, DomainError> {
    let (Some(source_account), Some(destination_account)) =
        (params.source_account, params.destination_account)
    else {
        return Err(DomainError::InvariantViolation {
            message: "Transfer transaction requires both source_account and destination_account"
                .to_owned(),
        });
    };
    validate_two_accounts(
        params.actor,
        source_account,
        destination_account,
        require_cash_withdrawal,
    )?;
    let category_id = validate_optional_transfer_category(params.category)?;
    validate_transfer_amounts(
        &source_account.currency,
        &destination_account.currency,
        &params.amount,
        params.destination_amount.as_ref(),
    )?;
    Ok(ValidatedCorrected {
        source_account_id: Some(source_account.account_id),
        destination_account_id: Some(destination_account.account_id),
        category_id,
    })
}

fn validate_two_accounts(
    actor: FamilyActor,
    source_account: &AccountAccess,
    destination_account: &AccountAccess,
    require_cash_withdrawal: bool,
) -> Result<(), DomainError> {
    authorize_account_recording(actor, source_account)?;
    authorize_account_recording(actor, destination_account)?;
    ensure_account_active(source_account)?;
    ensure_account_active(destination_account)?;
    ensure_distinct_accounts(source_account.account_id, destination_account.account_id)?;
    if require_cash_withdrawal {
        ensure_cash_withdrawal_kinds(source_account.kind, destination_account.kind)?;
    }
    Ok(())
}

fn ensure_account_active(account: &AccountAccess) -> Result<(), DomainError> {
    if account.is_deleted {
        return Err(DomainError::AccountDeleted {
            account_id: account.account_id,
        });
    }
    Ok(())
}

fn ensure_distinct_accounts(source: AccountId, destination: AccountId) -> Result<(), DomainError> {
    if source == destination {
        return Err(DomainError::SameAccountTransfer { account_id: source });
    }
    Ok(())
}

fn ensure_cash_withdrawal_kinds(
    source_kind: AccountKind,
    destination_kind: AccountKind,
) -> Result<(), DomainError> {
    if source_kind != AccountKind::Cash && destination_kind == AccountKind::Cash {
        return Ok(());
    }
    Err(DomainError::Ledger(
        LedgerError::InvalidCashWithdrawalAccounts,
    ))
}

fn validate_required_category(
    category: Option<&Category>,
    expected: CategoryKind,
) -> Result<CategoryId, DomainError> {
    let Some(cat) = category else {
        return Err(DomainError::CategoryKindMismatch {
            expected: expected.as_str().to_owned(),
            actual: "none".to_owned(),
        });
    };
    ensure_category_active(cat)?;
    ensure_category_kind(cat, expected)?;
    Ok(cat.id())
}

fn validate_optional_transfer_category(
    category: Option<&Category>,
) -> Result<Option<CategoryId>, DomainError> {
    let Some(cat) = category else {
        return Ok(None);
    };
    ensure_category_active(cat)?;
    ensure_category_kind(cat, CategoryKind::Transfer)?;
    Ok(Some(cat.id()))
}

fn ensure_category_active(category: &Category) -> Result<(), DomainError> {
    if category.is_deleted() {
        return Err(DomainError::CategoryDeleted {
            category_id: category.id(),
        });
    }
    Ok(())
}

fn ensure_category_kind(category: &Category, expected: CategoryKind) -> Result<(), DomainError> {
    if category.kind() != expected {
        return Err(DomainError::CategoryKindMismatch {
            expected: expected.as_str().to_owned(),
            actual: category.kind().as_str().to_owned(),
        });
    }
    Ok(())
}

fn validate_transfer_amounts(
    source_currency: &CurrencyCode,
    destination_currency: &CurrencyCode,
    amount: &PositiveMoney,
    destination_amount: Option<&PositiveMoney>,
) -> Result<(), DomainError> {
    validate_currency(source_currency, amount.currency())?;
    if source_currency == destination_currency {
        if destination_amount.is_some() {
            return Err(DomainError::Ledger(
                LedgerError::SameCurrencyDestinationForbidden,
            ));
        }
        return Ok(());
    }
    let Some(dest_amount) = destination_amount else {
        return Err(DomainError::Ledger(
            LedgerError::CrossCurrencyDestinationRequired,
        ));
    };
    validate_currency(destination_currency, dest_amount.currency())
}

fn validate_currency(expected: &CurrencyCode, actual: &CurrencyCode) -> Result<(), DomainError> {
    if actual != expected {
        return Err(DomainError::CurrencyMismatch {
            expected: expected.clone(),
            actual: actual.clone(),
        });
    }
    Ok(())
}

fn guard_loan_payment_reversal(
    original: &Transaction,
    is_already_amended: bool,
    payment_id: LoanPaymentId,
) -> Result<(), DomainError> {
    if original.kind != TransactionKind::LoanPayment {
        return Err(DomainError::InvariantViolation {
            message: "Only loan_payment transactions can be reversed via reverse_loan_payment_at"
                .to_owned(),
        });
    }
    if original.deleted_at.is_some() {
        return Err(DomainError::Ledger(LedgerError::TransactionDeleted {
            transaction_id: original.id,
        }));
    }
    if is_already_amended {
        return Err(DomainError::Ledger(
            LedgerError::TransactionAlreadyAmended {
                transaction_id: original.id,
            },
        ));
    }
    if original.idempotency_key
        != derive_loan_payment_idempotency_key(original.family_id, payment_id)
    {
        return Err(DomainError::InvariantViolation {
            message: "payment_id does not match loan_payment transaction idempotency_key"
                .to_owned(),
        });
    }
    Ok(())
}

/// `LD-38`: only the un-amended `expense` row written for `record_id` can be reversed this way.
fn guard_recurring_expense_reversal(
    original: &Transaction,
    is_already_amended: bool,
    record_id: RecurringPaymentRecordId,
) -> Result<(), DomainError> {
    if original.kind != TransactionKind::Expense {
        return Err(DomainError::InvariantViolation {
            message: "Only expense transactions can be reversed via reverse_recurring_expense_at"
                .to_owned(),
        });
    }
    if original.idempotency_key
        != derive_recurring_record_idempotency_key(original.family_id, record_id)
    {
        return Err(DomainError::InvariantViolation {
            message: "record_id does not match the expense transaction idempotency_key".to_owned(),
        });
    }
    if original.deleted_at.is_some() {
        return Err(DomainError::Ledger(LedgerError::TransactionDeleted {
            transaction_id: original.id,
        }));
    }
    if is_already_amended {
        return Err(DomainError::Ledger(
            LedgerError::TransactionAlreadyAmended {
                transaction_id: original.id,
            },
        ));
    }
    Ok(())
}

/// `LD-45`: only the un-amended `transfer` row written for `contribution_id` can be reversed
/// this way.
fn guard_goal_contribution_reversal(
    original: &Transaction,
    is_already_amended: bool,
    contribution_id: GoalContributionId,
) -> Result<(), DomainError> {
    if original.kind != TransactionKind::Transfer {
        return Err(DomainError::InvariantViolation {
            message: "Only transfer transactions can be reversed via reverse_goal_contribution_at"
                .to_owned(),
        });
    }
    if original.idempotency_key
        != derive_goal_contribution_idempotency_key(original.family_id, contribution_id)
    {
        return Err(DomainError::InvariantViolation {
            message: "contribution_id does not match the transfer transaction idempotency_key"
                .to_owned(),
        });
    }
    if original.deleted_at.is_some() {
        return Err(DomainError::Ledger(LedgerError::TransactionDeleted {
            transaction_id: original.id,
        }));
    }
    if is_already_amended {
        return Err(DomainError::Ledger(
            LedgerError::TransactionAlreadyAmended {
                transaction_id: original.id,
            },
        ));
    }
    Ok(())
}

fn build_loan_payment_reversal_ledgerized_event(
    original: &Transaction,
    reversal: &Transaction,
    payment_id: LoanPaymentId,
    reversed_by: MemberId,
    created_at: DateTime<Utc>,
) -> DomainEvent {
    DomainEvent::Ledger(LedgerEvent::LoanPaymentReversalLedgerized {
        family_id: original.family_id,
        payment_id,
        reversal_transaction_id: reversal.id,
        amendment_of_id: original.id,
        source_account_id: reversal.source_account_id,
        destination_account_id: reversal.destination_account_id,
        amount: reversal.amount.clone(),
        original_occurred_at: original.occurred_at,
        reversed_by,
        occurred_at: created_at,
    })
}

fn mint_ordered_transaction_ids() -> (TransactionId, TransactionId) {
    loop {
        let first = TransactionId::now_v7();
        let second = TransactionId::now_v7();
        if first < second {
            return (first, second);
        }
        if second < first {
            return (second, first);
        }
    }
}

/// `(amount, destination_amount)` of a `loan_payment` row (`LD-33`): the row's `amount` is what
/// leaves the payer account, in its currency; a cross-currency payment also records the loan
/// amount as `destination_amount` (as `LD-08`/`LD-09`). `source_amount` in the loan's own
/// currency is rejected (`SameCurrencySourceAmountForbidden`).
pub fn loan_payment_row_amounts(
    loan_amount: &PositiveMoney,
    source_amount: Option<&PositiveMoney>,
) -> Result<(PositiveMoney, Option<PositiveMoney>), DomainError> {
    match source_amount {
        None => Ok((loan_amount.clone(), None)),
        Some(source) if source.currency() == loan_amount.currency() => {
            Err(DomainError::SameCurrencySourceAmountForbidden)
        }
        Some(source) => Ok((source.clone(), Some(loan_amount.clone()))),
    }
}

fn build_reversal_transaction(
    reversal_id: TransactionId,
    original: &Transaction,
    caller_member_id: MemberId,
    client_idempotency_key: Uuid,
    created_at: DateTime<Utc>,
) -> Transaction {
    let (amount, destination_amount) = invert_original_amounts(original);
    Transaction {
        id: reversal_id,
        family_id: original.family_id,
        recorded_by: caller_member_id,
        kind: TransactionKind::Reversal,
        amount,
        destination_amount,
        source_account_id: original.destination_account_id,
        destination_account_id: original.source_account_id,
        category_id: original.category_id,
        amendment_of_id: Some(original.id),
        tags: Vec::new(),
        description: None,
        occurred_at: original.occurred_at,
        created_at,
        idempotency_key: derive_reversal_idempotency_key(
            original.family_id,
            client_idempotency_key,
        ),
        deleted_at: None,
        // A reversal row has no source; it is refused as every reversal is (`LD-50`).
        source: None,
    }
}

fn invert_original_amounts(original: &Transaction) -> (PositiveMoney, Option<PositiveMoney>) {
    match &original.destination_amount {
        Some(dest_amount) => (dest_amount.clone(), Some(original.amount.clone())),
        None => (original.amount.clone(), None),
    }
}

fn build_corrected_transaction(
    corrected_id: TransactionId,
    params: AmendTransactionParams<'_>,
    validated: ValidatedCorrected,
    occurred_at: DateTime<Utc>,
    created_at: DateTime<Utc>,
) -> (Transaction, DomainEvent) {
    let spec = RecordedSpec {
        family_id: params.original.family_id,
        recorded_by: params.actor.member_id(),
        kind: params.corrected_kind,
        amount: params.amount,
        destination_amount: params.destination_amount,
        source_account_id: validated.source_account_id,
        destination_account_id: validated.destination_account_id,
        category_id: validated.category_id,
        amendment_of_id: Some(params.original.id),
        tags: params.tags,
        description: params.description,
        occurred_at,
        created_at,
        idempotency_key: params.idempotency_key,
    };
    build_transaction_with_id(corrected_id, spec)
}

fn build_reversed_event(
    reversal: &Transaction,
    corrected: &Transaction,
    amendment_of_id: TransactionId,
    original_kind: TransactionKind,
) -> DomainEvent {
    DomainEvent::Ledger(LedgerEvent::TransactionReversed {
        family_id: reversal.family_id,
        reversal_transaction_id: reversal.id,
        corrected_transaction_id: corrected.id,
        amendment_of_id,
        original_kind,
        category_id: reversal.category_id,
        source_account_id: reversal.source_account_id,
        destination_account_id: reversal.destination_account_id,
        amount: reversal.amount.clone(),
        destination_amount: reversal.destination_amount.clone(),
        original_occurred_at: reversal.occurred_at,
        corrected_occurred_at: corrected.occurred_at,
        reversed_by: reversal.recorded_by,
        occurred_at: reversal.occurred_at,
    })
}

fn build_recorded_transaction(spec: RecordedSpec) -> (Transaction, Vec<DomainEvent>) {
    let (transaction, event) = build_transaction_with_id(TransactionId::now_v7(), spec);
    (transaction, vec![event])
}

fn build_transaction_with_id(id: TransactionId, spec: RecordedSpec) -> (Transaction, DomainEvent) {
    let occurred_at = normalize_timestamp(spec.occurred_at);
    let event = build_recorded_event(id, &spec, occurred_at);
    let transaction = Transaction {
        id,
        family_id: spec.family_id,
        recorded_by: spec.recorded_by,
        kind: spec.kind,
        amount: spec.amount,
        destination_amount: spec.destination_amount,
        source_account_id: spec.source_account_id,
        destination_account_id: spec.destination_account_id,
        category_id: spec.category_id,
        amendment_of_id: spec.amendment_of_id,
        tags: spec.tags,
        description: spec.description,
        occurred_at,
        created_at: normalize_timestamp(spec.created_at),
        idempotency_key: spec.idempotency_key,
        deleted_at: None,
        source: None,
    };
    (transaction, event)
}

fn build_recorded_event(
    transaction_id: TransactionId,
    spec: &RecordedSpec,
    occurred_at: DateTime<Utc>,
) -> DomainEvent {
    DomainEvent::Ledger(LedgerEvent::TransactionRecorded {
        family_id: spec.family_id,
        transaction_id,
        recorded_by: spec.recorded_by,
        kind: spec.kind,
        amount: spec.amount.clone(),
        destination_amount: spec.destination_amount.clone(),
        source_account_id: spec.source_account_id,
        destination_account_id: spec.destination_account_id,
        category_id: spec.category_id,
        amendment_of_id: spec.amendment_of_id,
        occurred_at,
    })
}

fn convert_leg_to_home(
    leg: &PositiveMoney,
    home_currency: &CurrencyCode,
    rates: &BTreeMap<CurrencyCode, Decimal>,
) -> Option<Decimal> {
    if leg.currency() == home_currency {
        return Some(leg.amount());
    }
    let rate = *rates.get(leg.currency())?;
    if rate <= Decimal::ZERO {
        return None;
    }
    leg.amount().checked_mul(rate)
}

fn normalize_timestamp(ts: DateTime<Utc>) -> DateTime<Utc> {
    ts.trunc_subsecs(TIMESTAMPTZ_SUBSEC_DIGITS)
}

// ─── Tests ────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use rust_decimal_macros::dec;
    use uuid::Variant;

    use super::*;

    fn currency(code: &str) -> CurrencyCode {
        CurrencyCode::try_new(code).unwrap()
    }

    fn positive(amount: Decimal, code: &str) -> PositiveMoney {
        PositiveMoney::new(amount, currency(code)).unwrap()
    }

    fn sample_transfer(
        amount: PositiveMoney,
        destination_amount: Option<PositiveMoney>,
    ) -> Transaction {
        let now = Utc.with_ymd_and_hms(2026, 11, 30, 12, 0, 0).unwrap();
        Transaction::reconstitute(TransactionParams {
            id: TransactionId::now_v7(),
            family_id: FamilyId::new_v4(),
            recorded_by: MemberId::new_v4(),
            kind: TransactionKind::Transfer,
            amount,
            destination_amount,
            source_account_id: Some(AccountId::new_v4()),
            destination_account_id: Some(AccountId::new_v4()),
            category_id: None,
            amendment_of_id: None,
            tags: Vec::new(),
            description: None,
            occurred_at: now,
            created_at: now,
            idempotency_key: Uuid::new_v4(),
            deleted_at: None,
            source: None,
        })
    }

    #[test]
    fn normalize_timestamp_truncates_nanoseconds_to_microseconds() {
        let ts = Utc.with_ymd_and_hms(2026, 11, 30, 12, 34, 56).unwrap()
            + chrono::Duration::nanoseconds(123_456_789);
        let expected = Utc.with_ymd_and_hms(2026, 11, 30, 12, 34, 56).unwrap()
            + chrono::Duration::microseconds(123_456);
        assert_eq!(normalize_timestamp(ts), expected);
    }

    #[test]
    fn derive_reversal_key_sets_rfc9562_v8_version_and_variant_bits() {
        let family_id = FamilyId::new_v4();
        let key = Uuid::new_v4();
        let derived = derive_reversal_idempotency_key(family_id, key);

        assert_eq!(derived.get_version_num(), 8);
        assert_eq!(derived.get_variant(), Variant::RFC4122);
        assert_ne!(derived, key);
    }

    #[test]
    fn build_recorded_transaction_normalizes_occurred_at_and_created_at_to_microseconds() {
        let base = Utc.with_ymd_and_hms(2026, 11, 30, 12, 34, 56).unwrap();
        let occurred_raw = base + chrono::Duration::nanoseconds(123_456_789);
        let created_raw = base + chrono::Duration::nanoseconds(987_654_321);
        let amount = positive(dec!(42.50), "USD");

        let (tx, events) = build_recorded_transaction(RecordedSpec {
            family_id: FamilyId::new_v4(),
            recorded_by: MemberId::new_v4(),
            kind: TransactionKind::Income,
            amount,
            destination_amount: None,
            source_account_id: None,
            destination_account_id: Some(AccountId::new_v4()),
            category_id: Some(CategoryId::new_v4()),
            amendment_of_id: None,
            tags: Vec::new(),
            description: None,
            occurred_at: occurred_raw,
            created_at: created_raw,
            idempotency_key: Uuid::new_v4(),
        });

        assert_eq!(
            tx.occurred_at(),
            base + chrono::Duration::microseconds(123_456)
        );
        assert_eq!(
            tx.created_at(),
            base + chrono::Duration::microseconds(987_654)
        );
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].occurred_at(), tx.occurred_at());
    }

    #[test]
    fn implied_rate_returns_none_for_single_currency_and_ratio_for_cross_currency() {
        let single = sample_transfer(positive(dec!(100.00), "USD"), None);
        assert_eq!(single.implied_rate(), None);

        let cross = sample_transfer(
            positive(dec!(1950.00), "MDL"),
            Some(positive(dec!(100.00), "EUR")),
        );
        assert_eq!(cross.implied_rate(), Some(dec!(100.00) / dec!(1950.00)));
    }

    #[test]
    fn fx_spread_computes_all_three_currency_topologies() {
        let mdl = currency("MDL");
        let rates = BTreeMap::from([
            (currency("EUR"), dec!(19.20)),
            (currency("USD"), dec!(17.50)),
        ]);

        // source == home (MDL -> EUR): 1950 - 100 * 19.20 = 30.00 MDL
        let src_home = sample_transfer(
            positive(dec!(1950.00), "MDL"),
            Some(positive(dec!(100.00), "EUR")),
        );
        assert_eq!(
            src_home.fx_spread(&mdl, &rates),
            Some(SignedMoney::new(dec!(30.00), mdl.clone()))
        );

        // dest == home (EUR -> MDL): 100 * 19.20 - 1900 = 20.00 MDL
        let dst_home = sample_transfer(
            positive(dec!(100.00), "EUR"),
            Some(positive(dec!(1900.00), "MDL")),
        );
        assert_eq!(
            dst_home.fx_spread(&mdl, &rates),
            Some(SignedMoney::new(dec!(20.00), mdl.clone()))
        );

        // neither == home (USD -> EUR): 100 * 17.50 - 85 * 19.20 = 1750 - 1632 = 118.00 MDL
        let neither_home = sample_transfer(
            positive(dec!(100.00), "USD"),
            Some(positive(dec!(85.00), "EUR")),
        );
        assert_eq!(
            neither_home.fx_spread(&mdl, &rates),
            Some(SignedMoney::new(dec!(118.00), mdl))
        );
    }

    #[test]
    fn fx_spread_returns_none_when_single_currency_missing_rate_or_non_positive_rate() {
        let mdl = currency("MDL");
        let empty = BTreeMap::new();

        let single = sample_transfer(positive(dec!(100.00), "MDL"), None);
        assert_eq!(single.fx_spread(&mdl, &empty), None);

        let cross = sample_transfer(
            positive(dec!(1950.00), "MDL"),
            Some(positive(dec!(100.00), "EUR")),
        );
        assert_eq!(cross.fx_spread(&mdl, &empty), None);

        let zero_rate = BTreeMap::from([(currency("EUR"), dec!(0))]);
        assert_eq!(cross.fx_spread(&mdl, &zero_rate), None);

        let negative_rate = BTreeMap::from([(currency("EUR"), dec!(-19.20))]);
        assert_eq!(cross.fx_spread(&mdl, &negative_rate), None);
    }

    #[test]
    fn mint_ordered_transaction_ids_is_strictly_ascending_uuid_v7() {
        for _ in 0..64 {
            let (reversal_id, corrected_id) = mint_ordered_transaction_ids();
            assert_eq!(reversal_id.as_uuid().get_version_num(), 7);
            assert_eq!(corrected_id.as_uuid().get_version_num(), 7);
            assert!(reversal_id < corrected_id);
        }
    }

    #[test]
    fn verify_amendment_replay_checks_target_deleted_kind_and_payload() {
        let original_id = TransactionId::now_v7();
        let other_original_id = TransactionId::now_v7();
        let account_id = AccountId::new_v4();
        let category_id = CategoryId::new_v4();
        let key = Uuid::new_v4();
        let now = Utc.with_ymd_and_hms(2026, 12, 1, 10, 0, 0).unwrap();
        let amount = positive(dec!(65.00), "USD");
        let recorded_by = MemberId::new_v4();

        let payload = TransactionIdempotencyPayload {
            recorded_by,
            kind: TransactionKind::Expense,
            amount: amount.clone(),
            destination_amount: None,
            source_account_id: Some(account_id),
            destination_account_id: None,
            category_id: Some(category_id),
            tags: Vec::new(),
            description: None,
            occurred_at: now + chrono::Duration::nanoseconds(789),
        };

        let corrected = Transaction::reconstitute(TransactionParams {
            id: TransactionId::now_v7(),
            family_id: FamilyId::new_v4(),
            recorded_by,
            kind: TransactionKind::Expense,
            amount,
            destination_amount: None,
            source_account_id: Some(account_id),
            destination_account_id: None,
            category_id: Some(category_id),
            amendment_of_id: Some(original_id),
            tags: Vec::new(),
            description: None,
            occurred_at: now,
            created_at: now,
            idempotency_key: key,
            deleted_at: None,
            source: None,
        });

        assert!(
            corrected
                .verify_amendment_replay(original_id, &payload)
                .is_ok()
        );
        assert_eq!(
            corrected.verify_amendment_replay(other_original_id, &payload),
            Err(DomainError::IdempotencyConflict {
                idempotency_key: key
            })
        );

        let mut modified = payload.clone();
        modified.amount = positive(dec!(70.00), "USD");
        assert_eq!(
            corrected.verify_amendment_replay(original_id, &modified),
            Err(DomainError::IdempotencyConflict {
                idempotency_key: key
            })
        );

        let mut deleted = corrected.clone();
        deleted.deleted_at = Some(now);
        assert_eq!(
            deleted.verify_amendment_replay(original_id, &payload),
            Err(DomainError::IdempotencyConflict {
                idempotency_key: key
            })
        );
    }

    #[test]
    fn verify_idempotent_replay_allows_changed_description_only_for_loan_payments_and_sourced_rows()
    {
        let now = Utc.with_ymd_and_hms(2026, 12, 1, 12, 0, 0).unwrap();
        let account_id = AccountId::new_v4();
        let recorded_by = MemberId::new_v4();
        let key = Uuid::new_v4();
        let amount = positive(dec!(250.00), "EUR");
        let desc = |s: &str| Some(TransactionDescription::try_new(s).unwrap());

        let loan_tx = Transaction::reconstitute(TransactionParams {
            id: TransactionId::now_v7(),
            family_id: FamilyId::new_v4(),
            recorded_by,
            kind: TransactionKind::LoanPayment,
            amount: amount.clone(),
            destination_amount: None,
            source_account_id: Some(account_id),
            destination_account_id: None,
            category_id: None,
            amendment_of_id: None,
            tags: Vec::new(),
            description: desc("Car Loan"),
            occurred_at: now,
            created_at: now,
            idempotency_key: key,
            deleted_at: None,
            source: None,
        });
        let mut renamed_payload = TransactionIdempotencyPayload {
            recorded_by,
            kind: TransactionKind::LoanPayment,
            amount: amount.clone(),
            destination_amount: None,
            source_account_id: Some(account_id),
            destination_account_id: None,
            category_id: None,
            tags: Vec::new(),
            description: desc("Toyota Corolla"),
            occurred_at: now,
        };
        assert_eq!(loan_tx.verify_idempotent_replay(&renamed_payload), Ok(()));

        renamed_payload.amount = positive(dec!(260.00), "EUR");
        assert_eq!(
            loan_tx.verify_idempotent_replay(&renamed_payload),
            Err(DomainError::IdempotencyConflict {
                idempotency_key: key
            })
        );

        let expense_tx = Transaction::reconstitute(TransactionParams {
            id: TransactionId::now_v7(),
            family_id: FamilyId::new_v4(),
            recorded_by,
            kind: TransactionKind::Expense,
            amount: amount.clone(),
            destination_amount: None,
            source_account_id: Some(account_id),
            destination_account_id: None,
            category_id: Some(CategoryId::new_v4()),
            amendment_of_id: None,
            tags: Vec::new(),
            description: desc("Coffee"),
            occurred_at: now,
            created_at: now,
            idempotency_key: key,
            deleted_at: None,
            source: None,
        });
        let changed_expense = TransactionIdempotencyPayload {
            recorded_by,
            kind: TransactionKind::Expense,
            amount,
            destination_amount: None,
            source_account_id: Some(account_id),
            destination_account_id: None,
            category_id: expense_tx.category_id(),
            tags: Vec::new(),
            description: desc("Tea"),
            occurred_at: now,
        };
        assert_eq!(
            expense_tx.verify_idempotent_replay(&changed_expense),
            Err(DomainError::IdempotencyConflict {
                idempotency_key: key
            })
        );

        // A recurring row replayed by the sweep after the item was renamed.
        let sourced_tx = Transaction::reconstitute(TransactionParams {
            id: TransactionId::now_v7(),
            family_id: expense_tx.family_id(),
            recorded_by,
            kind: TransactionKind::Expense,
            amount: expense_tx.amount().clone(),
            destination_amount: None,
            source_account_id: Some(account_id),
            destination_account_id: None,
            category_id: expense_tx.category_id(),
            amendment_of_id: None,
            tags: Vec::new(),
            description: desc("Rent"),
            occurred_at: now,
            created_at: now,
            idempotency_key: key,
            deleted_at: None,
            source: Some(TransactionSource::RecurringRecord(
                RecurringPaymentRecordId::now_v7(),
            )),
        });
        assert_eq!(
            sourced_tx.verify_idempotent_replay(&changed_expense),
            Ok(())
        );
        let mut changed_amount = changed_expense;
        changed_amount.amount = positive(dec!(260.00), "EUR");
        assert_eq!(
            sourced_tx.verify_idempotent_replay(&changed_amount),
            Err(DomainError::IdempotencyConflict {
                idempotency_key: key
            })
        );
    }
}
