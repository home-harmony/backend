//! `Loan` aggregate root — manages registered family loans and lifecycle state (`ADR-0008`).
//!
//! # Invariants enforced:
//! - Creating, updating, or soft-deleting a loan requires `FamilyMemberCapability::ManageLoans`.
//! - `loan_kind` must be visible to `family_id` (`LoanKindNotFound` if foreign) and active
//!   (`LoanKindDeleted` if soft-deleted).
//! - `principal`, `current_balance`, and `monthly_payment` share one ISO currency.
//! - At registration, `current_balance` must be strictly positive (`PositiveMoney > 0`);
//!   `current_balance > principal` is allowed (e.g. capitalized interest or penalties).
//! - `payment_due_day` (`1..=31`, the bank contract day) is an optional input on register/update
//!   validated against `next_payment_date` (`LN-49`); when omitted it is derived from
//!   `next_payment_date.day()` (on update only if the date changed). Each instalment advances one
//!   month to `min(payment_due_day, last_day_of(month))` (`31 Jan -> 28 Feb -> 31 Mar`, `LN-18`).
//! - `principal`, `currency`, and `opened_date` are immutable after registration; `update_at` emits `0` events.
//! - Manual status changes via `update_at` allow `Active <-> Paused` and `PaidOff -> PaidOff`
//!   (`PaidOff` is entered via payment payoff and left via reversal, `LN-08`).
//! - The loan kind is validated only when `loan_kind_id` changes (`LN-05`, `IMP-16`).
//! - `paid_date` must lie in `max(opened_date, latest non-reversed paid_date) ..= today + 1` (`LN-50`).
//! - Soft-deleted loans reject updates, repeated soft-deletes, and new payments (`LoanDeleted`).
//! - The aggregate never reads the clock: every lifecycle method takes `now` (`IMP-14`).
//!
//! # Credit-card linking (ADR-0014 revision 2026-12-10, `LN-22..27`, `LN-57`)
//! - Only a loan of the system `credit_card` kind can be linked, to an active `CreditCard`
//!   account in the loan's currency; linking and unlinking emit no event.
//! - A linked loan's balance is derived: `max(0, −card balance)` ([`Loan::apply_linked_card_balance`]).
//!   The stored balance is not changed while linked; unlink freezes the derived value.
//! - While linked the kind is locked and `current_balance` is never an input.
//! - Linked payments have `interest_portion = 0`, go into the card, never pay the loan off, and
//!   cannot be reversed after unlink.

use chrono::{DateTime, Datelike, NaiveDate, TimeDelta, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use super::{
    errors::DebtError,
    events::DebtEvent,
    loan_kind::LoanKind,
    loan_payment::{
        LoanPayment, LoanPaymentParams, PaymentPurpose, RecordLoanPaymentParams,
        SuggestedPaymentSplit,
    },
    value_objects::{AnnualInterestRate, LenderName, LoanName, LoanStatus},
};
use crate::{
    accounts::AccountKind,
    errors::DomainError,
    events::DomainEvent,
    ledger::{AccountAccess, authorize_account_recording},
    shared_kernel::{
        authz::{FamilyActor, FamilyMemberCapability},
        currency_code::CurrencyCode,
        ids::{AccountId, FamilyId, LoanId, LoanKindId, LoanPaymentId},
        money::{NonNegativeMoney, PositiveMoney, SignedMoney},
    },
};

/// Code of the only loan kind that can be linked to a card account (system kind, `LN-22`).
pub const LINKABLE_LOAN_KIND_CODE: &str = "credit_card";

/// Where a loan's `current_balance` comes from (`LoanResponse.balance_source`, ADR-0014).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BalanceSource {
    /// Stored and changed by payments and reversals.
    Manual,
    /// Derived from the linked card's ledger balance at read time (`LN-25`).
    LinkedAccount,
}

impl BalanceSource {
    /// Wire value: `"manual"` or `"linked_account"`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::LinkedAccount => "linked_account",
        }
    }
}

/// The linked card as seen by a payment on a linked loan (`LN-26`): its access facts and its
/// ledger-derived balance before the payment (negative = debt).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkedCard {
    pub access: AccountAccess,
    pub balance: SignedMoney,
}

/// Parameters for registering a new [`Loan`].
#[derive(Debug, Clone)]
pub struct RegisterLoanParams {
    pub family_id: FamilyId,
    pub actor: FamilyActor,
    pub name: LoanName,
    pub lender: Option<LenderName>,
    pub principal: PositiveMoney,
    /// Required by [`Loan::register_at`]; must be `None` for [`Loan::register_linked_at`]
    /// (`LN-57`: the balance of a linked loan is derived).
    pub current_balance: Option<PositiveMoney>,
    pub annual_interest_rate: AnnualInterestRate,
    pub monthly_payment: PositiveMoney,
    pub next_payment_date: NaiveDate,
    /// Bank contract due day (`1..=31`); `None` derives it from `next_payment_date` (`LN-49`).
    pub payment_due_day: Option<u8>,
    pub opened_date: NaiveDate,
    pub expected_payoff_date: Option<NaiveDate>,
}

/// Parameters for updating mutable fields on a [`Loan`] (`LN-07`, `LN-49`).
#[derive(Debug, Clone)]
pub struct UpdateLoanParams {
    pub actor: FamilyActor,
    pub name: LoanName,
    pub lender: Option<LenderName>,
    pub annual_interest_rate: AnnualInterestRate,
    pub monthly_payment: PositiveMoney,
    pub next_payment_date: NaiveDate,
    /// `None` keeps the stored due day when `next_payment_date` is unchanged, otherwise derives
    /// it from the new date (`LN-49`).
    pub payment_due_day: Option<u8>,
    pub expected_payoff_date: Option<NaiveDate>,
    pub status: LoanStatus,
    /// Never accepted while the loan is linked (`LN-24` (b)). Manual balance changes use a
    /// separate operation, so an unlinked loan rejects it too (the HTTP layer answers `400`).
    pub current_balance: Option<PositiveMoney>,
}

/// Parameters for reconstituting a persisted [`Loan`] aggregate.
#[derive(Debug, Clone)]
pub struct LoanParams {
    pub id: LoanId,
    pub family_id: FamilyId,
    pub name: LoanName,
    pub lender: Option<LenderName>,
    pub loan_kind_id: LoanKindId,
    pub linked_account_id: Option<AccountId>,
    pub principal: PositiveMoney,
    pub current_balance: NonNegativeMoney,
    pub annual_interest_rate: AnnualInterestRate,
    pub monthly_payment: PositiveMoney,
    pub next_payment_date: NaiveDate,
    pub payment_due_day: u8,
    pub opened_date: NaiveDate,
    pub expected_payoff_date: Option<NaiveDate>,
    pub status: LoanStatus,
    pub created_at: DateTime<Utc>,
    pub deleted_at: Option<DateTime<Utc>>,
}

