//! `AccountBalanceSnapshot` entity and pure derived balance / month-end snapshot calculators.
//!
//! # Invariants enforced (`ADR-0006`, `ADR-0012`, `ADR-0015`):
//! - Every snapshot carries a time-ordered UUID v7 [`SnapshotId`] and microsecond-normalized
//!   `computed_at` timestamp (`trunc_subsecs(6)`) matching PostgreSQL/Aurora DSQL `TIMESTAMPTZ`.
//! - Balance derivation folds active [`LedgerMovement`]s on top of either the latest snapshot's
//!   `closing_balance` (skipping movements `<= snapshot.year_month().end_of_month_utc()`) or the
//!   account's `opening_balance` when no snapshot exists.
//! - Outflows subtract `movement.amount`; inflows add `movement.destination_amount` when present
//!   (cross-currency transfers and reversals) or `movement.amount` otherwise.
//! - Snapshot derivation verifies matching `account_id`, `family_id`, currency, and strict
//!   chronological ordering (`prior.year_month() < target_month`) while excluding movements after
//!   `target_month.end_of_month_utc()`.

use chrono::{DateTime, SubsecRound, Utc};
use serde::{Deserialize, Serialize};

use crate::{
    entities::PaymentAccount,
    errors::DomainError,
    events::DomainEvent,
    ports::LedgerMovement,
    value_objects::{AccountId, CurrencyCode, FamilyId, SignedMoney, SnapshotId, YearMonth},
};

const TIMESTAMPTZ_SUBSEC_DIGITS: u16 = 6;

/// Parameters for reconstituting a persisted [`AccountBalanceSnapshot`].
#[derive(Debug, Clone)]
pub struct AccountBalanceSnapshotParams {
    pub id: SnapshotId,
    pub account_id: AccountId,
    pub family_id: FamilyId,
    pub year_month: YearMonth,
    pub closing_balance: SignedMoney,
    pub computed_at: DateTime<Utc>,
}

/// Immutable month-end closing balance snapshot for a [`PaymentAccount`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountBalanceSnapshot {
    /// UUID v7 — time-ordered PK for sequential Aurora DSQL writes.
    id: SnapshotId,
    account_id: AccountId,
    family_id: FamilyId,
    year_month: YearMonth,
    closing_balance: SignedMoney,
    computed_at: DateTime<Utc>,
}

impl AccountBalanceSnapshot {
    /// Reconstitutes an `AccountBalanceSnapshot` from persisted state.
    #[must_use]
    pub fn reconstitute(params: AccountBalanceSnapshotParams) -> Self {
        Self {
            id: params.id,
            account_id: params.account_id,
            family_id: params.family_id,
            year_month: params.year_month,
            closing_balance: params.closing_balance,
            computed_at: normalize_timestamp(params.computed_at),
        }
    }

    #[must_use]
    pub fn id(&self) -> SnapshotId {
        self.id
    }

    #[must_use]
    pub fn account_id(&self) -> AccountId {
        self.account_id
    }

    #[must_use]
    pub fn family_id(&self) -> FamilyId {
        self.family_id
    }

    #[must_use]
    pub fn year_month(&self) -> YearMonth {
        self.year_month
    }

    #[must_use]
    pub fn closing_balance(&self) -> &SignedMoney {
        &self.closing_balance
    }

    #[must_use]
    pub fn computed_at(&self) -> DateTime<Utc> {
        self.computed_at
    }
}

/// Derives the current [`SignedMoney`] balance of `account` from `latest_snapshot` (or
/// `account.opening_balance()` if `None`) plus all active `movements` strictly after the snapshot
/// month-end cutoff (`AC-09`–`AC-13`).
pub fn derive_current_balance(
    account: &PaymentAccount,
    latest_snapshot: Option<&AccountBalanceSnapshot>,
    movements: &[LedgerMovement],
) -> Result<SignedMoney, DomainError> {
    let (initial_balance, after_exclusive) =
        resolve_starting_balance(account, latest_snapshot, None)?;
    fold_movements(
        account.id(),
        initial_balance,
        after_exclusive,
        None,
        movements,
    )
}

