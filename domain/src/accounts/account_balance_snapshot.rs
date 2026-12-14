//! `AccountBalanceSnapshot` entity and the pure watermarked balance / snapshot calculators.
//!
//! # Invariants enforced (`ADR-0006` rev. 2026-12-02, `ADR-0012`, `ADR-0015`):
//! - **SNAP-W**: a snapshot of month `M` taken at watermark `as_of` equals
//!   `opening_balance + Σ legs of rows dated <= EOM(M) that were visible at as_of`, where a row is
//!   visible at `w` if `created_at <= w AND (deleted_at IS NULL OR deleted_at > w)`. A snapshot is
//!   never wrong, only possibly behind.
//! - The current balance is exact whether or not snapshots are up to date:
//!   `S.closing + (a) active rows dated > EOM + (b) active rows dated <= EOM created after as_of
//!   − (c) rows dated <= EOM created by as_of and deleted after as_of` (`AC-12`, `AC-15`–`AC-17`).
//! - Snapshots are rebuilt from the full ledger, never by applying deltas, so a rebuild is
//!   deterministic, order-independent and idempotent (`AC-18`, `AC-20`).
//! - A month is snapshotted only once `EOM(M) + WATERMARK_LAG < now` (`AC-19`).
//! - Outflows subtract `amount`; inflows add `destination_amount` when present (cross-currency
//!   legs and reversals) or `amount` otherwise, always in the account's native currency (`AC-21`).

use chrono::{DateTime, SubsecRound, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

use super::{errors::AccountsError, payment_account::PaymentAccount, ports::LedgerMovement};
use crate::{
    errors::DomainError,
    events::DomainEvent,
    shared_kernel::{
        currency_code::CurrencyCode,
        ids::{AccountId, FamilyId, SnapshotId},
        money::SignedMoney,
        year_month::YearMonth,
    },
};

/// Minimum distance between a month end and `now` before that month may be snapshotted, and
/// between `as_of` and `now` for any snapshot. Covers Aurora DSQL's 5-minute maximum transaction
/// duration plus one minute of clock skew, so every row with `created_at <= as_of` has either
/// committed or failed (ADR-0006, `D2`).
pub const WATERMARK_LAG: TimeDelta = TimeDelta::minutes(6);

const TIMESTAMPTZ_SUBSEC_DIGITS: u16 = 6;

/// Parameters for reconstituting a persisted [`AccountBalanceSnapshot`].
#[derive(Debug, Clone)]
pub struct AccountBalanceSnapshotParams {
    pub id: SnapshotId,
    pub account_id: AccountId,
    pub family_id: FamilyId,
    pub year_month: YearMonth,
    pub closing_balance: SignedMoney,
    pub as_of: DateTime<Utc>,
    pub computed_at: DateTime<Utc>,
}

/// Watermarked month-end closing balance of a [`PaymentAccount`]: a cache of the ledger as it
/// stood at `as_of`, not a period close.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountBalanceSnapshot {
    /// UUID v7 — time-ordered PK for sequential Aurora DSQL writes.
    id: SnapshotId,
    account_id: AccountId,
    family_id: FamilyId,
    year_month: YearMonth,
    closing_balance: SignedMoney,
    as_of: DateTime<Utc>,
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
            as_of: normalize_timestamp(params.as_of),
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

    /// Watermark: the snapshot includes exactly the rows visible at this instant (SNAP-W).
    #[must_use]
    pub fn as_of(&self) -> DateTime<Utc> {
        self.as_of
    }

    #[must_use]
    pub fn computed_at(&self) -> DateTime<Utc> {
        self.computed_at
    }

    /// The `AccountBalanceSnapshotted` event describing this (persisted) snapshot (`R6`).
    #[must_use]
    pub fn snapshotted_event(&self) -> DomainEvent {
        DomainEvent::Accounts(super::AccountsEvent::AccountBalanceSnapshotted {
            family_id: self.family_id,
            account_id: self.account_id,
            snapshot_id: self.id,
            year_month: self.year_month,
            closing_balance: self.closing_balance.clone(),
            as_of: self.as_of,
            occurred_at: self.computed_at,
        })
    }
}

