//! `Transaction` aggregate root — immutable double-entry ledger movements and idempotency verification.
//!
//! # Invariants enforced:
//! - Every transaction leg carries strictly positive money (`PositiveMoney > 0`).
//! - `occurred_at` is normalized to microsecond precision (`trunc_subsecs(6)`) so
//!   PostgreSQL/Aurora DSQL `TIMESTAMPTZ` values round-trip identically on idempotent replays.
//! - Recording requires `DomainAction::RecordTransactions`; callers without
//!   `Permission::RecordAnyTransaction` may reference only accounts they own (`LD-12`).
//! - Referenced accounts and categories must be active (`deleted_at == None`, `LD-11`).
//! - `Income` requires `CategoryKind::Income`; `Expense` requires `CategoryKind::Expense`;
//!   `Transfer` and `CashWithdrawal` accept `None` or `Some(CategoryKind::Transfer)` (`LD-05`).
//! - `Transfer` and `CashWithdrawal` require distinct accounts (`LD-06`) and enforce
//!   same-currency / cross-currency `destination_amount` matching (`LD-08`, `LD-09`).
//! - `CashWithdrawal` requires a non-`Cash` source account and a `Cash` destination account (`LD-07`).
//! - Cross-currency movements expose pure `implied_rate` and `fx_spread` calculations (`LD-10`).
//! - Idempotent replay verifies exact normalized payload equality (`LD-18`).

use std::collections::BTreeMap;

use chrono::{DateTime, SubsecRound, Utc};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    entities::Category,
    errors::DomainError,
    events::DomainEvent,
    ports::AccountAccess,
    value_objects::{
        AccountId, AccountKind, CategoryId, CategoryKind, CurrencyCode, DomainAction, FamilyId,
        MemberId, Permission, PositiveMoney, Role, SignedMoney, Tag, TransactionDescription,
        TransactionId, TransactionKind,
    },
};

const REVERSAL_IDEMPOTENCY_DOMAIN: &[u8] = b"home-harmony:reversal-idempotency:v1:";
const TIMESTAMPTZ_SUBSEC_DIGITS: u16 = 6;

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
}

/// Parameters for recording an external [`TransactionKind::Income`] inflow.
#[derive(Debug, Clone)]
pub struct RecordIncomeParams<'a> {
    pub family_id: FamilyId,
    pub caller_member_id: MemberId,
    pub caller_role: Role,
    pub caller_permissions: &'a [Permission],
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
    pub caller_member_id: MemberId,
    pub caller_role: Role,
    pub caller_permissions: &'a [Permission],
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
    pub caller_member_id: MemberId,
    pub caller_role: Role,
    pub caller_permissions: &'a [Permission],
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

