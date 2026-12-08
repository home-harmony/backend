//! `Loan` aggregate root — manages registered family loans and lifecycle state (`ADR-0008`).
//!
//! # Invariants enforced:
//! - Creating, updating, or soft-deleting a loan requires `FamilyMemberCapability::ManageLoans`.
//! - `loan_kind` must be visible to `family_id` (`LoanKindNotFound` if foreign) and active
//!   (`LoanKindDeleted` if soft-deleted).
//! - `principal`, `current_balance`, and `monthly_payment` share one ISO currency.
//! - `principal`, `currency`, and `opened_at` are immutable after registration; `update_at` emits `0` events.
//! - Manual status changes via `update_at` allow `Active <-> Paused` transitions only (`PaidOff` is
//!   entered via payment payoff and left via reversal).
//! - Soft-deleted loans reject updates, repeated soft-deletes, and new payments (`LoanDeleted`).

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

use super::{
    loan_kind::LoanKind,
    value_objects::{AnnualInterestRate, LenderName, LoanName, LoanStatus},
};
use crate::{
    errors::DomainError,
    events::DomainEvent,
    shared_kernel::{
        authz::{FamilyActor, FamilyMemberCapability},
        currency_code::CurrencyCode,
        ids::{FamilyId, LoanId, LoanKindId},
        money::{NonNegativeMoney, PositiveMoney},
    },
};

/// Parameters for registering a new [`Loan`].
#[derive(Debug, Clone)]
pub struct RegisterLoanParams {
    pub family_id: FamilyId,
    pub actor: FamilyActor,
    pub name: LoanName,
    pub lender: Option<LenderName>,
    pub principal: PositiveMoney,
    pub current_balance: NonNegativeMoney,
    pub annual_interest_rate: AnnualInterestRate,
    pub monthly_payment: PositiveMoney,
    pub next_payment_date: NaiveDate,
    pub opened_at: NaiveDate,
    pub expected_payoff_date: Option<NaiveDate>,
}

/// Parameters for updating mutable fields on an active [`Loan`].
#[derive(Debug, Clone)]
pub struct UpdateLoanParams {
    pub actor: FamilyActor,
    pub name: LoanName,
    pub lender: Option<LenderName>,
    pub annual_interest_rate: AnnualInterestRate,
    pub monthly_payment: PositiveMoney,
    pub next_payment_date: NaiveDate,
    pub expected_payoff_date: Option<NaiveDate>,
    pub status: LoanStatus,
}