/// Registered family liability aggregate root (`debt_loans`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Loan {
    /// UUID v4 primary key — avoids write hotspots on Aurora DSQL.
    id: LoanId,
    family_id: FamilyId,
    name: LoanName,
    lender: Option<LenderName>,
    loan_kind_id: LoanKindId,
    /// The credit card this loan is linked to (ADR-0014); `None` for a manual loan.
    linked_account_id: Option<AccountId>,
    principal: PositiveMoney,
    /// Stored balance; for a linked loan it holds the derived value only after
    /// [`Loan::apply_linked_card_balance`] (never persisted while linked).
    current_balance: NonNegativeMoney,
    annual_interest_rate: AnnualInterestRate,
    monthly_payment: PositiveMoney,
    next_payment_date: NaiveDate,
    payment_due_day: u8,
    opened_date: NaiveDate,
    expected_payoff_date: Option<NaiveDate>,
    status: LoanStatus,
    created_at: DateTime<Utc>,
    /// Soft-delete timestamp. `None` means the loan is active.
    deleted_at: Option<DateTime<Utc>>,
}

/// Schedule state captured before a payment so a reversal restores it exactly (`LN-28`).
#[derive(Debug, Clone, Copy)]
struct ScheduleSnapshot {
    next_payment_date: NaiveDate,
    payment_due_day: u8,
}

impl Loan {
    /// Reconstitutes a [`Loan`] aggregate from persisted storage.
    #[must_use]
    pub fn reconstitute(params: LoanParams) -> Self {
        Self {
            id: params.id,
            family_id: params.family_id,
            name: params.name,
            lender: params.lender,
            loan_kind_id: params.loan_kind_id,
            linked_account_id: params.linked_account_id,
            principal: params.principal,
            current_balance: params.current_balance,
            annual_interest_rate: params.annual_interest_rate,
            monthly_payment: params.monthly_payment,
            next_payment_date: params.next_payment_date,
            payment_due_day: params.payment_due_day,
            opened_date: params.opened_date,
            expected_payoff_date: params.expected_payoff_date,
            status: params.status,
            created_at: params.created_at,
            deleted_at: params.deleted_at,
        }
    }

    /// Registers a new [`Loan`] at an explicit timestamp `now`, emitting [`DebtEvent::LoanRegistered`].
    pub fn register_at(
        params: RegisterLoanParams,
        loan_kind: &LoanKind,
        now: DateTime<Utc>,
    ) -> Result<(Self, Vec<DomainEvent>), DomainError> {
        params.actor.require(FamilyMemberCapability::ManageLoans)?;
        validate_loan_kind(params.family_id, loan_kind)?;
        let current_balance =
            params
                .current_balance
                .clone()
                .ok_or_else(|| DomainError::InvariantViolation {
                    message: "current_balance is required for a loan without a linked account"
                        .to_owned(),
                })?;
        validate_currency(params.principal.currency(), current_balance.currency())?;
        validate_currency(
            params.principal.currency(),
            params.monthly_payment.currency(),
        )?;
        let id = LoanId::new_v4();
        let start = LoanStart {
            current_balance: current_balance.into_non_negative(),
            linked_account_id: None,
        };
        register_validated(id, params, loan_kind, start, now)
    }

    /// Registers a new [`Loan`] linked to `card` in one step (`LN-57`), emitting only
    /// [`DebtEvent::LoanRegistered`]. `params.current_balance` must be `None`: the balance is
    /// derived from the card (`LN-25`), so `0.00` is possible. The repository checks under
    /// `FOR UPDATE` that `card` is not linked to another loan (`LN-23`).
    pub fn register_linked_at(
        params: RegisterLoanParams,
        loan_kind: &LoanKind,
        card: &AccountAccess,
        now: DateTime<Utc>,
    ) -> Result<(Self, Vec<DomainEvent>), DomainError> {
        params.actor.require(FamilyMemberCapability::ManageLoans)?;
        validate_loan_kind(params.family_id, loan_kind)?;
        let id = LoanId::new_v4();
        if params.current_balance.is_some() {
            return Err(DomainError::Debt(DebtError::LinkedLoanBalanceDerived {
                loan_id: id,
            }));
        }
        validate_currency(
            params.principal.currency(),
            params.monthly_payment.currency(),
        )?;
        ensure_linkable_kind(loan_kind)?;
        validate_card(card, params.principal.currency())?;
        let start = LoanStart {
            current_balance: NonNegativeMoney::zero(params.principal.currency().clone()),
            linked_account_id: Some(card.account_id),
        };
        register_validated(id, params, loan_kind, start, now)
    }

    /// Links this loan to the credit card `card` (`LN-22`), returning zero events.
    ///
    /// `loan_kind` is this loan's current kind. The repository runs this after
    /// `SELECT … FOR UPDATE` on the card row and then rejects a card already linked to another
    /// non-deleted loan (`AccountAlreadyLinked`, `LN-23`).
    pub fn link_account_at(
        &mut self,
        actor: FamilyActor,
        loan_kind: &LoanKind,
        card: &AccountAccess,
        _now: DateTime<Utc>,
    ) -> Result<Vec<DomainEvent>, DomainError> {
        actor.require(FamilyMemberCapability::ManageLoans)?;
        self.ensure_active()?;
        if self.linked_account_id.is_some() {
            return Err(DomainError::Debt(DebtError::LoanAlreadyLinked {
                loan_id: self.id,
            }));
        }
        if loan_kind.id() != self.loan_kind_id {
            return Err(DomainError::InvariantViolation {
                message: format!(
                    "Loan kind {} is not the kind {} of loan {}",
                    loan_kind.id(),
                    self.loan_kind_id,
                    self.id
                ),
            });
        }
        ensure_linkable_kind(loan_kind)?;
        validate_card(card, self.currency())?;
        self.linked_account_id = Some(card.account_id);
        Ok(Vec::new())
    }

    /// Unlinks this loan (`LN-27`), freezing `current_balance` at `derived_balance`, the value
    /// derived from the card at this moment. Returns zero events; from now on the loan is manual.
    pub fn unlink_account_at(
        &mut self,
        actor: FamilyActor,
        derived_balance: NonNegativeMoney,
        _now: DateTime<Utc>,
    ) -> Result<Vec<DomainEvent>, DomainError> {
        actor.require(FamilyMemberCapability::ManageLoans)?;
        self.ensure_active()?;
        if self.linked_account_id.is_none() {
            return Err(DomainError::Debt(DebtError::LoanNotLinked {
                loan_id: self.id,
            }));
        }
        validate_currency(self.currency(), derived_balance.currency())?;
        self.current_balance = derived_balance;
        self.linked_account_id = None;
        Ok(Vec::new())
    }

    /// Replaces the in-memory `current_balance` of a linked loan with the value derived from its
    /// card's ledger balance, `max(0, −card_balance)` (`LN-25`). Used on reads only; the derived
    /// value is never persisted while the loan is linked.
    pub fn apply_linked_card_balance(
        &mut self,
        card_balance: &SignedMoney,
    ) -> Result<(), DomainError> {
        if self.linked_account_id.is_none() {
            return Err(DomainError::Debt(DebtError::LoanNotLinked {
                loan_id: self.id,
            }));
        }
        validate_currency(self.currency(), card_balance.currency())?;
        self.current_balance = derive_linked_balance(card_balance)?;
        Ok(())
    }