/// Derives the exact current [`SignedMoney`] balance of `account` with the watermark formula
/// (ADR-0006): from `account.opening_balance()` plus every active movement when no snapshot
/// exists, otherwise from `latest_snapshot` plus terms (a) and (b) minus term (c).
pub fn derive_current_balance(
    account: &PaymentAccount,
    latest_snapshot: Option<&AccountBalanceSnapshot>,
    movements: &[LedgerMovement],
) -> Result<SignedMoney, DomainError> {
    let Some(snapshot) = latest_snapshot else {
        validate_currency(account.currency(), account.opening_balance().currency())?;
        let active = movements.iter().filter(|m| m.deleted_at.is_none());
        return fold_legs(account.id(), account.opening_balance().clone(), active);
    };
    validate_snapshot_owner(account, snapshot)?;
    validate_currency(account.currency(), snapshot.closing_balance().currency())?;
    let cutoff = snapshot.year_month().end_of_month_utc();
    let as_of = snapshot.as_of();
    let added = movements
        .iter()
        .filter(|m| is_added_after_snapshot(m, cutoff, as_of));
    let balance = fold_legs(account.id(), snapshot.closing_balance().clone(), added)?;
    let removed = movements
        .iter()
        .filter(|m| is_removed_after_snapshot(m, cutoff, as_of));
    let removed_sum = fold_legs(
        account.id(),
        SignedMoney::zero(account.currency().clone()),
        removed,
    )?;
    balance.sub(&removed_sum)
}

