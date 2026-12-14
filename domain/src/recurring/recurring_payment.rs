//! `RecurringPayment` aggregate root: a bill, subscription, rent or insurance with a schedule
//! (`RC-01..30`, ADR-0010).
//!
//! # Invariants
//! - Create, update, delete, record and reverse need `ManageRecurring`; record and reverse also
//!   need ledger rights on the payment account (`RC-32`).
//! - The currency is fixed at creation; the payment account must be in it (`RC-04`, `RC-10`).
//! - The category must be an active expense category visible to the family (`RC-05`).
//! - Account, category and linked loan are validated only when they change (`RC-12`, `RC-20`).
//! - `next_due_date` is computed, never an input: from today on create, schedule change and
//!   reactivation; advanced one period by each record; restored by a reversal (`RC-07`, `RC-11`,
//!   `RC-22`, `RC-28`).
//! - Only the latest non-reversed record can be reversed (`RC-28`, `RC-29`).
//! - The aggregate never reads the clock: every lifecycle method takes `now`.

use chrono::{DateTime, NaiveDate, TimeDelta, Utc};
use uuid::Uuid;

use super::{
    errors::RecurringError,
    events::RecurringEvent,
    ports::{LinkedLoanStatus, LinkedLoanView},
    record::{RecurringPaymentRecord, RecurringPaymentRecordParams},
    schedule::{Schedule, advance_due_date, first_due_date_on_or_after, monthly_share_of},
    value_objects::{RecurringKind, RecurringName, RecurringNotes},
};
use crate::{
    errors::DomainError,
    events::DomainEvent,
    ledger::{AccountAccess, Category, CategoryKind, authorize_account_recording},
    shared_kernel::{
        authz::{FamilyActor, FamilyMemberCapability},
        currency_code::CurrencyCode,
        ids::{
            AccountId, CategoryId, FamilyId, LoanId, RecurringPaymentId, RecurringPaymentRecordId,
        },
        money::{NonNegativeMoney, PositiveMoney, SignedMoney},
    },
};

/// The editable fields of an item, as sent by `POST` / `PUT /recurring` (unvalidated text and
/// amount, so the aggregate reports `RC-02` / `RC-03` errors itself).
#[derive(Debug, Clone)]
pub struct RecurringPaymentInput {
    pub name: String,
    pub kind: RecurringKind,
    /// Any sign; must be positive (`RC-03`).
    pub amount: SignedMoney,
    pub is_variable_amount: bool,
    pub schedule: Schedule,
    pub payment_account_id: AccountId,
    pub category_id: CategoryId,
    pub linked_loan_id: Option<LoanId>,
    pub notes: Option<String>,
}

/// `PUT /recurring/{id}`: the full editable state plus `is_active`.
#[derive(Debug, Clone)]
pub struct UpdateRecurringPaymentInput {
    pub fields: RecurringPaymentInput,
    pub is_active: bool,
}

/// What the repository looked up for the ids in the input. `None` = no such id in the family.
#[derive(Debug, Clone, Copy, Default)]
pub struct RecurringRefs<'a> {
    pub account: Option<&'a AccountAccess>,
    pub category: Option<&'a Category>,
    /// Read through `LoanLinkReader` when `linked_loan_id` is set.
    pub linked_loan: Option<&'a LinkedLoanView>,
}

/// `POST /recurring/{id}/records` input.
#[derive(Debug, Clone)]
pub struct RecordPaymentInput {
    /// Any sign; must be positive and in the item's currency (`RC-23`).
    pub actual_amount: SignedMoney,
    pub paid_date: NaiveDate,
    pub idempotency_key: Uuid,
}

/// Persisted state of an item, for [`RecurringPayment::reconstitute`].
#[derive(Debug, Clone)]
pub struct RecurringPaymentParams {
    pub id: RecurringPaymentId,
    pub family_id: FamilyId,
    pub name: RecurringName,
    pub kind: RecurringKind,
    pub amount: PositiveMoney,
    pub is_variable_amount: bool,
    pub schedule: Schedule,
    pub payment_account_id: AccountId,
    pub category_id: CategoryId,
    pub linked_loan_id: Option<LoanId>,
    pub next_due_date: Option<NaiveDate>,
    pub is_active: bool,
    pub notes: Option<RecurringNotes>,
    pub created_at: DateTime<Utc>,
    pub deleted_at: Option<DateTime<Utc>>,
}