/// Parameters for reconstituting a persisted [`Loan`] aggregate.
#[derive(Debug, Clone)]
pub struct LoanParams {
    pub id: LoanId,
    pub family_id: FamilyId,
    pub name: LoanName,
    pub lender: Option<LenderName>,
    pub loan_kind_id: LoanKindId,
    pub principal: PositiveMoney,
    pub current_balance: NonNegativeMoney,
    pub annual_interest_rate: AnnualInterestRate,
    pub monthly_payment: PositiveMoney,
    pub next_payment_date: NaiveDate,
    pub opened_at: NaiveDate,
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
    principal: PositiveMoney,
    current_balance: NonNegativeMoney,
    annual_interest_rate: AnnualInterestRate,
    monthly_payment: PositiveMoney,
    next_payment_date: NaiveDate,
    opened_at: NaiveDate,
    expected_payoff_date: Option<NaiveDate>,
    status: LoanStatus,
    created_at: DateTime<Utc>,
    /// Soft-delete timestamp. `None` means the loan is active.
    deleted_at: Option<DateTime<Utc>>,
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
            principal: params.principal,
            current_balance: params.current_balance,
            annual_interest_rate: params.annual_interest_rate,
            monthly_payment: params.monthly_payment,
            next_payment_date: params.next_payment_date,
            opened_at: params.opened_at,
            expected_payoff_date: params.expected_payoff_date,
            status: params.status,
            created_at: params.created_at,
            deleted_at: params.deleted_at,
        }
    }

    /// Registers a new [`Loan`] using `Utc::now()` as creation timestamp.
    pub fn register(
        params: RegisterLoanParams,
        loan_kind: &LoanKind,
    ) -> Result<(Self, Vec<DomainEvent>), DomainError> {
        Self::register_at(params, loan_kind, Utc::now())
    }

    /// Registers a new [`Loan`] at an explicit timestamp `now`, emitting [`DomainEvent::LoanRegistered`].
    pub fn register_at(
        params: RegisterLoanParams,
        loan_kind: &LoanKind,
        now: DateTime<Utc>,
    ) -> Result<(Self, Vec<DomainEvent>), DomainError> {
        params.actor.require(FamilyMemberCapability::ManageLoans)?;
        validate_loan_kind(params.family_id, loan_kind)?;
        validate_currency(
            params.principal.currency(),
            params.current_balance.currency(),
        )?;
        validate_currency(
            params.principal.currency(),
            params.monthly_payment.currency(),
        )?;

        let id = LoanId::new_v4();
        let event = DomainEvent::LoanRegistered {
            family_id: params.family_id,
            loan_id: id,
            name: params.name.clone(),
            loan_kind_id: loan_kind.id(),
            principal: params.principal.clone(),
            occurred_at: now,
        };
        let loan = build_loan(id, params, loan_kind.id(), now);
        Ok((loan, vec![event]))
    }

    /// Updates mutable loan details using `Utc::now()` as clock reference.
    pub fn update(
        &mut self,
        params: UpdateLoanParams,
        loan_kind: &LoanKind,
    ) -> Result<Vec<DomainEvent>, DomainError> {
        self.update_at(params, loan_kind, Utc::now())
    }

    /// Updates mutable fields on an active [`Loan`], returning zero domain events.
    pub fn update_at(
        &mut self,
        params: UpdateLoanParams,
        loan_kind: &LoanKind,
        _now: DateTime<Utc>,
    ) -> Result<Vec<DomainEvent>, DomainError> {
        self.ensure_active()?;
        params.actor.require(FamilyMemberCapability::ManageLoans)?;
        validate_loan_kind(self.family_id, loan_kind)?;
        validate_currency(self.principal.currency(), params.monthly_payment.currency())?;
        validate_status_transition(self.status, params.status)?;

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

    /// Soft-deletes this loan using `Utc::now()` as deletion timestamp.
    pub fn soft_delete(&mut self, actor: FamilyActor) -> Result<Vec<DomainEvent>, DomainError> {
        self.soft_delete_at(actor, Utc::now())
    }

    /// Soft-deletes this active loan at an explicit timestamp `now`, returning zero events.
    pub fn soft_delete_at(
        &mut self,
        actor: FamilyActor,
        now: DateTime<Utc>,
    ) -> Result<Vec<DomainEvent>, DomainError> {
        self.ensure_active()?;
        actor.require(FamilyMemberCapability::ManageLoans)?;
        self.deleted_at = Some(now);
        Ok(Vec::new())
    }

    /// Returns `Err(DomainError::LoanDeleted)` if this loan has been soft-deleted.
    pub fn ensure_active(&self) -> Result<(), DomainError> {
        if self.is_deleted() {
            return Err(DomainError::LoanDeleted { loan_id: self.id });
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
    pub const fn opened_at(&self) -> NaiveDate {
        self.opened_at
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

fn build_loan(
    id: LoanId,
    params: RegisterLoanParams,
    loan_kind_id: LoanKindId,
    now: DateTime<Utc>,
) -> Loan {
    Loan {
        id,
        family_id: params.family_id,
        name: params.name,
        lender: params.lender,
        loan_kind_id,
        principal: params.principal,
        current_balance: params.current_balance,
        annual_interest_rate: params.annual_interest_rate,
        monthly_payment: params.monthly_payment,
        next_payment_date: params.next_payment_date,
        opened_at: params.opened_at,
        expected_payoff_date: params.expected_payoff_date,
        status: LoanStatus::Active,
        created_at: now,
        deleted_at: None,
    }
}

fn validate_loan_kind(family_id: FamilyId, loan_kind: &LoanKind) -> Result<(), DomainError> {
    if let Some(kind_family_id) = loan_kind.family_id()
        && kind_family_id != family_id
    {
        return Err(DomainError::LoanKindNotFound {
            loan_kind_id: loan_kind.id(),
        });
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
        (LoanStatus::Active | LoanStatus::Paused, LoanStatus::Active | LoanStatus::Paused) => {
            Ok(())
        }
        _ => Err(DomainError::InvalidStatusTransition { from, to }),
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
            [DomainEvent::LoanRegistered { family_id, loan_id, loan_kind_id, .. }]
                if *family_id == fid && *loan_id == loan.id() && *loan_kind_id == kind.id()
        ));
    }

    #[test]
    fn register_rejects_currency_mismatch_and_foreign_or_deleted_kind() {
        let fid = FamilyId::new_v4();
        let kind = active_kind(Some(fid));
        let owner = actor(Role::Owner, &[]);

        let mut bad_bal = register_params(fid, owner);
        bad_bal.current_balance = NonNegativeMoney::new(dec!(100.00), mdl()).unwrap();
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
            Err(DomainError::LoanKindNotFound {
                loan_kind_id: foreign.id(),
            })
        );

        let mut deleted_kind = active_kind(Some(fid));
        deleted_kind.soft_delete_at(owner, t0()).unwrap();
        assert_eq!(
            Loan::register_at(register_params(fid, owner), &deleted_kind, t0()),
            Err(DomainError::LoanKindDeleted {
                loan_kind_id: deleted_kind.id(),
            })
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
        assert_eq!(loan.opened_at(), d(2025, 3, 1));
    }

    #[test]
    fn update_rejects_paid_off_transitions_even_paid_off_to_paid_off() {
        let fid = FamilyId::new_v4();
        let owner = actor(Role::Owner, &[]);
        let kind = active_kind(None);
        let (mut active, _) = Loan::register_at(register_params(fid, owner), &kind, t0()).unwrap();
        assert_eq!(
            active.update_at(update_params(owner, LoanStatus::PaidOff), &kind, t0()),
            Err(DomainError::InvalidStatusTransition {
                from: LoanStatus::Active,
                to: LoanStatus::PaidOff,
            })
        );

        let mut paid_off = paid_off_loan(fid, kind.id());
        for target in [LoanStatus::Active, LoanStatus::Paused, LoanStatus::PaidOff] {
            assert_eq!(
                paid_off.update_at(update_params(owner, target), &kind, t0()),
                Err(DomainError::InvalidStatusTransition {
                    from: LoanStatus::PaidOff,
                    to: target,
                })
            );
        }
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
            Err(DomainError::LoanDeleted { loan_id: loan.id() })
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
            current_balance: NonNegativeMoney::new(dec!(7500.00), eur()).unwrap(),
            annual_interest_rate: AnnualInterestRate::from_percent_str("24.99").unwrap(),
            monthly_payment: PositiveMoney::new(dec!(250.00), eur()).unwrap(),
            next_payment_date: d(2026, 12, 15),
            opened_at: d(2025, 3, 1),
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
            expected_payoff_date: None,
            status,
        }
    }

    fn paid_off_loan(family_id: FamilyId, loan_kind_id: LoanKindId) -> Loan {
        Loan::reconstitute(LoanParams {
            id: LoanId::new_v4(),
            family_id,
            name: LoanName::try_new("Settled").unwrap(),
            lender: None,
            loan_kind_id,
            principal: PositiveMoney::new(dec!(1000.00), eur()).unwrap(),
            current_balance: NonNegativeMoney::new(dec!(0.00), eur()).unwrap(),
            annual_interest_rate: AnnualInterestRate::from_percent_str("5.00").unwrap(),
            monthly_payment: PositiveMoney::new(dec!(100.00), eur()).unwrap(),
            next_payment_date: d(2026, 12, 15),
            opened_at: d(2025, 3, 1),
            expected_payoff_date: None,
            status: LoanStatus::PaidOff,
            created_at: t0(),
            deleted_at: None,
        })
    }
}