/// Computes one watermarked [`AccountBalanceSnapshot`] per month from `from_month` through
/// `through_month` from the full ledger (`D4`), plus one `AccountBalanceSnapshotted` event each.
///
/// `movements` may arrive in any order and may include rows that are not visible at `as_of`;
/// those are ignored. Fails with [`AccountsError::MonthNotClosed`] unless
/// `EOM(through_month) + WATERMARK_LAG < now` (`AC-19`).
pub fn compute_snapshots_forward(
    account: &PaymentAccount,
    from_month: YearMonth,
    through_month: YearMonth,
    movements: &[LedgerMovement],
    as_of: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<(Vec<AccountBalanceSnapshot>, Vec<DomainEvent>), DomainError> {
    ensure_month_closed(through_month, now)?;
    validate_month_range(from_month, through_month)?;
    validate_currency(account.currency(), account.opening_balance().currency())?;
    let as_of = normalize_timestamp(as_of);
    let computed_at = normalize_timestamp(now);
    let visible: Vec<&LedgerMovement> = movements
        .iter()
        .filter(|m| is_visible_at(m, as_of))
        .collect();
    let mut snapshots = Vec::new();
    for month in months_inclusive(from_month, through_month) {
        let cutoff = month.end_of_month_utc();
        let in_month = visible.iter().copied().filter(|m| m.occurred_at <= cutoff);
        let closing = fold_legs(account.id(), account.opening_balance().clone(), in_month)?;
        snapshots.push(build_snapshot(account, month, closing, as_of, computed_at));
    }
    let events = snapshots
        .iter()
        .map(AccountBalanceSnapshot::snapshotted_event)
        .collect();
    Ok((snapshots, events))
}

/// Fails with [`AccountsError::MonthNotClosed`] unless `EOM(month) + WATERMARK_LAG < now` (`D7`).
pub fn ensure_month_closed(month: YearMonth, now: DateTime<Utc>) -> Result<(), DomainError> {
    if month.end_of_month_utc() + WATERMARK_LAG < now {
        return Ok(());
    }
    Err(DomainError::Accounts(AccountsError::MonthNotClosed {
        year_month: month,
    }))
}

/// Term (a): active and dated after the snapshot month; term (b): active, dated inside it, and
/// created after the watermark (backdated, not yet folded in).
fn is_added_after_snapshot(
    movement: &LedgerMovement,
    cutoff: DateTime<Utc>,
    as_of: DateTime<Utc>,
) -> bool {
    movement.deleted_at.is_none() && (movement.occurred_at > cutoff || movement.created_at > as_of)
}

/// Term (c): dated inside the snapshot month, folded in (`created_at <= as_of`), deleted since.
fn is_removed_after_snapshot(
    movement: &LedgerMovement,
    cutoff: DateTime<Utc>,
    as_of: DateTime<Utc>,
) -> bool {
    movement.occurred_at <= cutoff
        && movement.created_at <= as_of
        && movement.deleted_at.is_some_and(|deleted| deleted > as_of)
}

fn is_visible_at(movement: &LedgerMovement, as_of: DateTime<Utc>) -> bool {
    movement.created_at <= as_of && movement.deleted_at.is_none_or(|deleted| deleted > as_of)
}

fn months_inclusive(from: YearMonth, through: YearMonth) -> impl Iterator<Item = YearMonth> {
    std::iter::successors(Some(from), move |month| {
        month.next().filter(|next| *next <= through)
    })
}

fn validate_month_range(from: YearMonth, through: YearMonth) -> Result<(), DomainError> {
    if from > through {
        return Err(DomainError::InvariantViolation {
            message: format!("Snapshot range start ({from}) is after its end ({through})"),
        });
    }
    Ok(())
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

fn validate_currency(expected: &CurrencyCode, actual: &CurrencyCode) -> Result<(), DomainError> {
    if actual != expected {
        return Err(DomainError::CurrencyMismatch {
            expected: expected.clone(),
            actual: actual.clone(),
        });
    }
    Ok(())
}

fn fold_legs<'a>(
    account_id: AccountId,
    initial_balance: SignedMoney,
    movements: impl Iterator<Item = &'a LedgerMovement>,
) -> Result<SignedMoney, DomainError> {
    let mut balance = initial_balance;
    for movement in movements {
        balance = apply_movement(account_id, balance, movement)?;
    }
    Ok(balance)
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
    as_of: DateTime<Utc>,
    computed_at: DateTime<Utc>,
) -> AccountBalanceSnapshot {
    AccountBalanceSnapshot {
        id: SnapshotId::now_v7(),
        account_id: account.id(),
        family_id: account.family_id(),
        year_month,
        closing_balance,
        as_of,
        computed_at,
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
        accounts::{
            payment_account::PaymentAccountParams,
            value_objects::{AccountKind, AccountName},
        },
        shared_kernel::{ids::MemberId, money::PositiveMoney},
    };

    fn currency(code: &str) -> CurrencyCode {
        CurrencyCode::try_new(code).unwrap()
    }

    fn ts(y: i32, m: u32, d: u32, h: u32, min: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(y, m, d, h, min, 0).unwrap()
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
            created_at: ts(2026, 1, 1, 0, 0),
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
            as_of: ts(2026, 11, 1, 0, 4),
            computed_at: ts(2026, 11, 1, 0, 10),
        })
    }

    fn movement(account_id: AccountId, at: DateTime<Utc>, amount: Decimal) -> LedgerMovement {
        LedgerMovement {
            occurred_at: at,
            created_at: at,
            deleted_at: None,
            source_account_id: None,
            destination_account_id: Some(account_id),
            amount: PositiveMoney::new(amount, currency("USD")).unwrap(),
            destination_amount: None,
        }
    }

    #[test]
    fn reconstitute_truncates_timestamps_to_microseconds() {
        let base = ts(2026, 11, 1, 0, 5) + chrono::Duration::nanoseconds(123_456_789);
        let snap = AccountBalanceSnapshot::reconstitute(AccountBalanceSnapshotParams {
            id: SnapshotId::now_v7(),
            account_id: AccountId::new_v4(),
            family_id: FamilyId::new_v4(),
            year_month: YearMonth::from_ym(2026, 10).unwrap(),
            closing_balance: SignedMoney::new(dec!(100.00), currency("USD")),
            as_of: base,
            computed_at: base,
        });
        assert_eq!(snap.computed_at().timestamp_subsec_nanos(), 123_456_000);
        assert_eq!(snap.as_of().timestamp_subsec_nanos(), 123_456_000);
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

        let mut eur_expense = movement(account_id, ts(2026, 11, 2, 12, 0), dec!(10.00));
        eur_expense.amount = PositiveMoney::new(dec!(10.00), currency("EUR")).unwrap();
        assert!(matches!(
            derive_current_balance(&account, None, &[eur_expense]),
            Err(DomainError::CurrencyMismatch { .. })
        ));
    }

    #[test]
    fn derive_propagates_arithmetic_overflow() {
        let account_id = AccountId::new_v4();
        let account = sample_account(FamilyId::new_v4(), account_id, "USD", Decimal::MAX);
        let inflow = movement(account_id, ts(2026, 11, 2, 12, 0), dec!(1.00));
        assert!(matches!(
            derive_current_balance(&account, None, &[inflow]),
            Err(DomainError::ArithmeticOverflow { .. })
        ));
    }

    #[test]
    fn compute_forward_rejects_reversed_month_range() {
        let account = sample_account(FamilyId::new_v4(), AccountId::new_v4(), "USD", dec!(0));
        let result = compute_snapshots_forward(
            &account,
            YearMonth::from_ym(2026, 11).unwrap(),
            YearMonth::from_ym(2026, 10).unwrap(),
            &[],
            ts(2026, 12, 1, 0, 4),
            ts(2026, 12, 1, 0, 10),
        );
        assert!(matches!(
            result,
            Err(DomainError::InvariantViolation { .. })
        ));
    }

    #[test]
    fn compute_forward_spans_year_boundary_with_running_totals() {
        let account_id = AccountId::new_v4();
        let account = sample_account(FamilyId::new_v4(), account_id, "USD", dec!(10));
        let movements = [
            movement(account_id, ts(2026, 12, 15, 0, 0), dec!(5)),
            movement(account_id, ts(2027, 1, 15, 0, 0), dec!(7)),
        ];
        let (snaps, events) = compute_snapshots_forward(
            &account,
            YearMonth::from_ym(2026, 12).unwrap(),
            YearMonth::from_ym(2027, 1).unwrap(),
            &movements,
            ts(2027, 2, 1, 0, 0),
            ts(2027, 2, 1, 0, 10),
        )
        .unwrap();
        let closings: Vec<Decimal> = snaps.iter().map(|s| s.closing_balance().amount()).collect();
        assert_eq!(closings, vec![dec!(15), dec!(22)]);
        assert_eq!(events.len(), 2);
    }
}
