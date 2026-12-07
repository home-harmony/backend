//! `PaymentAccount` aggregate root — manages family payment instruments and ownership RBAC.
//!
//! # Invariants enforced:
//! - Registration requires `Permission::ManageOwnAccounts`; only `Role::Owner` may register an
//!   account on behalf of another member (`owner_member_id != caller_member_id`).
//! - `credit_limit` is permitted only when `kind == AccountKind::CreditCard`, and is strictly
//!   positive (`PositiveMoney`): "no limit" is `None`, never `Some(0)` (`AC-22`).
//! - `opening_balance` and `credit_limit` currencies must match the account's `currency`.
//! - Soft-deleted accounts (`deleted_at.is_some()`) cannot be updated or deleted again.
//! - Updating or soft-deleting requires `Role::Owner` or the account owner with
//!   `Permission::ManageOwnAccounts`; neither operation emits domain events.
//! - Viewing requires `Permission::ViewAllAccounts` or being the account owner with
//!   `Permission::ManageOwnAccounts`.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::value_objects::{AccountKind, AccountName, BankName, LastFour};
use crate::{
    errors::DomainError,
    events::DomainEvent,
    shared_kernel::{
        authz::{DomainAction, Permission, Role},
        currency_code::CurrencyCode,
        hex_color::HexColor,
        ids::{AccountId, FamilyId, MemberId},
        positive_money::PositiveMoney,
        signed_money::SignedMoney,
    },
};

/// Parameters for registering a new [`PaymentAccount`].
#[derive(Debug, Clone)]
pub struct RegisterAccountParams {
    pub family_id: FamilyId,
    pub caller_member_id: MemberId,
    pub caller_role: Role,
    pub caller_permissions: Vec<Permission>,
    pub owner_member_id: MemberId,
    pub name: AccountName,
    pub kind: AccountKind,
    pub currency: CurrencyCode,
    pub opening_balance: SignedMoney,
    pub credit_limit: Option<PositiveMoney>,
    pub last_four: Option<LastFour>,
    pub bank_name: Option<BankName>,
    pub color: Option<HexColor>,
    pub included_in_budget: bool,
}

/// Parameters for updating mutable metadata on an active [`PaymentAccount`].
#[derive(Debug, Clone)]
pub struct UpdateAccountParams {
    pub caller_member_id: MemberId,
    pub caller_role: Role,
    pub caller_permissions: Vec<Permission>,
    pub name: AccountName,
    pub credit_limit: Option<PositiveMoney>,
    pub last_four: Option<LastFour>,
    pub bank_name: Option<BankName>,
    pub color: Option<HexColor>,
    pub included_in_budget: bool,
}

/// Parameters for reconstituting a persisted [`PaymentAccount`] aggregate.
#[derive(Debug, Clone)]
pub struct PaymentAccountParams {
    pub id: AccountId,
    pub family_id: FamilyId,
    pub owner_member_id: MemberId,
    pub name: AccountName,
    pub kind: AccountKind,
    pub currency: CurrencyCode,
    pub opening_balance: SignedMoney,
    pub credit_limit: Option<PositiveMoney>,
    pub last_four: Option<LastFour>,
    pub bank_name: Option<BankName>,
    pub color: Option<HexColor>,
    pub included_in_budget: bool,
    pub created_at: DateTime<Utc>,
    pub deleted_at: Option<DateTime<Utc>>,
}

/// The `PaymentAccount` aggregate root.
///
/// Represents a family payment instrument (credit card, debit card, cash wallet,
/// or bank account) scoped to one [`FamilyId`] and owned by one [`MemberId`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaymentAccount {
    /// UUID v4 — random PK, avoids write hotspots on Aurora DSQL.
    id: AccountId,
    family_id: FamilyId,
    owner_member_id: MemberId,
    name: AccountName,
    kind: AccountKind,
    currency: CurrencyCode,
    opening_balance: SignedMoney,
    credit_limit: Option<PositiveMoney>,
    last_four: Option<LastFour>,
    bank_name: Option<BankName>,
    color: Option<HexColor>,
    included_in_budget: bool,
    created_at: DateTime<Utc>,
    /// Soft-delete timestamp. `None` means the account is active.
    deleted_at: Option<DateTime<Utc>>,
}