/// Computes an immutable month-end [`AccountBalanceSnapshot`] for `target_month` together with its
/// [`DomainEvent::AccountBalanceSnapshotted`] event (`AC-14`).
pub fn compute_month_end_snapshot(
    account: &PaymentAccount,
    prior_snapshot: Option<&AccountBalanceSnapshot>,
    target_month: YearMonth,
    movements: &[LedgerMovement],
    now: DateTime<Utc>,
) -> Result<(AccountBalanceSnapshot, Vec<DomainEvent>), DomainError> {
    let (initial_balance, after_exclusive) =
        resolve_starting_balance(account, prior_snapshot, Some(target_month))?;
    let through_inclusive = Some(target_month.end_of_month_utc());
    let closing_balance = fold_movements(
        account.id(),
        initial_balance,
        after_exclusive,
        through_inclusive,
        movements,
    )?;
    let computed_at = normalize_timestamp(now);
    let snapshot = build_snapshot(account, target_month, closing_balance.clone(), computed_at);
    let event = build_snapshotted_event(account, target_month, closing_balance, computed_at);
    Ok((snapshot, vec![event]))
}

fn resolve_starting_balance(
    account: &PaymentAccount,
    snapshot: Option<&AccountBalanceSnapshot>,
    target_month: Option<YearMonth>,
) -> Result<(SignedMoney, Option<DateTime<Utc>>), DomainError> {
    let Some(snap) = snapshot else {
        validate_currency(account.currency(), account.opening_balance().currency())?;
        return Ok((account.opening_balance().clone(), None));
    };
    validate_snapshot_owner(account, snap)?;
    if let Some(target) = target_month {
        validate_prior_month(snap.year_month(), target)?;
    }
    validate_currency(account.currency(), snap.closing_balance().currency())?;
    Ok((
        snap.closing_balance().clone(),
        Some(snap.year_month().end_of_month_utc()),
    ))
}

fn validate_snapshot_owner(
    account: &PaymentAccount,
    snapshot: &AccountBalanceSnapshot,
) -> Result<(), DomainError> {
    if snapshot.account_id() != account.id() || snapshot.family_id() != account.family_id() {
        return Err(DomainError::InvariantViolation {
            message: "AccountBalanceSnapshot does not belong to the target PaymentAccount"
                .to_owned(),
        });
    }
    Ok(())
}

