//! `AccountBalanceSnapshot` entity and watermarked balance / forward-rebuild calculators.
//!
//! # Invariants enforced (`ADR-0006`, `ADR-0012`, `ADR-0015`):
//! - Every snapshot carries a time-ordered UUID v7 [`SnapshotId`], watermark `as_of`, and
//!   microsecond-normalized `computed_at` timestamp (`trunc_subsecs(6)`).
//! - `SNAP-W`: `S.closing_balance == A.opening_balance + Σ legs(A)` of rows with
//!   `occurred_at <= EOM(M)` visible at `S.as_of` (`created_at <= as_of` and not deleted by `as_of`).
//! - `derive_current_balance` evaluates terms (a) post-cutoff active, (b) backdated after `as_of`
//!   active, and (c) folded at `as_of` then deleted after `as_of`.
//! - `compute_snapshots_forward` rejects unclosed target months (`EOM(M) + WATERMARK_LAG >= now`).

use std::collections::BTreeMap;

use chrono::{DateTime, Duration, SubsecRound, Utc};
use serde::{Deserialize, Serialize};

use crate::{
    entities::PaymentAccount,
    errors::DomainError,
    events::DomainEvent,
    ports::LedgerMovement,
    value_objects::{AccountId, CurrencyCode, FamilyId, SignedMoney, SnapshotId, YearMonth},
};

const TIMESTAMPTZ_SUBSEC_DIGITS: u16 = 6;

/// Minimum lag after month-end before snapshotting (`5m` DSQL max tx + `1m` skew).
pub const WATERMARK_LAG: Duration = Duration::minutes(6);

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

/// Watermarked month-end closing balance snapshot for a [`PaymentAccount`].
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

#[derive(Clone, Copy)]
enum LegSign {
    Add,
    Subtract,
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

    #[must_use]
    pub fn as_of(&self) -> DateTime<Utc> {
        self.as_of
    }

    #[must_use]
    pub fn computed_at(&self) -> DateTime<Utc> {
        self.computed_at
    }

    /// Builds the [`DomainEvent::AccountBalanceSnapshotted`] event for this persisted snapshot.
    #[must_use]
    pub fn snapshotted_event(&self) -> DomainEvent {
        DomainEvent::AccountBalanceSnapshotted {
            family_id: self.family_id,
            account_id: self.account_id,
            snapshot_id: self.id,
            year_month: self.year_month,
            closing_balance: self.closing_balance.clone(),
            as_of: self.as_of,
            occurred_at: self.computed_at,
        }
    }
}

/// Rejects `month` unless `EOM(month) + WATERMARK_LAG < now` (`AC-19`, `D7`).
pub fn ensure_month_closed(month: YearMonth, now: DateTime<Utc>) -> Result<(), DomainError> {
    let cutoff = month.end_of_month_utc() + WATERMARK_LAG;
    if cutoff >= normalize_timestamp(now) {
        return Err(DomainError::MonthNotClosed { year_month: month });
    }
    Ok(())
}

/// Derives the exact current [`SignedMoney`] balance of `account` using `latest_snapshot` and the
/// watermark adjustment terms (a), (b), and (c) (`AC-09`–`AC-12`, `AC-15`–`AC-17`, `AC-21`).
pub fn derive_current_balance(
    account: &PaymentAccount,
    latest_snapshot: Option<&AccountBalanceSnapshot>,
    movements: &[LedgerMovement],
) -> Result<SignedMoney, DomainError> {
    let Some(snap) = latest_snapshot else {
        return derive_without_snapshot(account, movements);
    };
    validate_snapshot_against_account(account, snap)?;
    let cutoff = snap.year_month().end_of_month_utc();
    let as_of = snap.as_of();
    let mut balance = snap.closing_balance().clone();
    for movement in movements {
        if let Some(sign) = classify_balance_term(movement, cutoff, as_of) {
            balance = apply_movement(account.id(), balance, movement, sign)?;
        }
    }
    Ok(balance)
}