    /// Updates mutable fields on a non-deleted [`Loan`], returning zero domain events.
    ///
    /// `loan_kind` is validated only when its id differs from the current `loan_kind_id`, so a
    /// loan keeps working after its custom kind was soft-deleted (`LN-05`).
    pub fn update_at(
        &mut self,
        params: UpdateLoanParams,
        loan_kind: &LoanKind,
        _now: DateTime<Utc>,
    ) -> Result<Vec<DomainEvent>, DomainError> {
        params.actor.require(FamilyMemberCapability::ManageLoans)?;
        self.ensure_active()?;
        self.validate_update_link_rules(&params, loan_kind)?;
        if loan_kind.id() != self.loan_kind_id {
            validate_loan_kind(self.family_id, loan_kind)?;
        }
        validate_currency(self.principal.currency(), params.monthly_payment.currency())?;
        validate_status_transition(self.status, params.status)?;
        self.payment_due_day = self.updated_payment_due_day(&params)?;

        self.name = params.name;
        self.lender = params.lender;
        self.loan_kind_id = loan_kind.id();
        self.annual_interest_rate = params.annual_interest_rate;
        self.monthly_payment = params.monthly_payment;
        self.next_payment_date = params.next_payment_date;
        self.expected_payoff_date = params.expected_payoff_date;
        self.status = params.status;
        Ok(Vec::new())
    }

    /// `LN-24`: while linked the kind is locked and `current_balance` is derived. An unlinked
    /// loan has no balance input on update either (manual changes are a separate operation).
    fn validate_update_link_rules(
        &self,
        params: &UpdateLoanParams,
        loan_kind: &LoanKind,
    ) -> Result<(), DomainError> {
        if self.linked_account_id.is_none() {
            // `current_balance` is never an update input; HTTP answers `400` for an unlinked
            // loan before this point, so this is reached only if the loan was unlinked meanwhile.
            if params.current_balance.is_some() {
                return Err(DomainError::Debt(DebtError::LoanNotLinked {
                    loan_id: self.id,
                }));
            }
            return Ok(());
        }
        if loan_kind.id() != self.loan_kind_id {
            return Err(DomainError::Debt(DebtError::LinkedLoanKindLocked {
                loan_id: self.id,
            }));
        }
        if params.current_balance.is_some() {
            return Err(DomainError::Debt(DebtError::LinkedLoanBalanceDerived {
                loan_id: self.id,
            }));
        }
        Ok(())
    }

    fn updated_payment_due_day(&self, params: &UpdateLoanParams) -> Result<u8, DomainError> {
        match params.payment_due_day {
            Some(day) => resolve_payment_due_day(Some(day), params.next_payment_date),
            None if params.next_payment_date == self.next_payment_date => Ok(self.payment_due_day),
            None => resolve_payment_due_day(None, params.next_payment_date),
        }
    }

    /// Soft-deletes this active loan at an explicit timestamp `now`, returning zero events.
    pub fn soft_delete_at(
        &mut self,
        actor: FamilyActor,
        now: DateTime<Utc>,
    ) -> Result<Vec<DomainEvent>, DomainError> {
        actor.require(FamilyMemberCapability::ManageLoans)?;
        self.ensure_active()?;
        self.deleted_at = Some(now);
        Ok(Vec::new())
    }

    /// Computes the suggested interest/principal split for `amount` (`LN-46`).
    ///
    /// Monthly interest is `round_half_even(current_balance * rate / 12, 2)`.
    /// Any remainder after paying accrued interest and principal is returned as `excess`.
    pub fn suggested_split(
        &self,
        amount: &PositiveMoney,
    ) -> Result<SuggestedPaymentSplit, DomainError> {
        validate_currency(self.currency(), amount.currency())?;
        // A linked loan's payment is a card repayment with no interest portion (`LN-26`).
        let monthly_interest = if self.linked_account_id.is_some() {
            Decimal::new(0, 2)
        } else {
            super::compute_monthly_interest(
                self.current_balance.amount(),
                self.annual_interest_rate.as_fraction(),
            )?
        };
        let interest = monthly_interest.min(amount.amount());
        let after_interest =
            amount
                .amount()
                .checked_sub(interest)
                .ok_or(DomainError::ArithmeticOverflow {
                    operation: "suggested split subtraction",
                })?;
        let principal = after_interest.min(self.current_balance.amount());
        let excess =
            after_interest
                .checked_sub(principal)
                .ok_or(DomainError::ArithmeticOverflow {
                    operation: "suggested split subtraction",
                })?;
        let currency = self.currency().clone();
        Ok(SuggestedPaymentSplit {
            principal_portion: NonNegativeMoney::new(principal, currency.clone())?,
            interest_portion: NonNegativeMoney::new(interest, currency.clone())?,
            excess: NonNegativeMoney::new(excess, currency)?,
        })
    }

    /// Records a payment against this loan at an explicit timestamp `now` (`LN-13`..`LN-20`,
    /// `LN-50`).
    ///
    /// `latest_paid_date` is the `paid_date` of the latest **non-reversed** payment of this loan
    /// (`None` when there is none), loaded by the repository inside the locked transaction.
    pub fn record_payment_at(
        &mut self,
        params: RecordLoanPaymentParams,
        payer_account: &AccountAccess,
        latest_paid_date: Option<NaiveDate>,
        now: DateTime<Utc>,
    ) -> Result<(LoanPayment, Vec<DomainEvent>), DomainError> {
        if self.linked_account_id.is_some() {
            return Err(DomainError::InvariantViolation {
                message: format!(
                    "Loan {} is linked; record its payments with record_linked_payment_at",
                    self.id
                ),
            });
        }
        self.validate_payment_preconditions(&params, payer_account, latest_paid_date, now)?;
        let new_balance = compute_remaining_balance(
            self.current_balance.amount(),
            params.principal_portion.amount(),
            self.currency(),
        )?;
        let schedule_before = self.advance_schedule_for(params.purpose)?;
        self.current_balance = new_balance.clone();
        let paid_off = self.current_balance.is_zero();
        if paid_off {
            self.status = LoanStatus::PaidOff;
        }

        let payment = build_recorded_payment(
            self,
            PaymentAccounts {
                source: payer_account.account_id,
                destination: None,
            },
            schedule_before,
            new_balance,
            params,
            now,
        );
        let events = build_payment_events(self, &payment, paid_off, now);
        Ok((payment, events))
    }

    /// Records a payment on a **linked** loan (`LN-26`): a card repayment from `payer_account`
    /// into the linked card. Requires `interest_portion = 0` and `principal_portion = amount`;
    /// there is no overpayment check, the stored balance is not written, and the loan is never
    /// paid off automatically. `remaining_balance = max(0, derived balance before − amount)` is
    /// kept for history only. The event carries `destination_account_id = Some(card)` (`LD-33`).
    pub fn record_linked_payment_at(
        &mut self,
        params: RecordLoanPaymentParams,
        payer_account: &AccountAccess,
        card: &LinkedCard,
        latest_paid_date: Option<NaiveDate>,
        now: DateTime<Utc>,
    ) -> Result<(LoanPayment, Vec<DomainEvent>), DomainError> {
        self.validate_linked_payment_preconditions(
            &params,
            payer_account,
            card,
            latest_paid_date,
            now,
        )?;
        let balance_before = derive_linked_balance(&card.balance)?;
        let rest = balance_before.amount() - params.amount.amount();
        let remaining = NonNegativeMoney::new(
            if rest > Decimal::ZERO {
                rest
            } else {
                Decimal::new(0, 2)
            },
            self.currency().clone(),
        )?;
        let schedule_before = self.advance_schedule_for(params.purpose)?;
        let payment = build_recorded_payment(
            self,
            PaymentAccounts {
                source: payer_account.account_id,
                destination: Some(card.access.account_id),
            },
            schedule_before,
            remaining,
            params,
            now,
        );
        let events = build_payment_events(self, &payment, false, now);
        Ok((payment, events))
    }