/// A recurring bill, subscription, rent or insurance of a family.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecurringPayment {
    id: RecurringPaymentId,
    family_id: FamilyId,
    name: RecurringName,
    kind: RecurringKind,
    amount: PositiveMoney,
    is_variable_amount: bool,
    schedule: Schedule,
    payment_account_id: AccountId,
    category_id: CategoryId,
    linked_loan_id: Option<LoanId>,
    next_due_date: Option<NaiveDate>,
    is_active: bool,
    notes: Option<RecurringNotes>,
    created_at: DateTime<Utc>,
    deleted_at: Option<DateTime<Utc>>,
}

/// Validated editable fields, shared by register and update.
struct ValidatedFields {
    name: RecurringName,
    notes: Option<RecurringNotes>,
    amount: PositiveMoney,
}

impl RecurringPayment {
    /// Rebuilds a stored item.
    #[must_use]
    pub fn reconstitute(params: RecurringPaymentParams) -> Self {
        Self {
            id: params.id,
            family_id: params.family_id,
            name: params.name,
            kind: params.kind,
            amount: params.amount,
            is_variable_amount: params.is_variable_amount,
            schedule: params.schedule,
            payment_account_id: params.payment_account_id,
            category_id: params.category_id,
            linked_loan_id: params.linked_loan_id,
            next_due_date: params.next_due_date,
            is_active: params.is_active,
            notes: params.notes,
            created_at: params.created_at,
            deleted_at: params.deleted_at,
        }
    }

    /// Registers a new active item; `next_due_date` is the first due date from today (`RC-01..07`,
    /// `RC-17..19`). Emits no event.
    pub fn register_at(
        family_id: FamilyId,
        actor: FamilyActor,
        input: RecurringPaymentInput,
        refs: RecurringRefs<'_>,
        now: DateTime<Utc>,
    ) -> Result<(Self, Vec<DomainEvent>), DomainError> {
        actor.require(FamilyMemberCapability::ManageRecurring)?;
        let fields = validate_fields(&input)?;
        validate_account(
            input.payment_account_id,
            refs.account,
            fields.amount.currency(),
        )?;
        validate_category(family_id, input.category_id, refs.category)?;
        validate_link(
            family_id,
            &input,
            refs.linked_loan,
            fields.amount.currency(),
        )?;
        let item = Self {
            id: RecurringPaymentId::new_v4(),
            family_id,
            name: fields.name,
            kind: input.kind,
            amount: fields.amount,
            is_variable_amount: input.is_variable_amount,
            schedule: input.schedule,
            payment_account_id: input.payment_account_id,
            category_id: input.category_id,
            linked_loan_id: input.linked_loan_id,
            next_due_date: first_due_date_on_or_after(&input.schedule, now.date_naive()),
            is_active: true,
            notes: fields.notes,
            created_at: now,
            deleted_at: None,
        };
        Ok((item, Vec::new()))
    }

    /// Replaces the editable state (`RC-10..12`, `RC-20`). The currency is fixed; references are
    /// checked only when they change; a schedule change or a reactivation recomputes
    /// `next_due_date` from today. Emits no event.
    pub fn update_at(
        &mut self,
        actor: FamilyActor,
        input: UpdateRecurringPaymentInput,
        refs: RecurringRefs<'_>,
        now: DateTime<Utc>,
    ) -> Result<Vec<DomainEvent>, DomainError> {
        actor.require(FamilyMemberCapability::ManageRecurring)?;
        self.ensure_not_deleted()?;
        let fields = validate_fields(&input.fields)?;
        ensure_same_currency(self.amount.currency(), fields.amount.currency())?;
        let changes = &input.fields;
        if changes.payment_account_id != self.payment_account_id {
            validate_account(
                changes.payment_account_id,
                refs.account,
                self.amount.currency(),
            )?;
        }
        if changes.category_id != self.category_id {
            validate_category(self.family_id, changes.category_id, refs.category)?;
        }
        validate_link_kind(changes.kind, changes.linked_loan_id)?;
        if changes.linked_loan_id.is_some() && changes.linked_loan_id != self.linked_loan_id {
            validate_link(
                self.family_id,
                changes,
                refs.linked_loan,
                self.amount.currency(),
            )?;
        }

        let recompute_due =
            changes.schedule != self.schedule || (input.is_active && !self.is_active);
        self.name = fields.name;
        self.notes = fields.notes;
        self.amount = fields.amount;
        self.kind = changes.kind;
        self.is_variable_amount = changes.is_variable_amount;
        self.schedule = changes.schedule;
        self.payment_account_id = changes.payment_account_id;
        self.category_id = changes.category_id;
        self.linked_loan_id = changes.linked_loan_id;
        self.is_active = input.is_active;
        if recompute_due {
            self.next_due_date = first_due_date_on_or_after(&self.schedule, now.date_naive());
        }
        Ok(Vec::new())
    }