/// Computes watermarked [`AccountBalanceSnapshot`]s from `from_month` through `through_month`
/// from the full ledger visible at `as_of` (`AC-18`–`AC-20`, `D4`, `D6`, `D7`).
pub fn compute_snapshots_forward(
    account: &PaymentAccount,
    from_month: YearMonth,
    through_month: YearMonth,
    movements: &[LedgerMovement],
    as_of: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Result<(Vec<AccountBalanceSnapshot>, Vec<DomainEvent>), DomainError> {
    validate_forward_inputs(account, from_month, through_month, now)?;
    let norm_as_of = normalize_timestamp(as_of);
    let computed_at = normalize_timestamp(now);
    let deltas = bucket_visible_deltas(account, from_month, through_month, movements, norm_as_of)?;
    build_snapshots_in_range(
        account,
        from_month,
        through_month,
        &deltas,
        norm_as_of,
        computed_at,
    )
}

fn derive_without_snapshot(
    account: &PaymentAccount,
    movements: &[LedgerMovement],
) -> Result<SignedMoney, DomainError> {
    validate_currency(account.currency(), account.opening_balance().currency())?;
    let mut balance = account.opening_balance().clone();
    for movement in movements {
        if movement.deleted_at.is_none() {
            balance = apply_movement(account.id(), balance, movement, LegSign::Add)?;
        }
    }
    Ok(balance)
}

fn validate_snapshot_against_account(
    account: &PaymentAccount,
    snapshot: &AccountBalanceSnapshot,
) -> Result<(), DomainError> {
    if snapshot.account_id() != account.id() || snapshot.family_id() != account.family_id() {
        return Err(DomainError::InvariantViolation {
            message: "AccountBalanceSnapshot does not belong to the target PaymentAccount"
                .to_owned(),
        });
    }
    validate_currency(account.currency(), snapshot.closing_balance().currency())
}

fn classify_balance_term(
    movement: &LedgerMovement,
    cutoff: DateTime<Utc>,
    as_of: DateTime<Utc>,
) -> Option<LegSign> {
    let occurred = normalize_timestamp(movement.occurred_at);
    let created = normalize_timestamp(movement.created_at);
    let deleted = movement.deleted_at.map(normalize_timestamp);

    if occurred > cutoff && deleted.is_none() {
        return Some(LegSign::Add);
    }
    if occurred <= cutoff && created > as_of && deleted.is_none() {
        return Some(LegSign::Add);
    }
    if occurred <= cutoff && created <= as_of && deleted.is_some_and(|d| d > as_of) {
        return Some(LegSign::Subtract);
    }
    None
}

fn validate_forward_inputs(
    account: &PaymentAccount,
    from_month: YearMonth,
    through_month: YearMonth,
    now: DateTime<Utc>,
) -> Result<(), DomainError> {
    if from_month > through_month {
        return Err(DomainError::InvariantViolation {
            message: format!(
                "Snapshot rebuild start month ({from_month}) must not exceed end month ({through_month})"
            ),
        });
    }
    ensure_month_closed(through_month, now)?;
    validate_currency(account.currency(), account.opening_balance().currency())
}

fn bucket_visible_deltas(
    account: &PaymentAccount,
    from_month: YearMonth,
    through_month: YearMonth,
    movements: &[LedgerMovement],
    as_of: DateTime<Utc>,
) -> Result<BTreeMap<YearMonth, SignedMoney>, DomainError> {
    let from_eom = from_month.end_of_month_utc();
    let through_eom = through_month.end_of_month_utc();
    let mut deltas = BTreeMap::new();

    for movement in movements {
        let occurred = normalize_timestamp(movement.occurred_at);
        if occurred > through_eom || !is_visible_at(movement, as_of) {
            continue;
        }
        let bucket = if occurred <= from_eom {
            from_month
        } else {
            YearMonth::from_utc(occurred)?
        };
        let current = deltas
            .entry(bucket)
            .or_insert_with(|| SignedMoney::zero(account.currency().clone()));
        let updated = apply_movement(account.id(), current.clone(), movement, LegSign::Add)?;
        *current = updated;
    }
    Ok(deltas)
}

fn is_visible_at(movement: &LedgerMovement, as_of: DateTime<Utc>) -> bool {
    let created = normalize_timestamp(movement.created_at);
    let deleted = movement.deleted_at.map(normalize_timestamp);
    created <= as_of && deleted.is_none_or(|d| d > as_of)
}

fn build_snapshots_in_range(
    account: &PaymentAccount,
    from_month: YearMonth,
    through_month: YearMonth,
    deltas: &BTreeMap<YearMonth, SignedMoney>,
    as_of: DateTime<Utc>,
    computed_at: DateTime<Utc>,
) -> Result<(Vec<AccountBalanceSnapshot>, Vec<DomainEvent>), DomainError> {
    let mut running = account.opening_balance().clone();
    let mut snapshots = Vec::new();
    let mut events = Vec::new();
    let mut month = from_month;

    loop {
        if let Some(delta) = deltas.get(&month) {
            running = running.add(delta)?;
        }
        let snap = build_snapshot(account, month, running.clone(), as_of, computed_at);
        events.push(snap.snapshotted_event());
        snapshots.push(snap);
        if month == through_month {
            break;
        }
        month = month.next_month()?;
    }
    Ok((snapshots, events))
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

fn apply_movement(
    account_id: AccountId,
    mut balance: SignedMoney,
    movement: &LedgerMovement,
    sign: LegSign,
) -> Result<SignedMoney, DomainError> {
    if movement.source_account_id == Some(account_id) {
        let outflow =
            SignedMoney::new(movement.amount.amount(), movement.amount.currency().clone());
        balance = apply_signed(balance, &outflow, invert_sign(sign))?;
    }
    if movement.destination_account_id == Some(account_id) {
        let inflow_money = movement
            .destination_amount
            .as_ref()
            .unwrap_or(&movement.amount);
        let inflow = SignedMoney::new(inflow_money.amount(), inflow_money.currency().clone());
        balance = apply_signed(balance, &inflow, sign)?;
    }
    Ok(balance)
}

fn apply_signed(
    balance: SignedMoney,
    delta: &SignedMoney,
    sign: LegSign,
) -> Result<SignedMoney, DomainError> {
    match sign {
        LegSign::Add => balance.add(delta),
        LegSign::Subtract => balance.sub(delta),
    }
}

const fn invert_sign(sign: LegSign) -> LegSign {
    match sign {
        LegSign::Add => LegSign::Subtract,
        LegSign::Subtract => LegSign::Add,
    }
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
            as_of: Utc.with_ymd_and_hms(2026, 11, 1, 0, 4, 0).unwrap(),
            computed_at: Utc.with_ymd_and_hms(2026, 11, 1, 0, 10, 0).unwrap(),
        })
    }

    #[test]
    fn reconstitute_truncates_as_of_and_computed_at_to_microseconds() {
        let family_id = FamilyId::new_v4();
        let account_id = AccountId::new_v4();
        let ts_with_nanos = Utc
            .with_ymd_and_hms(2026, 11, 1, 0, 10, 0)
            .unwrap()
            .checked_add_signed(Duration::nanoseconds(123_456_789))
            .unwrap();
        let snap = AccountBalanceSnapshot::reconstitute(AccountBalanceSnapshotParams {
            id: SnapshotId::now_v7(),
            account_id,
            family_id,
            year_month: YearMonth::from_ym(2026, 10).unwrap(),
            closing_balance: SignedMoney::new(dec!(100.00), currency("USD")),
            as_of: ts_with_nanos,
            computed_at: ts_with_nanos,
        });
        assert_eq!(snap.as_of().timestamp_subsec_nanos(), 123_456_000);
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

        let ts = Utc.with_ymd_and_hms(2026, 11, 2, 12, 0, 0).unwrap();
        let eur_expense = LedgerMovement {
            occurred_at: ts,
            created_at: ts,
            deleted_at: None,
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
        let ts = Utc.with_ymd_and_hms(2026, 11, 2, 12, 0, 0).unwrap();
        let inflow = LedgerMovement {
            occurred_at: ts,
            created_at: ts,
            deleted_at: None,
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
    fn compute_snapshots_forward_rejects_reversed_month_range() {
        let family_id = FamilyId::new_v4();
        let account_id = AccountId::new_v4();
        let account = sample_account(family_id, account_id, "USD", dec!(100.00));
        let oct = YearMonth::from_ym(2026, 10).unwrap();
        let nov = YearMonth::from_ym(2026, 11).unwrap();
        let as_of = Utc.with_ymd_and_hms(2026, 12, 1, 0, 4, 0).unwrap();
        let now = Utc.with_ymd_and_hms(2026, 12, 1, 0, 10, 0).unwrap();

        assert!(matches!(
            compute_snapshots_forward(&account, nov, oct, &[], as_of, now),
            Err(DomainError::InvariantViolation { .. })
        ));
    }
}