    fn validate_linked_payment_preconditions(
        &self,
        params: &RecordLoanPaymentParams,
        payer_account: &AccountAccess,
        card: &LinkedCard,
        latest_paid_date: Option<NaiveDate>,
        now: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        params.actor.require(FamilyMemberCapability::ViewLoans)?;
        authorize_account_recording(params.actor, payer_account)?;
        self.ensure_active()?;
        if self.linked_account_id != Some(card.access.account_id) {
            return Err(DomainError::InvariantViolation {
                message: format!(
                    "Account {} is not the card linked to loan {}",
                    card.access.account_id, self.id
                ),
            });
        }
        if self.status != LoanStatus::Active {
            return Err(DomainError::Debt(DebtError::LoanNotActive {
                loan_id: self.id,
                status: self.status,
            }));
        }
        if payer_account.is_deleted {
            return Err(DomainError::AccountDeleted {
                account_id: payer_account.account_id,
            });
        }
        validate_paid_date(params.paid_date, self.opened_date, latest_paid_date, now)?;
        validate_payment_currencies(self.currency(), params, payer_account)?;
        validate_linked_payment_split(params)?;
        if payer_account.account_id == card.access.account_id {
            return Err(DomainError::Debt(DebtError::PayerIsLinkedAccount {
                account_id: card.access.account_id,
            }));
        }
        if card.access.is_deleted {
            return Err(DomainError::AccountDeleted {
                account_id: card.access.account_id,
            });
        }
        validate_currency(self.currency(), card.balance.currency())
    }

    /// Advances the schedule for `purpose` (`LN-18`) and returns the state before, so a reversal
    /// can restore it (`LN-28`).
    fn advance_schedule_for(
        &mut self,
        purpose: PaymentPurpose,
    ) -> Result<ScheduleSnapshot, DomainError> {
        let before = ScheduleSnapshot {
            next_payment_date: self.next_payment_date,
            payment_due_day: self.payment_due_day,
        };
        self.next_payment_date =
            advance_schedule(self.next_payment_date, self.payment_due_day, purpose)?;
        Ok(before)
    }

    fn validate_payment_preconditions(
        &self,
        params: &RecordLoanPaymentParams,
        payer_account: &AccountAccess,
        latest_paid_date: Option<NaiveDate>,
        now: DateTime<Utc>,
    ) -> Result<(), DomainError> {
        params.actor.require(FamilyMemberCapability::ViewLoans)?;
        authorize_account_recording(params.actor, payer_account)?;
        self.ensure_active()?;
        if self.status != LoanStatus::Active {
            return Err(DomainError::Debt(DebtError::LoanNotActive {
                loan_id: self.id,
                status: self.status,
            }));
        }
        if payer_account.is_deleted {
            return Err(DomainError::AccountDeleted {
                account_id: payer_account.account_id,
            });
        }
        validate_paid_date(params.paid_date, self.opened_date, latest_paid_date, now)?;
        validate_payment_currencies(self.currency(), params, payer_account)?;
        validate_payment_split(params, self.current_balance.amount())
    }

    /// Reverses the latest non-reversed payment at an explicit `now` timestamp (`LN-28`..`LN-30`).
    pub fn reverse_latest_payment_at(
        &mut self,
        actor: FamilyActor,
        payment: &mut LoanPayment,
        latest_non_reversed_id: Option<LoanPaymentId>,
        payer_account: &AccountAccess,
        now: DateTime<Utc>,
    ) -> Result<Vec<DomainEvent>, DomainError> {
        self.validate_reversal_preconditions(
            actor,
            payment,
            latest_non_reversed_id,
            payer_account,
        )?;
        // A linked loan's balance is derived: the ledger Reversal restores the card (`LN-26`).
        if self.linked_account_id.is_none() {
            self.current_balance = restore_balance_after_reversal(
                self.current_balance.amount(),
                payment.principal_portion().amount(),
                self.currency(),
            )?;
        }
        self.next_payment_date = payment.prev_next_payment_date();
        self.payment_due_day = payment.prev_payment_due_day();
        if self.status == LoanStatus::PaidOff {
            self.status = LoanStatus::Active;
        }
        payment.mark_reversed(now, actor.member_id());
        Ok(vec![build_payment_reversed_event(
            self,
            payment,
            actor.member_id(),
            now,
        )])
    }

    fn validate_reversal_preconditions(
        &self,
        actor: FamilyActor,
        payment: &LoanPayment,
        latest_non_reversed_id: Option<LoanPaymentId>,
        payer_account: &AccountAccess,
    ) -> Result<(), DomainError> {
        actor.require(FamilyMemberCapability::ViewLoans)?;
        ensure_payer_is_payment_source(payment, payer_account)?;
        authorize_account_recording(actor, payer_account)?;
        self.ensure_active()?;
        if payment.loan_id() != self.id || payment.family_id() != self.family_id {
            return Err(DomainError::Debt(DebtError::LoanPaymentNotFound {
                payment_id: payment.id(),
            }));
        }
        if payment.is_reversed() {
            return Err(DomainError::Debt(DebtError::PaymentAlreadyReversed {
                payment_id: payment.id(),
            }));
        }
        if latest_non_reversed_id != Some(payment.id()) {
            return Err(DomainError::Debt(DebtError::PaymentNotLatest {
                payment_id: payment.id(),
            }));
        }
        // `LN-27`: a payment made into a card that is no longer linked never reduced the stored
        // balance, so reversing it would add principal that was never subtracted.
        if let Some(card) = payment.destination_account_id()
            && self.linked_account_id != Some(card)
        {
            return Err(DomainError::Debt(DebtError::LinkedPaymentNotReversible {
                payment_id: payment.id(),
            }));
        }
        Ok(())
    }

    /// Returns `Err(DomainError::Debt(DebtError::LoanDeleted))` if this loan has been soft-deleted.
    pub fn ensure_active(&self) -> Result<(), DomainError> {
        if self.is_deleted() {
            return Err(DomainError::Debt(DebtError::LoanDeleted {
                loan_id: self.id,
            }));
        }
        Ok(())
    }

    #[must_use]
    pub const fn id(&self) -> LoanId {
        self.id
    }

    #[must_use]
    pub const fn family_id(&self) -> FamilyId {
        self.family_id
    }

    #[must_use]
    pub const fn name(&self) -> &LoanName {
        &self.name
    }

    #[must_use]
    pub const fn lender(&self) -> Option<&LenderName> {
        self.lender.as_ref()
    }

    #[must_use]
    pub const fn loan_kind_id(&self) -> LoanKindId {
        self.loan_kind_id
    }

    #[must_use]
    pub const fn linked_account_id(&self) -> Option<AccountId> {
        self.linked_account_id
    }

    /// `LinkedAccount` while linked to a card, otherwise `Manual` (ADR-0014).
    #[must_use]
    pub const fn balance_source(&self) -> BalanceSource {
        if self.linked_account_id.is_some() {
            BalanceSource::LinkedAccount
        } else {
            BalanceSource::Manual
        }
    }

    #[must_use]
    pub const fn principal(&self) -> &PositiveMoney {
        &self.principal
    }

    #[must_use]
    pub const fn current_balance(&self) -> &NonNegativeMoney {
        &self.current_balance
    }