    /// Soft-deletes the item; its records are kept (`RC-13`). Emits no event.
    pub fn soft_delete_at(
        &mut self,
        actor: FamilyActor,
        now: DateTime<Utc>,
    ) -> Result<Vec<DomainEvent>, DomainError> {
        actor.require(FamilyMemberCapability::ManageRecurring)?;
        self.ensure_not_deleted()?;
        self.deleted_at = Some(now);
        Ok(Vec::new())
    }

    /// Records one payment: a record for one period, `next_due_date` advanced one period from
    /// the stored due date, and `RecurringPaymentRecorded` (`RC-22..26`).
    ///
    /// `account` is the item's payment account and `category` its category, both loaded with
    /// soft-deleted rows included. Check order: rights → item → `is_active` → account →
    /// category → `paid_date` → amount.
    pub fn record_payment_at(
        &mut self,
        actor: FamilyActor,
        account: &AccountAccess,
        category: &Category,
        input: RecordPaymentInput,
        now: DateTime<Utc>,
    ) -> Result<(RecurringPaymentRecord, Vec<DomainEvent>), DomainError> {
        actor.require(FamilyMemberCapability::ManageRecurring)?;
        ensure_reference(
            account.account_id == self.payment_account_id,
            "payment account",
        )?;
        ensure_reference(category.id() == self.category_id, "category")?;
        authorize_account_recording(actor, account)?;
        self.ensure_not_deleted()?;
        if !self.is_active {
            return Err(RecurringError::RecurringPaymentInactive {
                recurring_payment_id: self.id,
            }
            .into());
        }
        ensure_account_not_deleted(account)?;
        ensure_category_not_deleted(category)?;
        self.validate_paid_date(input.paid_date, now)?;
        let actual_amount = positive_amount(&input.actual_amount)?;
        ensure_same_currency(self.amount.currency(), actual_amount.currency())?;

        let prev_next_due_date = self.next_due_date;
        self.next_due_date =
            prev_next_due_date.and_then(|due| advance_due_date(&self.schedule, due));
        let record = RecurringPaymentRecord::reconstitute(RecurringPaymentRecordParams {
            id: RecurringPaymentRecordId::now_v7(),
            recurring_payment_id: self.id,
            family_id: self.family_id,
            actual_amount,
            paid_date: input.paid_date,
            payment_account_id: self.payment_account_id,
            category_id: self.category_id,
            recorded_by: actor.member_id(),
            prev_next_due_date,
            linked_transaction_id: None,
            idempotency_key: input.idempotency_key,
            created_at: now,
            reversed_at: None,
            reversed_by: None,
            reversal_transaction_id: None,
            ledger_attempts: 0,
            ledger_failed_at: None,
        });
        let event = RecurringEvent::RecurringPaymentRecorded {
            family_id: self.family_id,
            recurring_payment_id: self.id,
            recurring_payment_name: self.name.clone(),
            record_id: record.id(),
            payment_account_id: record.payment_account_id(),
            category_id: record.category_id(),
            actual_amount: record.actual_amount().clone(),
            paid_date: record.paid_date(),
            recorded_by: record.recorded_by(),
            occurred_at: now,
        };
        Ok((record, vec![event.into()]))
    }