impl PaymentAccount {
    /// Reconstitutes a `PaymentAccount` aggregate from persisted state.
    #[must_use]
    pub fn reconstitute(params: PaymentAccountParams) -> Self {
        Self {
            id: params.id,
            family_id: params.family_id,
            owner_member_id: params.owner_member_id,
            name: params.name,
            kind: params.kind,
            currency: params.currency,
            opening_balance: params.opening_balance,
            credit_limit: params.credit_limit,
            last_four: params.last_four,
            bank_name: params.bank_name,
            color: params.color,
            included_in_budget: params.included_in_budget,
            created_at: params.created_at,
            deleted_at: params.deleted_at,
        }
    }

    /// Registers a new `PaymentAccount` using `Utc::now()` as its creation timestamp.
    pub fn register(
        params: RegisterAccountParams,
    ) -> Result<(Self, Vec<DomainEvent>), DomainError> {
        Self::register_at(params, Utc::now())
    }

    /// Registers a new `PaymentAccount` at an explicit timestamp `now`.
    pub fn register_at(
        params: RegisterAccountParams,
        now: DateTime<Utc>,
    ) -> Result<(Self, Vec<DomainEvent>), DomainError> {
        authorize_registration(
            params.caller_member_id,
            params.caller_role,
            &params.caller_permissions,
            params.owner_member_id,
        )?;
        validate_credit_limit(params.kind, &params.currency, params.credit_limit.as_ref())?;
        validate_currency(&params.currency, params.opening_balance.currency())?;

        let id = AccountId::new_v4();
        let event = build_registered_event(
            params.family_id,
            id,
            params.owner_member_id,
            params.kind,
            &params.currency,
            now,
        );
        let account = build_account(id, params, now);
        Ok((account, vec![event]))
    }

    /// Updates mutable account metadata while preserving immutable identity and balance fields.
    pub fn update_details(
        &mut self,
        params: UpdateAccountParams,
    ) -> Result<Vec<DomainEvent>, DomainError> {
        self.ensure_active()?;
        self.authorize_mutation(
            params.caller_member_id,
            params.caller_role,
            &params.caller_permissions,
        )?;
        validate_credit_limit(self.kind, &self.currency, params.credit_limit.as_ref())?;

        self.name = params.name;
        self.credit_limit = params.credit_limit;
        self.last_four = params.last_four;
        self.bank_name = params.bank_name;
        self.color = params.color;
        self.included_in_budget = params.included_in_budget;
        Ok(Vec::new())
    }

    /// Soft-deletes this account using `Utc::now()` as its deletion timestamp.
    pub fn soft_delete(
        &mut self,
        caller_member_id: MemberId,
        caller_role: Role,
        caller_permissions: &[Permission],
    ) -> Result<Vec<DomainEvent>, DomainError> {
        self.soft_delete_at(
            caller_member_id,
            caller_role,
            caller_permissions,
            Utc::now(),
        )
    }

    /// Soft-deletes this account at an explicit timestamp `now`.
    pub fn soft_delete_at(
        &mut self,
        caller_member_id: MemberId,
        caller_role: Role,
        caller_permissions: &[Permission],
        now: DateTime<Utc>,
    ) -> Result<Vec<DomainEvent>, DomainError> {
        self.ensure_active()?;
        self.authorize_mutation(caller_member_id, caller_role, caller_permissions)?;
        self.deleted_at = Some(now);
        Ok(Vec::new())
    }

    /// Returns `true` if the caller may view this account.
    #[must_use]
    pub fn can_view(
        &self,
        caller_member_id: MemberId,
        caller_role: Role,
        caller_permissions: &[Permission],
    ) -> bool {
        caller_role.has_permission(caller_permissions, Permission::ViewAllAccounts)
            || (caller_member_id == self.owner_member_id
                && caller_role.has_permission(caller_permissions, Permission::ManageOwnAccounts))
    }

    /// Asserts that the caller may view this account, returning [`DomainError::InsufficientRole`] otherwise.
    pub fn assert_can_view(
        &self,
        caller_member_id: MemberId,
        caller_role: Role,
        caller_permissions: &[Permission],
    ) -> Result<(), DomainError> {
        if self.can_view(caller_member_id, caller_role, caller_permissions) {
            return Ok(());
        }
        Err(DomainError::InsufficientRole { role: caller_role })
    }

    #[must_use]
    pub fn id(&self) -> AccountId {
        self.id
    }