fn validate_prior_month(prior: YearMonth, target: YearMonth) -> Result<(), DomainError> {
    if prior >= target {
        return Err(DomainError::InvariantViolation {
            message: format!("Prior snapshot month ({prior}) must precede target month ({target})"),
        });
    }
    Ok(())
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

fn fold_movements(
    account_id: AccountId,
    initial_balance: SignedMoney,
    after_exclusive: Option<DateTime<Utc>>,
    through_inclusive: Option<DateTime<Utc>>,
    movements: &[LedgerMovement],
) -> Result<SignedMoney, DomainError> {
    let mut balance = initial_balance;
    for movement in movements {
        if is_outside_window(movement.occurred_at, after_exclusive, through_inclusive) {
            continue;
        }
        balance = apply_movement(account_id, balance, movement)?;
    }
    Ok(balance)
}

fn is_outside_window(
    occurred_at: DateTime<Utc>,
    after_exclusive: Option<DateTime<Utc>>,
    through_inclusive: Option<DateTime<Utc>>,
) -> bool {
    let before_or_at_start = after_exclusive.is_some_and(|cutoff| occurred_at <= cutoff);
    let after_end = through_inclusive.is_some_and(|cutoff| occurred_at > cutoff);
    before_or_at_start || after_end
}

fn apply_movement(
    account_id: AccountId,
    mut balance: SignedMoney,
    movement: &LedgerMovement,
) -> Result<SignedMoney, DomainError> {
    if movement.source_account_id == Some(account_id) {
        let outflow =
            SignedMoney::new(movement.amount.amount(), movement.amount.currency().clone());
        balance = balance.sub(&outflow)?;
    }
    if movement.destination_account_id == Some(account_id) {
        let inflow_money = movement
            .destination_amount
            .as_ref()
            .unwrap_or(&movement.amount);
        let inflow = SignedMoney::new(inflow_money.amount(), inflow_money.currency().clone());
        balance = balance.add(&inflow)?;
    }
    Ok(balance)
}

fn build_snapshot(
    account: &PaymentAccount,
    year_month: YearMonth,
    closing_balance: SignedMoney,
    computed_at: DateTime<Utc>,
) -> AccountBalanceSnapshot {
    AccountBalanceSnapshot {
        id: SnapshotId::now_v7(),
        account_id: account.id(),
        family_id: account.family_id(),
        year_month,
        closing_balance,
        computed_at,
    }
}

fn build_snapshotted_event(
    account: &PaymentAccount,
    year_month: YearMonth,
    closing_balance: SignedMoney,
    occurred_at: DateTime<Utc>,
) -> DomainEvent {
    DomainEvent::AccountBalanceSnapshotted {
        family_id: account.family_id(),
        account_id: account.id(),
        year_month,
        closing_balance,
        occurred_at,
    }
}

fn normalize_timestamp(ts: DateTime<Utc>) -> DateTime<Utc> {
    ts.trunc_subsecs(TIMESTAMPTZ_SUBSEC_DIGITS)
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;

    use super::*;
    use crate::{
        entities::PaymentAccountParams,
        value_objects::{AccountKind, AccountName, MemberId, PositiveMoney},
    };

    fn currency(code: &str) -> CurrencyCode {
        CurrencyCode::try_new(code).unwrap()
    }

    fn sample_account(
        family_id: FamilyId,
        account_id: AccountId,
        code: &str,
        opening: Decimal,
    ) -> PaymentAccount {
        let cur = currency(code);
        PaymentAccount::reconstitute(PaymentAccountParams {
            id: account_id,
            family_id,
            owner_member_id: MemberId::new_v4(),
            name: AccountName::try_new("Checking").unwrap(),
            kind: AccountKind::BankAccount,
            currency: cur.clone(),
            opening_balance: SignedMoney::new(opening, cur),
            credit_limit: None,
            last_four: None,
            bank_name: None,
            color: None,
            included_in_budget: true,
            created_at: Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap(),
            deleted_at: None,
        })
    }

    fn sample_snapshot(
        family_id: FamilyId,
        account_id: AccountId,
        ym: &str,
        closing: Decimal,
        code: &str,
    ) -> AccountBalanceSnapshot {
        AccountBalanceSnapshot::reconstitute(AccountBalanceSnapshotParams {
            id: SnapshotId::now_v7(),
            account_id,
            family_id,
            year_month: YearMonth::try_new(ym).unwrap(),
            closing_balance: SignedMoney::new(closing, currency(code)),
            computed_at: Utc.with_ymd_and_hms(2026, 11, 1, 0, 5, 0).unwrap(),
        })
    }

    #[test]
    fn reconstitute_truncates_computed_at_to_microseconds() {
        let family_id = FamilyId::new_v4();
        let account_id = AccountId::new_v4();
        let ts_with_nanos = Utc
            .with_ymd_and_hms(2026, 11, 1, 0, 5, 0)
            .unwrap()
            .checked_add_signed(chrono::Duration::nanoseconds(123_456_789))
            .unwrap();
        let snap = AccountBalanceSnapshot::reconstitute(AccountBalanceSnapshotParams {
            id: SnapshotId::now_v7(),
            account_id,
            family_id,
            year_month: YearMonth::from_ym(2026, 10).unwrap(),
            closing_balance: SignedMoney::new(dec!(100.00), currency("USD")),
            computed_at: ts_with_nanos,
        });
        assert_eq!(snap.computed_at().timestamp_subsec_nanos(), 123_456_000);
    }

    #[test]
    fn derive_rejects_snapshot_belonging_to_different_account_or_family() {
        let family_id = FamilyId::new_v4();
        let account_id = AccountId::new_v4();
        let account = sample_account(family_id, account_id, "USD", dec!(100.00));

        let wrong_account =
            sample_snapshot(family_id, AccountId::new_v4(), "2026-10", dec!(50), "USD");
        assert!(matches!(
            derive_current_balance(&account, Some(&wrong_account), &[]),
            Err(DomainError::InvariantViolation { .. })
        ));

        let wrong_family =
            sample_snapshot(FamilyId::new_v4(), account_id, "2026-10", dec!(50), "USD");
        assert!(matches!(
            derive_current_balance(&account, Some(&wrong_family), &[]),
            Err(DomainError::InvariantViolation { .. })
        ));
    }

    #[test]
    fn derive_rejects_snapshot_currency_mismatch_and_movement_currency_mismatch() {
        let family_id = FamilyId::new_v4();
        let account_id = AccountId::new_v4();
        let account = sample_account(family_id, account_id, "USD", dec!(100.00));

        let eur_snap = sample_snapshot(family_id, account_id, "2026-10", dec!(50), "EUR");
        assert!(matches!(
            derive_current_balance(&account, Some(&eur_snap), &[]),
            Err(DomainError::CurrencyMismatch { .. })
        ));

        let eur_expense = LedgerMovement {
            occurred_at: Utc.with_ymd_and_hms(2026, 11, 2, 12, 0, 0).unwrap(),
            source_account_id: Some(account_id),
            destination_account_id: None,
            amount: PositiveMoney::new(dec!(10.00), currency("EUR")).unwrap(),
            destination_amount: None,
        };
        assert!(matches!(
            derive_current_balance(&account, None, &[eur_expense]),
            Err(DomainError::CurrencyMismatch { .. })
        ));
    }

    #[test]
    fn derive_propagates_arithmetic_overflow() {
        let family_id = FamilyId::new_v4();
        let account_id = AccountId::new_v4();
        let account = sample_account(family_id, account_id, "USD", Decimal::MAX);
        let inflow = LedgerMovement {
            occurred_at: Utc.with_ymd_and_hms(2026, 11, 2, 12, 0, 0).unwrap(),
            source_account_id: None,
            destination_account_id: Some(account_id),
            amount: PositiveMoney::new(dec!(1.00), currency("USD")).unwrap(),
            destination_amount: None,
        };
        assert!(matches!(
            derive_current_balance(&account, None, &[inflow]),
            Err(DomainError::ArithmeticOverflow { .. })
        ));
    }

    #[test]
    fn compute_snapshot_rejects_non_preceding_prior_month() {
        let family_id = FamilyId::new_v4();
        let account_id = AccountId::new_v4();
        let account = sample_account(family_id, account_id, "USD", dec!(100.00));
        let same_month = sample_snapshot(family_id, account_id, "2026-11", dec!(100.00), "USD");
        let later_month = sample_snapshot(family_id, account_id, "2026-12", dec!(100.00), "USD");
        let target = YearMonth::from_ym(2026, 11).unwrap();
        let now = Utc.with_ymd_and_hms(2026, 12, 1, 0, 0, 0).unwrap();

        assert!(matches!(
            compute_month_end_snapshot(&account, Some(&same_month), target, &[], now),
            Err(DomainError::InvariantViolation { .. })
        ));
        assert!(matches!(
            compute_month_end_snapshot(&account, Some(&later_month), target, &[], now),
            Err(DomainError::InvariantViolation { .. })
        ));
    }
}