    /// Reverses the latest non-reversed record and restores `next_due_date` from it (`RC-28..30`).
    ///
    /// `latest_non_reversed_id` is the item's latest non-reversed record, loaded in the same
    /// transaction; `account` is the record's payment account (soft-deleted included).
    pub fn reverse_latest_record_at(
        &mut self,
        actor: FamilyActor,
        latest_non_reversed_id: Option<RecurringPaymentRecordId>,
        record: &mut RecurringPaymentRecord,
        account: &AccountAccess,
        now: DateTime<Utc>,
    ) -> Result<Vec<DomainEvent>, DomainError> {
        actor.require(FamilyMemberCapability::ManageRecurring)?;
        ensure_reference(
            account.account_id == record.payment_account_id(),
            "payment account",
        )?;
        authorize_account_recording(actor, account)?;
        self.ensure_not_deleted()?;
        if record.recurring_payment_id() != self.id || record.family_id() != self.family_id {
            return Err(RecurringError::RecurringPaymentNotFound {
                recurring_payment_id: self.id,
            }
            .into());
        }
        if record.is_reversed() || latest_non_reversed_id != Some(record.id()) {
            return Err(RecurringError::RecordNotReversible {
                record_id: record.id(),
            }
            .into());
        }
        self.next_due_date = record.prev_next_due_date();
        record.mark_reversed(now, actor.member_id());
        let event = RecurringEvent::RecurringPaymentRecordReversed {
            family_id: self.family_id,
            recurring_payment_id: self.id,
            record_id: record.id(),
            reversed_by: actor.member_id(),
            occurred_at: now,
        };
        Ok(vec![event.into()])
    }

    /// `Err(RecurringPaymentDeleted)` once the item is soft-deleted: deleted is "not found" on
    /// every route (`RC-13`, `RC-14`).
    pub fn ensure_not_deleted(&self) -> Result<(), DomainError> {
        if self.deleted_at.is_some() {
            return Err(RecurringError::RecurringPaymentDeleted {
                recurring_payment_id: self.id,
            }
            .into());
        }
        Ok(())
    }

    /// Monthly share of this item (`RC-09`), independent of `is_active`.
    pub fn monthly_share(&self) -> Result<NonNegativeMoney, DomainError> {
        monthly_share_of(&self.amount, self.schedule.frequency())
    }

    /// `created_at.date() <= paid_date <= tomorrow` (UTC) (`RC-24`).
    fn validate_paid_date(
        &self,
        paid_date: NaiveDate,
        now: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        let earliest = self.created_at.date_naive();
        let latest = (now + TimeDelta::days(1)).date_naive();
        if paid_date < earliest || paid_date > latest {
            return Err(RecurringError::InvalidPaymentDate {
                paid_date,
                earliest,
                latest,
            }
            .into());
        }
        Ok(())
    }

    #[must_use]
    pub const fn id(&self) -> RecurringPaymentId {
        self.id
    }

    #[must_use]
    pub const fn family_id(&self) -> FamilyId {
        self.family_id
    }

    #[must_use]
    pub const fn name(&self) -> &RecurringName {
        &self.name
    }

    #[must_use]
    pub const fn kind(&self) -> RecurringKind {
        self.kind
    }

    #[must_use]
    pub const fn amount(&self) -> &PositiveMoney {
        &self.amount
    }

    #[must_use]
    pub const fn currency(&self) -> &CurrencyCode {
        self.amount.currency()
    }

    #[must_use]
    pub const fn is_variable_amount(&self) -> bool {
        self.is_variable_amount
    }

    #[must_use]
    pub const fn schedule(&self) -> &Schedule {
        &self.schedule
    }

    #[must_use]
    pub const fn payment_account_id(&self) -> AccountId {
        self.payment_account_id
    }

    #[must_use]
    pub const fn category_id(&self) -> CategoryId {
        self.category_id
    }

    #[must_use]
    pub const fn linked_loan_id(&self) -> Option<LoanId> {
        self.linked_loan_id
    }

    #[must_use]
    pub const fn next_due_date(&self) -> Option<NaiveDate> {
        self.next_due_date
    }

    #[must_use]
    pub const fn is_active(&self) -> bool {
        self.is_active
    }

    #[must_use]
    pub const fn notes(&self) -> Option<&RecurringNotes> {
        self.notes.as_ref()
    }

    #[must_use]
    pub const fn created_at(&self) -> DateTime<Utc> {
        self.created_at
    }

    #[must_use]
    pub const fn deleted_at(&self) -> Option<DateTime<Utc>> {
        self.deleted_at
    }

    #[must_use]
    pub const fn is_deleted(&self) -> bool {
        self.deleted_at.is_some()
    }
}