    #[must_use]
    pub fn family_id(&self) -> FamilyId {
        self.family_id
    }

    #[must_use]
    pub fn owner_member_id(&self) -> MemberId {
        self.owner_member_id
    }

    #[must_use]
    pub fn name(&self) -> &AccountName {
        &self.name
    }

    #[must_use]
    pub fn kind(&self) -> AccountKind {
        self.kind
    }

    #[must_use]
    pub fn currency(&self) -> &CurrencyCode {
        &self.currency
    }

    #[must_use]
    pub fn opening_balance(&self) -> &SignedMoney {
        &self.opening_balance
    }

    #[must_use]
    pub fn credit_limit(&self) -> Option<&PositiveMoney> {
        self.credit_limit.as_ref()
    }

    #[must_use]
    pub fn last_four(&self) -> Option<&LastFour> {
        self.last_four.as_ref()
    }

    #[must_use]
    pub fn bank_name(&self) -> Option<&BankName> {
        self.bank_name.as_ref()
    }

    #[must_use]
    pub fn color(&self) -> Option<&HexColor> {
        self.color.as_ref()
    }

    #[must_use]
    pub fn included_in_budget(&self) -> bool {
        self.included_in_budget
    }

    #[must_use]
    pub fn created_at(&self) -> DateTime<Utc> {
        self.created_at
    }

    #[must_use]
    pub fn deleted_at(&self) -> Option<DateTime<Utc>> {
        self.deleted_at
    }

    #[must_use]
    pub fn is_deleted(&self) -> bool {
        self.deleted_at.is_some()
    }

    fn ensure_active(&self) -> Result<(), DomainError> {
        if self.deleted_at.is_some() {
            return Err(DomainError::AccountDeleted {
                account_id: self.id,
            });
        }
        Ok(())
    }

    fn authorize_mutation(
        &self,
        caller_member_id: MemberId,
        caller_role: Role,
        caller_permissions: &[Permission],
    ) -> Result<(), DomainError> {
        let is_owner = caller_role == Role::Owner;
        let is_own_manager = caller_member_id == self.owner_member_id
            && caller_role.has_permission(caller_permissions, Permission::ManageOwnAccounts);
        if is_owner || is_own_manager {
            return Ok(());
        }
        Err(DomainError::InsufficientRole { role: caller_role })
    }
}

fn authorize_registration(
    caller_member_id: MemberId,
    caller_role: Role,
    caller_permissions: &[Permission],
    owner_member_id: MemberId,
) -> Result<(), DomainError> {
    caller_role.assert_can_perform(
        caller_permissions,
        DomainAction::Permission(Permission::ManageOwnAccounts),
    )?;
    if owner_member_id != caller_member_id && caller_role != Role::Owner {
        return Err(DomainError::InsufficientRole { role: caller_role });
    }
    Ok(())
}

fn validate_credit_limit(
    kind: AccountKind,
    expected_currency: &CurrencyCode,
    credit_limit: Option<&PositiveMoney>,
) -> Result<(), DomainError> {
    let Some(limit) = credit_limit else {
        return Ok(());
    };
    if kind != AccountKind::CreditCard {
        return Err(DomainError::CreditLimitNotAllowed { kind });
    }
    validate_currency(expected_currency, limit.currency())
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

fn build_registered_event(
    family_id: FamilyId,
    account_id: AccountId,
    owner_member_id: MemberId,
    kind: AccountKind,
    currency: &CurrencyCode,
    occurred_at: DateTime<Utc>,
) -> DomainEvent {
    DomainEvent::AccountRegistered {
        family_id,
        account_id,
        owner_member_id,
        kind,
        currency: currency.clone(),
        occurred_at,
    }
}

fn build_account(
    id: AccountId,
    params: RegisterAccountParams,
    now: DateTime<Utc>,
) -> PaymentAccount {
    PaymentAccount {
        id,
        family_id: params.family_id,
        owner_member_id: params.owner_member_id,
        name: params.name,
        kind: params.kind,
        currency: params.currency,
        opening_balance: params.opening_balance,
        credit_limit: params.credit_limit,
        last_four: params.last_four,
        bank_name: params.bank_name,
        color: params.color,
        included_in_budget: params.included_in_budget,
        created_at: now,
        deleted_at: None,
    }
}