/// Normalized request payload fields compared during idempotent replay verification (`LD-18`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransactionIdempotencyPayload {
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
    tags: Vec<Tag>,
    description: Option<TransactionDescription>,
    occurred_at: DateTime<Utc>,
    created_at: DateTime<Utc>,
    idempotency_key: Uuid,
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
        authorize_account_recording(
            params.caller_member_id,
            params.caller_role,
            params.caller_permissions,
            params.destination_account,
        )?;
        ensure_account_active(params.destination_account)?;
        let category_id = validate_required_category(params.category, CategoryKind::Income)?;
        validate_currency(&params.destination_account.currency, params.amount.currency())?;

        Ok(build_recorded_transaction(RecordedSpec {
            family_id: params.family_id,
            recorded_by: params.caller_member_id,
            kind: TransactionKind::Income,
            amount: params.amount,
            destination_amount: None,
            source_account_id: None,
            destination_account_id: Some(params.destination_account.account_id),
            category_id: Some(category_id),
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
        authorize_account_recording(
            params.caller_member_id,
            params.caller_role,
            params.caller_permissions,
            params.source_account,
        )?;
        ensure_account_active(params.source_account)?;
        let category_id = validate_required_category(params.category, CategoryKind::Expense)?;
        validate_currency(&params.source_account.currency, params.amount.currency())?;

        Ok(build_recorded_transaction(RecordedSpec {
            family_id: params.family_id,
            recorded_by: params.caller_member_id,
            kind: TransactionKind::Expense,
            amount: params.amount,
            destination_amount: None,
            source_account_id: Some(params.source_account.account_id),
            destination_account_id: None,
            category_id: Some(category_id),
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

    #[must_use]
    pub fn is_deleted(&self) -> bool {
        self.deleted_at.is_some()
    }

    fn matches_idempotency_payload(&self, candidate: &TransactionIdempotencyPayload) -> bool {
        self.kind == candidate.kind
            && self.amount == candidate.amount
            && self.destination_amount == candidate.destination_amount
            && self.source_account_id == candidate.source_account_id
            && self.destination_account_id == candidate.destination_account_id
            && self.category_id == candidate.category_id
            && self.tags == candidate.tags
            && self.description == candidate.description
            && normalize_timestamp(self.occurred_at) == normalize_timestamp(candidate.occurred_at)
    }
}

/// Deterministically derives an RFC 9562 UUID v8 reversal idempotency key domain-separated
/// by `family_id` from a client amendment `key` (`LD-18`).
#[must_use]
pub fn derive_reversal_idempotency_key(family_id: FamilyId, key: Uuid) -> Uuid {
    let mut hasher = Sha256::new();
    hasher.update(REVERSAL_IDEMPOTENCY_DOMAIN);
    hasher.update(family_id.as_uuid().as_bytes());
    hasher.update(key.as_bytes());
    let digest = hasher.finalize();

    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Uuid::from_bytes(bytes)
}

fn record_two_account_movement(
    params: RecordTransferParams<'_>,
    kind: TransactionKind,
    require_cash_withdrawal: bool,
    now: DateTime<Utc>,
) -> Result<(Transaction, Vec<DomainEvent>), DomainError> {
    validate_transfer_accounts(&params, require_cash_withdrawal)?;
    let category_id = validate_optional_transfer_category(params.category)?;
    validate_transfer_amounts(
        &params.source_account.currency,
        &params.destination_account.currency,
        &params.amount,
        params.destination_amount.as_ref(),
    )?;

    Ok(build_recorded_transaction(RecordedSpec {
        family_id: params.family_id,
        recorded_by: params.caller_member_id,
        kind,
        amount: params.amount,
        destination_amount: params.destination_amount,
        source_account_id: Some(params.source_account.account_id),
        destination_account_id: Some(params.destination_account.account_id),
        category_id,
        tags: params.tags,
        description: params.description,
        occurred_at: params.occurred_at,
        created_at: now,
        idempotency_key: params.idempotency_key,
    }))
}

fn validate_transfer_accounts(
    params: &RecordTransferParams<'_>,
    require_cash_withdrawal: bool,
) -> Result<(), DomainError> {
    authorize_account_recording(
        params.caller_member_id,
        params.caller_role,
        params.caller_permissions,
        params.source_account,
    )?;
    authorize_account_recording(
        params.caller_member_id,
        params.caller_role,
        params.caller_permissions,
        params.destination_account,
    )?;
    ensure_account_active(params.source_account)?;
    ensure_account_active(params.destination_account)?;
    ensure_distinct_accounts(
        params.source_account.account_id,
        params.destination_account.account_id,
    )?;
    if require_cash_withdrawal {
        ensure_cash_withdrawal_kinds(params.source_account.kind, params.destination_account.kind)?;
    }
    Ok(())
}

fn authorize_account_recording(
    caller_member_id: MemberId,
    caller_role: Role,
    caller_permissions: &[Permission],
    account: &AccountAccess,
) -> Result<(), DomainError> {
    caller_role.assert_can_perform(caller_permissions, DomainAction::RecordTransactions)?;
    if caller_role.has_permission(caller_permissions, Permission::RecordAnyTransaction) {
        return Ok(());
    }
    if account.owner_member_id == caller_member_id {
        return Ok(());
    }
    Err(DomainError::InsufficientRole { role: caller_role })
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
    Err(DomainError::InvalidCashWithdrawalAccounts)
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
            return Err(DomainError::SameCurrencyDestinationForbidden);
        }
        return Ok(());
    }
    let Some(dest_amount) = destination_amount else {
        return Err(DomainError::CrossCurrencyDestinationRequired);
    };
    validate_currency(destination_currency, dest_amount.currency())
}

fn validate_currency(
    expected: &CurrencyCode,
    actual: &CurrencyCode,
) -> Result<(), DomainError> {
    if actual != expected {
        return Err(DomainError::CurrencyMismatch {
            expected: expected.clone(),
            actual: actual.clone(),
        });
    }
    Ok(())
}

fn build_recorded_transaction(spec: RecordedSpec) -> (Transaction, Vec<DomainEvent>) {
    let id = TransactionId::now_v7();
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
        amendment_of_id: None,
        tags: spec.tags,
        description: spec.description,
        occurred_at,
        created_at: normalize_timestamp(spec.created_at),
        idempotency_key: spec.idempotency_key,
        deleted_at: None,
    };
    (transaction, vec![event])
}

fn build_recorded_event(
    transaction_id: TransactionId,
    spec: &RecordedSpec,
    occurred_at: DateTime<Utc>,
) -> DomainEvent {
    DomainEvent::TransactionRecorded {
        family_id: spec.family_id,
        transaction_id,
        recorded_by: spec.recorded_by,
        kind: spec.kind,
        amount: spec.amount.clone(),
        destination_amount: spec.destination_amount.clone(),
        source_account_id: spec.source_account_id,
        destination_account_id: spec.destination_account_id,
        category_id: spec.category_id,
        amendment_of_id: None,
        occurred_at,
    }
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
}