fn validate_fields(input: &RecurringPaymentInput) -> Result<ValidatedFields, DomainError> {
    let name = RecurringName::try_new(input.name.clone())?;
    let notes = RecurringNotes::parse_optional(input.notes.clone())?;
    let amount = positive_amount(&input.amount)?;
    Ok(ValidatedFields {
        name,
        notes,
        amount,
    })
}

fn positive_amount(amount: &SignedMoney) -> Result<PositiveMoney, DomainError> {
    PositiveMoney::new(amount.amount(), amount.currency().clone())
}

/// `RC-04`: the account exists in the family, is not deleted, and is in the item's currency.
fn validate_account(
    account_id: AccountId,
    account: Option<&AccountAccess>,
    currency: &CurrencyCode,
) -> Result<(), DomainError> {
    let Some(account) = account.filter(|account| account.account_id == account_id) else {
        return Err(DomainError::AccountNotFound { account_id });
    };
    ensure_account_not_deleted(account)?;
    ensure_same_currency(currency, &account.currency)
}

/// `RC-05`: a system or own-family expense category that is not deleted.
fn validate_category(
    family_id: FamilyId,
    category_id: CategoryId,
    category: Option<&Category>,
) -> Result<(), DomainError> {
    let visible = category.filter(|category| {
        category.id() == category_id && category.family_id().is_none_or(|owner| owner == family_id)
    });
    let Some(category) = visible else {
        return Err(DomainError::CategoryNotFound { category_id });
    };
    ensure_category_not_deleted(category)?;
    if category.kind() != CategoryKind::Expense {
        return Err(DomainError::CategoryKindMismatch {
            expected: CategoryKind::Expense.as_str().to_owned(),
            actual: category.kind().as_str().to_owned(),
        });
    }
    Ok(())
}

/// `RC-17`: only an insurance item can carry a loan link; checked before the loan itself.
fn validate_link_kind(
    kind: RecurringKind,
    linked_loan_id: Option<LoanId>,
) -> Result<(), DomainError> {
    if linked_loan_id.is_some() && kind != RecurringKind::Insurance {
        return Err(RecurringError::InsuranceLinkNotAllowed { kind }.into());
    }
    Ok(())
}

/// `RC-17..19`: the linked loan is the family's, not deleted, not paid off, same currency.
fn validate_link(
    family_id: FamilyId,
    input: &RecurringPaymentInput,
    loan: Option<&LinkedLoanView>,
    currency: &CurrencyCode,
) -> Result<(), DomainError> {
    validate_link_kind(input.kind, input.linked_loan_id)?;
    let Some(loan_id) = input.linked_loan_id else {
        return Ok(());
    };
    let Some(loan) = loan.filter(|loan| loan.loan_id == loan_id && loan.family_id == family_id)
    else {
        return Err(RecurringError::LinkedLoanNotFound { loan_id }.into());
    };
    if loan.is_deleted {
        return Err(RecurringError::LinkedLoanDeleted { loan_id }.into());
    }
    if loan.status == LinkedLoanStatus::PaidOff {
        return Err(RecurringError::LinkedLoanNotActive {
            loan_id,
            status: loan.status,
        }
        .into());
    }
    if &loan.currency != currency {
        return Err(RecurringError::LinkedLoanCurrencyMismatch {
            loan_id,
            expected: loan.currency.clone(),
            actual: currency.clone(),
        }
        .into());
    }
    Ok(())
}

fn ensure_account_not_deleted(account: &AccountAccess) -> Result<(), DomainError> {
    if account.is_deleted {
        return Err(DomainError::AccountDeleted {
            account_id: account.account_id,
        });
    }
    Ok(())
}

fn ensure_category_not_deleted(category: &Category) -> Result<(), DomainError> {
    if category.is_deleted() {
        return Err(DomainError::CategoryDeleted {
            category_id: category.id(),
        });
    }
    Ok(())
}

fn ensure_same_currency(expected: &CurrencyCode, actual: &CurrencyCode) -> Result<(), DomainError> {
    if expected != actual {
        return Err(DomainError::CurrencyMismatch {
            expected: expected.clone(),
            actual: actual.clone(),
        });
    }
    Ok(())
}

/// The caller passed the wrong row: a programming error, never a client error.
fn ensure_reference(matches: bool, what: &str) -> Result<(), DomainError> {
    if matches {
        Ok(())
    } else {
        Err(DomainError::InvariantViolation {
            message: format!("record_payment_at / reverse called with the wrong {what}"),
        })
    }
}