    #[must_use]
    pub const fn currency(&self) -> &CurrencyCode {
        self.principal.currency()
    }

    #[must_use]
    pub const fn annual_interest_rate(&self) -> AnnualInterestRate {
        self.annual_interest_rate
    }

    #[must_use]
    pub const fn monthly_payment(&self) -> &PositiveMoney {
        &self.monthly_payment
    }

    #[must_use]
    pub const fn next_payment_date(&self) -> NaiveDate {
        self.next_payment_date
    }

    #[must_use]
    pub const fn payment_due_day(&self) -> u8 {
        self.payment_due_day
    }

    #[must_use]
    pub const fn opened_date(&self) -> NaiveDate {
        self.opened_date
    }

    #[must_use]
    pub const fn expected_payoff_date(&self) -> Option<NaiveDate> {
        self.expected_payoff_date
    }

    #[must_use]
    pub const fn status(&self) -> LoanStatus {
        self.status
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

/// Derived debt of a linked loan: `max(0, −card_balance)` (`LN-25`). A card in credit (positive
/// balance) means no debt.
pub fn derive_linked_balance(card_balance: &SignedMoney) -> Result<NonNegativeMoney, DomainError> {
    let amount = card_balance.amount();
    // A zero or positive card balance means no debt: `0`, never a signed `-0.00` (`LN-25`).
    let mut debt = if amount.is_sign_negative() && !amount.is_zero() {
        -amount
    } else {
        Decimal::new(0, amount.scale())
    };
    if debt.scale() < 2 {
        debt.rescale(2);
    }
    NonNegativeMoney::new(debt, card_balance.currency().clone())
}

/// Starting balance and link of a newly registered loan.
struct LoanStart {
    current_balance: NonNegativeMoney,
    linked_account_id: Option<AccountId>,
}

/// Payer account and, for a linked loan, the card the payment goes into.
struct PaymentAccounts {
    source: AccountId,
    destination: Option<AccountId>,
}

fn register_validated(
    id: LoanId,
    params: RegisterLoanParams,
    loan_kind: &LoanKind,
    start: LoanStart,
    now: DateTime<Utc>,
) -> Result<(Loan, Vec<DomainEvent>), DomainError> {
    let payment_due_day =
        resolve_payment_due_day(params.payment_due_day, params.next_payment_date)?;
    let event = DomainEvent::Debt(DebtEvent::LoanRegistered {
        family_id: params.family_id,
        loan_id: id,
        name: params.name.clone(),
        loan_kind_id: loan_kind.id(),
        principal: params.principal.clone(),
        occurred_at: now,
    });
    let loan = build_loan(id, params, loan_kind.id(), start, payment_due_day, now);
    Ok((loan, vec![event]))
}

/// `LN-22` (d): only the system `credit_card` kind can be linked.
fn ensure_linkable_kind(loan_kind: &LoanKind) -> Result<(), DomainError> {
    if loan_kind.is_system() && loan_kind.code() == LINKABLE_LOAN_KIND_CODE {
        return Ok(());
    }
    Err(DomainError::Debt(DebtError::LoanKindNotLinkable {
        loan_kind_id: loan_kind.id(),
    }))
}

/// `LN-22` (a)–(c): the card must be active, a `CreditCard`, and in the loan's currency.
fn validate_card(card: &AccountAccess, loan_currency: &CurrencyCode) -> Result<(), DomainError> {
    if card.is_deleted {
        return Err(DomainError::AccountDeleted {
            account_id: card.account_id,
        });
    }
    if card.kind != AccountKind::CreditCard {
        return Err(DomainError::Debt(DebtError::AccountNotCreditCard {
            account_id: card.account_id,
        }));
    }
    validate_currency(loan_currency, &card.currency)
}

/// `LN-26` (c): a card repayment has `interest_portion = 0` and `principal_portion = amount`.
fn validate_linked_payment_split(params: &RecordLoanPaymentParams) -> Result<(), DomainError> {
    let principal = params.principal_portion.amount();
    let interest = params.interest_portion.amount();
    let total = params.amount.amount();
    if interest.is_zero() && principal == total {
        return Ok(());
    }
    Err(DomainError::Debt(DebtError::InvalidPaymentSplit {
        principal,
        interest,
        total,
    }))
}

fn build_loan(
    id: LoanId,
    params: RegisterLoanParams,
    loan_kind_id: LoanKindId,
    start: LoanStart,
    payment_due_day: u8,
    now: DateTime<Utc>,
) -> Loan {
    Loan {
        id,
        family_id: params.family_id,
        name: params.name,
        lender: params.lender,
        loan_kind_id,
        linked_account_id: start.linked_account_id,
        principal: params.principal,
        current_balance: start.current_balance,
        annual_interest_rate: params.annual_interest_rate,
        monthly_payment: params.monthly_payment,
        next_payment_date: params.next_payment_date,
        payment_due_day,
        opened_date: params.opened_date,
        expected_payoff_date: params.expected_payoff_date,
        status: LoanStatus::Active,
        created_at: now,
        deleted_at: None,
    }
}

/// Resolves the bank contract due day (`LN-49`): an explicit `requested` day must be `1..=31`
/// and match `next_payment_date` (`day == min(requested, last_day_of(month))`); `None` derives
/// it from `next_payment_date.day()`.
fn resolve_payment_due_day(
    requested: Option<u8>,
    next_payment_date: NaiveDate,
) -> Result<u8, DomainError> {
    let Some(day) = requested else {
        return day_of_month(next_payment_date);
    };
    let invalid = DomainError::Debt(DebtError::InvalidPaymentDueDay {
        payment_due_day: day,
        next_payment_date,
    });
    if !(1..=31).contains(&day) {
        return Err(invalid);
    }
    let last_day = last_day_of_month(next_payment_date.year(), next_payment_date.month())?;
    if next_payment_date.day() != u32::from(day).min(last_day) {
        return Err(invalid);
    }
    Ok(day)
}

fn day_of_month(date: NaiveDate) -> Result<u8, DomainError> {
    u8::try_from(date.day()).map_err(|_| DomainError::Internal {
        message: "day of month out of u8 range".to_owned(),
    })
}

/// `LN-50`: `max(opened_date, latest non-reversed paid_date) <= paid_date <= (now + 1 day).date_naive()`.
fn validate_paid_date(
    paid_date: NaiveDate,
    opened_date: NaiveDate,
    latest_paid_date: Option<NaiveDate>,
    now: DateTime<Utc>,
) -> Result<(), DomainError> {
    let earliest = latest_paid_date.map_or(opened_date, |latest| latest.max(opened_date));
    let latest = now
        .checked_add_signed(TimeDelta::days(1))
        .ok_or(DomainError::ArithmeticOverflow {
            operation: "payment date upper bound",
        })?
        .date_naive();
    if paid_date < earliest || paid_date > latest {
        return Err(DomainError::Debt(DebtError::InvalidPaymentDate {
            paid_date,
            earliest,
            latest,
        }));
    }
    Ok(())
}

fn ensure_payer_is_payment_source(
    payment: &LoanPayment,
    payer_account: &AccountAccess,
) -> Result<(), DomainError> {
    if payer_account.account_id == payment.source_account_id() {
        return Ok(());
    }
    Err(DomainError::InvariantViolation {
        message: format!(
            "Reversal payer account {} is not the source account {} of payment {}",
            payer_account.account_id,
            payment.source_account_id(),
            payment.id()
        ),
    })
}

fn validate_payment_currencies(
    loan_currency: &CurrencyCode,
    params: &RecordLoanPaymentParams,
    payer_account: &AccountAccess,
) -> Result<(), DomainError> {
    validate_currency(loan_currency, params.amount.currency())?;
    validate_currency(loan_currency, params.principal_portion.currency())?;
    validate_currency(loan_currency, params.interest_portion.currency())?;
    validate_source_amount(loan_currency, params.source_amount.as_ref(), payer_account)
}

/// `LN-55`: a payer account in another currency than the loan must state what left it
/// (`source_amount`, in the payer's currency); a same-currency payer must not.
fn validate_source_amount(
    loan_currency: &CurrencyCode,
    source_amount: Option<&PositiveMoney>,
    payer_account: &AccountAccess,
) -> Result<(), DomainError> {
    let cross_currency = &payer_account.currency != loan_currency;
    match (cross_currency, source_amount) {
        (false, None) => Ok(()),
        (false, Some(_)) => Err(DomainError::SameCurrencySourceAmountForbidden),
        (true, None) => Err(DomainError::Debt(
            DebtError::CrossCurrencySourceAmountRequired,
        )),
        (true, Some(source)) => validate_currency(&payer_account.currency, source.currency()),
    }
}

fn validate_payment_split(
    params: &RecordLoanPaymentParams,
    current_balance: Decimal,
) -> Result<(), DomainError> {
    let principal = params.principal_portion.amount();
    let interest = params.interest_portion.amount();
    let total = params.amount.amount();
    let sum = principal
        .checked_add(interest)
        .ok_or(DomainError::ArithmeticOverflow {
            operation: "loan payment split addition",
        })?;
    if sum != total {
        return Err(DomainError::Debt(DebtError::InvalidPaymentSplit {
            principal,
            interest,
            total,
        }));
    }
    if principal > current_balance {
        return Err(DomainError::Debt(DebtError::LoanOverpayment {
            principal,
            balance: current_balance,
        }));
    }
    Ok(())
}

fn compute_remaining_balance(
    current_balance: Decimal,
    principal: Decimal,
    currency: &CurrencyCode,
) -> Result<NonNegativeMoney, DomainError> {
    let remaining =
        current_balance
            .checked_sub(principal)
            .ok_or(DomainError::ArithmeticOverflow {
                operation: "loan remaining balance subtraction",
            })?;
    NonNegativeMoney::new(remaining, currency.clone())
}

fn restore_balance_after_reversal(
    current_balance: Decimal,
    principal: Decimal,
    currency: &CurrencyCode,
) -> Result<NonNegativeMoney, DomainError> {
    let restored =
        current_balance
            .checked_add(principal)
            .ok_or(DomainError::ArithmeticOverflow {
                operation: "loan reversal balance addition",
            })?;
    NonNegativeMoney::new(restored, currency.clone())
}

/// `LN-18` (`IMP-4` D): an `Installment` covers exactly one scheduled due date and advances one
/// month on the anchor day; an `Extra` never moves the schedule. `paid_date` plays no role.
fn advance_schedule(
    next_payment_date: NaiveDate,
    payment_due_day: u8,
    purpose: PaymentPurpose,
) -> Result<NaiveDate, DomainError> {
    match purpose {
        PaymentPurpose::Installment => add_one_month_anchored(next_payment_date, payment_due_day),
        PaymentPurpose::Extra => Ok(next_payment_date),
    }
}

fn add_one_month_anchored(date: NaiveDate, payment_due_day: u8) -> Result<NaiveDate, DomainError> {
    let (year, month) = if date.month() == 12 {
        let next_year = date
            .year()
            .checked_add(1)
            .ok_or(DomainError::ArithmeticOverflow {
                operation: "next payment date advancement",
            })?;
        (next_year, 1)
    } else {
        (date.year(), date.month() + 1)
    };
    anchored_date_in_month(year, month, payment_due_day)
}

fn anchored_date_in_month(
    year: i32,
    month: u32,
    payment_due_day: u8,
) -> Result<NaiveDate, DomainError> {
    let last_day = last_day_of_month(year, month)?;
    let clamped_day = u32::from(payment_due_day).min(last_day);
    NaiveDate::from_ymd_opt(year, month, clamped_day).ok_or(DomainError::ArithmeticOverflow {
        operation: "next payment date advancement",
    })
}

fn last_day_of_month(year: i32, month: u32) -> Result<u32, DomainError> {
    let (next_year, next_month) = if month == 12 {
        let incremented = year.checked_add(1).ok_or(DomainError::ArithmeticOverflow {
            operation: "next payment date advancement",
        })?;
        (incremented, 1)
    } else {
        (year, month + 1)
    };
    let first_of_next = NaiveDate::from_ymd_opt(next_year, next_month, 1).ok_or(
        DomainError::ArithmeticOverflow {
            operation: "next payment date advancement",
        },
    )?;
    let last = first_of_next
        .pred_opt()
        .ok_or(DomainError::ArithmeticOverflow {
            operation: "next payment date advancement",
        })?;
    Ok(last.day())
}

fn build_recorded_payment(
    loan: &Loan,
    accounts: PaymentAccounts,
    schedule_before: ScheduleSnapshot,
    remaining_balance: NonNegativeMoney,
    params: RecordLoanPaymentParams,
    now: DateTime<Utc>,
) -> LoanPayment {
    LoanPayment::new_recorded(LoanPaymentParams {
        id: LoanPaymentId::now_v7(),
        loan_id: loan.id,
        family_id: loan.family_id,
        source_account_id: accounts.source,
        destination_account_id: accounts.destination,
        recorded_by: params.actor.member_id(),
        paid_date: params.paid_date,
        amount: params.amount,
        source_amount: params.source_amount,
        principal_portion: params.principal_portion,
        interest_portion: params.interest_portion,
        remaining_balance,
        purpose: params.purpose,
        prev_next_payment_date: schedule_before.next_payment_date,
        prev_payment_due_day: schedule_before.payment_due_day,
        linked_transaction_id: None,
        idempotency_key: params.idempotency_key,
        created_at: now,
        reversed_at: None,
        reversed_by: None,
        reversal_transaction_id: None,
        ledger_attempts: 0,
        ledger_failed_at: None,
    })
}

fn build_payment_events(
    loan: &Loan,
    payment: &LoanPayment,
    paid_off: bool,
    now: DateTime<Utc>,
) -> Vec<DomainEvent> {
    let mut events = vec![DomainEvent::Debt(DebtEvent::LoanPaymentRecorded {
        family_id: loan.family_id,
        loan_id: loan.id,
        loan_name: loan.name.clone(),
        payment_id: payment.id(),
        recorded_by: payment.recorded_by(),
        source_account_id: payment.source_account_id(),
        destination_account_id: payment.destination_account_id(),
        paid_date: payment.paid_date(),
        amount: payment.amount().clone(),
        source_amount: payment.source_amount().cloned(),
        principal_portion: payment.principal_portion().clone(),
        interest_portion: payment.interest_portion().clone(),
        remaining_balance: payment.remaining_balance().clone(),
        occurred_at: now,
    })];
    if paid_off {
        events.push(DomainEvent::Debt(DebtEvent::LoanPaidOff {
            family_id: loan.family_id,
            loan_id: loan.id,
            occurred_at: now,
        }));
    }
    events
}

fn build_payment_reversed_event(
    loan: &Loan,
    payment: &LoanPayment,
    reversed_by: crate::shared_kernel::ids::MemberId,
    now: DateTime<Utc>,
) -> DomainEvent {
    DomainEvent::Debt(DebtEvent::LoanPaymentReversed {
        family_id: loan.family_id,
        loan_id: loan.id,
        payment_id: payment.id(),
        source_account_id: payment.source_account_id(),
        amount: payment.amount().clone(),
        principal_portion: payment.principal_portion().clone(),
        reversed_by,
        occurred_at: now,
    })
}

fn validate_loan_kind(family_id: FamilyId, loan_kind: &LoanKind) -> Result<(), DomainError> {
    if let Some(kind_family_id) = loan_kind.family_id()
        && kind_family_id != family_id
    {
        return Err(DomainError::Debt(DebtError::LoanKindNotFound {
            loan_kind_id: loan_kind.id(),
        }));
    }
    loan_kind.ensure_active()
}

fn validate_currency(expected: &CurrencyCode, actual: &CurrencyCode) -> Result<(), DomainError> {
    if expected != actual {
        return Err(DomainError::CurrencyMismatch {
            expected: expected.clone(),
            actual: actual.clone(),
        });
    }
    Ok(())
}

fn validate_status_transition(from: LoanStatus, to: LoanStatus) -> Result<(), DomainError> {
    match (from, to) {
        (LoanStatus::Active | LoanStatus::Paused, LoanStatus::Active | LoanStatus::Paused)
        | (LoanStatus::PaidOff, LoanStatus::PaidOff) => Ok(()),
        _ => Err(DomainError::Debt(DebtError::InvalidStatusTransition {
            from,
            to,
        })),
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod tests {
    use chrono::Duration;
    use rust_decimal_macros::dec;

    use super::*;
    use crate::{
        debt::loan_kind::LoanKindParams,
        shared_kernel::{
            authz::{GuestPermission, Role},
            ids::MemberId,
        },
    };

    #[test]
    fn register_creates_active_loan_and_emits_loan_registered() {
        let fid = FamilyId::new_v4();
        let kind = active_kind(None);
        let (loan, events) =
            Loan::register_at(register_params(fid, actor(Role::Member, &[])), &kind, t0()).unwrap();

        assert_eq!(loan.status(), LoanStatus::Active);
        assert_eq!(loan.loan_kind_id(), kind.id());
        assert_eq!(loan.current_balance().amount(), dec!(7500.00));
        assert!(matches!(
            events.as_slice(),
            [DomainEvent::Debt(DebtEvent::LoanRegistered { family_id, loan_id, loan_kind_id, .. })]
                if *family_id == fid && *loan_id == loan.id() && *loan_kind_id == kind.id()
        ));
    }

    #[test]
    fn register_rejects_currency_mismatch_and_foreign_or_deleted_kind() {
        let fid = FamilyId::new_v4();
        let kind = active_kind(Some(fid));
        let owner = actor(Role::Owner, &[]);

        let mut bad_bal = register_params(fid, owner);
        bad_bal.current_balance = Some(PositiveMoney::new(dec!(100.00), mdl()).unwrap());
        assert_eq!(
            Loan::register_at(bad_bal, &kind, t0()),
            Err(DomainError::CurrencyMismatch {
                expected: eur(),
                actual: mdl(),
            })
        );

        let foreign = active_kind(Some(FamilyId::new_v4()));
        assert_eq!(
            Loan::register_at(register_params(fid, owner), &foreign, t0()),
            Err(DomainError::Debt(DebtError::LoanKindNotFound {
                loan_kind_id: foreign.id(),
            }))
        );

        let mut deleted_kind = active_kind(Some(fid));
        deleted_kind.soft_delete_at(owner, t0()).unwrap();
        assert_eq!(
            Loan::register_at(register_params(fid, owner), &deleted_kind, t0()),
            Err(DomainError::Debt(DebtError::LoanKindDeleted {
                loan_kind_id: deleted_kind.id(),
            }))
        );
    }

    #[test]
    fn update_preserves_immutables_and_allows_active_paused_toggle() {
        let fid = FamilyId::new_v4();
        let owner = actor(Role::Owner, &[]);
        let k1 = active_kind(None);
        let k2 = active_kind(Some(fid));
        let (mut loan, _) = Loan::register_at(register_params(fid, owner), &k1, t0()).unwrap();

        let upd = update_params(owner, LoanStatus::Paused);
        assert!(loan.update_at(upd, &k2, t0()).unwrap().is_empty());
        assert_eq!(loan.status(), LoanStatus::Paused);
        assert_eq!(loan.principal().amount(), dec!(10000.00));
        assert_eq!(loan.current_balance().amount(), dec!(7500.00));
        assert_eq!(loan.opened_date(), d(2025, 3, 1));
    }

    #[test]
    fn update_rejects_leaving_or_entering_paid_off_but_allows_paid_off_field_edits() {
        let fid = FamilyId::new_v4();
        let owner = actor(Role::Owner, &[]);
        let kind = active_kind(None);
        let (mut active, _) = Loan::register_at(register_params(fid, owner), &kind, t0()).unwrap();
        assert_eq!(
            active.update_at(update_params(owner, LoanStatus::PaidOff), &kind, t0()),
            Err(DomainError::Debt(DebtError::InvalidStatusTransition {
                from: LoanStatus::Active,
                to: LoanStatus::PaidOff,
            }))
        );

        let mut paid_off = paid_off_loan(fid, kind.id());
        for target in [LoanStatus::Active, LoanStatus::Paused] {
            assert_eq!(
                paid_off.update_at(update_params(owner, target), &kind, t0()),
                Err(DomainError::Debt(DebtError::InvalidStatusTransition {
                    from: LoanStatus::PaidOff,
                    to: target,
                }))
            );
        }
        let events = paid_off
            .update_at(update_params(owner, LoanStatus::PaidOff), &kind, t0())
            .unwrap();
        assert!(events.is_empty());
        assert_eq!(paid_off.status(), LoanStatus::PaidOff);
        assert_eq!(paid_off.name().as_str(), "Refinanced");
    }

    #[test]
    fn soft_delete_marks_deleted_and_blocks_repeat_mutations() {
        let fid = FamilyId::new_v4();
        let owner = actor(Role::Owner, &[]);
        let kind = active_kind(None);
        let (mut loan, _) = Loan::register_at(register_params(fid, owner), &kind, t0()).unwrap();

        assert!(loan.soft_delete_at(owner, t0()).unwrap().is_empty());
        assert_eq!(loan.deleted_at(), Some(t0()));
        assert_eq!(
            loan.soft_delete_at(owner, t0()),
            Err(DomainError::Debt(DebtError::LoanDeleted {
                loan_id: loan.id()
            }))
        );
    }

    #[test]
    fn register_allows_balance_above_principal_and_anchors_payment_due_day() {
        let fid = FamilyId::new_v4();
        let owner = actor(Role::Owner, &[]);
        let kind = active_kind(None);
        let mut params = register_params(fid, owner);
        params.current_balance = Some(PositiveMoney::new(dec!(10500.00), eur()).unwrap());
        params.next_payment_date = d(2027, 1, 31);

        let (mut loan, _) = Loan::register_at(params, &kind, t0()).unwrap();
        assert_eq!(loan.current_balance().amount(), dec!(10500.00));
        assert_eq!(loan.payment_due_day(), 31);

        // Simulate a February clamped date where payment_due_day remains 31; editing other fields
        // without changing next_payment_date must preserve payment_due_day = 31.
        let mut feb_loan = Loan::reconstitute(LoanParams {
            id: loan.id(),
            family_id: fid,
            name: loan.name().clone(),
            lender: loan.lender().cloned(),
            loan_kind_id: kind.id(),
            linked_account_id: None,
            principal: loan.principal().clone(),
            current_balance: loan.current_balance().clone(),
            annual_interest_rate: loan.annual_interest_rate(),
            monthly_payment: loan.monthly_payment().clone(),
            next_payment_date: d(2027, 2, 28),
            payment_due_day: 31,
            opened_date: loan.opened_date(),
            expected_payoff_date: loan.expected_payoff_date(),
            status: loan.status(),
            created_at: loan.created_at(),
            deleted_at: None,
        });
        let mut same_date_upd = update_params(owner, LoanStatus::Active);
        same_date_upd.next_payment_date = d(2027, 2, 28);
        feb_loan.update_at(same_date_upd, &kind, t0()).unwrap();
        assert_eq!(feb_loan.payment_due_day(), 31);

        let mut new_date_upd = update_params(owner, LoanStatus::Active);
        new_date_upd.next_payment_date = d(2027, 3, 10);
        loan.update_at(new_date_upd, &kind, t0()).unwrap();
        assert_eq!(loan.payment_due_day(), 10);
    }

    #[test]
    fn update_and_soft_delete_enforce_manage_loans_before_deleted_state_check() {
        let fid = FamilyId::new_v4();
        let owner = actor(Role::Owner, &[]);
        let kind = active_kind(None);
        let (mut loan, _) = Loan::register_at(register_params(fid, owner), &kind, t0()).unwrap();
        loan.soft_delete_at(owner, t0()).unwrap();

        for (role, perms) in [
            (Role::Child, &[] as &[GuestPermission]),
            (Role::Guest, &[GuestPermission::ViewLoans]),
        ] {
            let unauthorized = actor(role, perms);
            assert_eq!(
                loan.update_at(update_params(unauthorized, LoanStatus::Paused), &kind, t0()),
                Err(DomainError::InsufficientRole { role })
            );
            assert_eq!(
                loan.soft_delete_at(unauthorized, t0()),
                Err(DomainError::InsufficientRole { role })
            );
        }
    }

    #[test]
    fn advance_schedule_moves_installments_one_anchored_month_and_handles_max_date() {
        use PaymentPurpose::{Extra, Installment};
        assert_eq!(
            advance_schedule(d(2026, 12, 31), 31, Installment).unwrap(),
            d(2027, 1, 31)
        );
        assert_eq!(
            advance_schedule(d(2027, 1, 31), 31, Installment).unwrap(),
            d(2027, 2, 28)
        );
        assert_eq!(
            advance_schedule(d(2027, 1, 31), 31, Extra).unwrap(),
            d(2027, 1, 31)
        );
        assert_eq!(
            advance_schedule(NaiveDate::MAX, 31, Installment),
            Err(DomainError::ArithmeticOverflow {
                operation: "next payment date advancement",
            })
        );
    }

    #[test]
    fn validate_paid_date_reports_earliest_and_latest_bounds() {
        let now = d(2026, 12, 10).and_hms_opt(23, 30, 0).unwrap().and_utc();
        assert_eq!(
            validate_paid_date(d(2026, 12, 11), d(2025, 3, 1), None, now),
            Ok(())
        );
        assert_eq!(
            validate_paid_date(d(2026, 11, 1), d(2025, 3, 1), Some(d(2026, 11, 15)), now),
            Err(DomainError::Debt(DebtError::InvalidPaymentDate {
                paid_date: d(2026, 11, 1),
                earliest: d(2026, 11, 15),
                latest: d(2026, 12, 11),
            }))
        );
    }

    fn actor(role: Role, perms: &[GuestPermission]) -> FamilyActor {
        FamilyActor::new(MemberId::new_v4(), role, perms)
    }

    fn t0() -> DateTime<Utc> {
        DateTime::UNIX_EPOCH + Duration::days(20_000)
    }

    fn d(y: i32, m: u32, day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, day).unwrap()
    }

    fn eur() -> CurrencyCode {
        CurrencyCode::try_new("EUR").unwrap()
    }

    fn mdl() -> CurrencyCode {
        CurrencyCode::try_new("MDL").unwrap()
    }

    fn active_kind(family_id: Option<FamilyId>) -> LoanKind {
        LoanKind::reconstitute(LoanKindParams {
            id: LoanKindId::new_v4(),
            family_id,
            code: "mortgage".to_owned(),
            name: super::super::value_objects::LoanKindName::try_new("Mortgage").unwrap(),
            is_system: family_id.is_none(),
            sort_order: 1,
            deleted_at: None,
        })
    }

    fn register_params(family_id: FamilyId, actor: FamilyActor) -> RegisterLoanParams {
        RegisterLoanParams {
            family_id,
            actor,
            name: LoanName::try_new("Home Mortgage").unwrap(),
            lender: Some(LenderName::try_new("maib").unwrap()),
            principal: PositiveMoney::new(dec!(10000.00), eur()).unwrap(),
            current_balance: Some(PositiveMoney::new(dec!(7500.00), eur()).unwrap()),
            annual_interest_rate: AnnualInterestRate::from_percent_str("24.99").unwrap(),
            monthly_payment: PositiveMoney::new(dec!(250.00), eur()).unwrap(),
            next_payment_date: d(2026, 12, 15),
            payment_due_day: None,
            opened_date: d(2025, 3, 1),
            expected_payoff_date: Some(d(2029, 3, 1)),
        }
    }

    fn update_params(actor: FamilyActor, status: LoanStatus) -> UpdateLoanParams {
        UpdateLoanParams {
            actor,
            name: LoanName::try_new("Refinanced").unwrap(),
            lender: None,
            annual_interest_rate: AnnualInterestRate::from_percent_str("7.50").unwrap(),
            monthly_payment: PositiveMoney::new(dec!(300.00), eur()).unwrap(),
            next_payment_date: d(2027, 1, 15),
            payment_due_day: None,
            expected_payoff_date: None,
            status,
            current_balance: None,
        }
    }

    fn paid_off_loan(family_id: FamilyId, loan_kind_id: LoanKindId) -> Loan {
        Loan::reconstitute(LoanParams {
            id: LoanId::new_v4(),
            family_id,
            name: LoanName::try_new("Settled").unwrap(),
            lender: None,
            loan_kind_id,
            linked_account_id: None,
            principal: PositiveMoney::new(dec!(1000.00), eur()).unwrap(),
            current_balance: NonNegativeMoney::new(dec!(0.00), eur()).unwrap(),
            annual_interest_rate: AnnualInterestRate::from_percent_str("5.00").unwrap(),
            monthly_payment: PositiveMoney::new(dec!(100.00), eur()).unwrap(),
            next_payment_date: d(2026, 12, 15),
            payment_due_day: 15,
            opened_date: d(2025, 3, 1),
            expected_payoff_date: None,
            status: LoanStatus::PaidOff,
            created_at: t0(),
            deleted_at: None,
        })
    }
}
