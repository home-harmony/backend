//! Schedule of a recurring payment: frequency, due day, anchor month (`S6-P0-6`, `RC-06..09`).
//!
//! Pure functions only; the aggregate calls them with the dates it is given.

use chrono::{Datelike, Months, NaiveDate};
use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Deserialize, Serialize};

use super::errors::RecurringError;
use crate::errors::DomainError;
use crate::shared_kernel::money::{NonNegativeMoney, PositiveMoney};

/// Highest numeric due day; later days are written as [`DueDay::Last`] (`RC-06`).
pub const MAX_DUE_DAY: u8 = 28;

/// How often a recurring payment falls due. Wire / DB values are lower case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaymentFrequency {
    Monthly,
    Quarterly,
    Annual,
    /// No schedule: `next_due_date` is always `None` and the monthly share is `0`.
    Irregular,
}

impl PaymentFrequency {
    /// Wire / DB value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Monthly => "monthly",
            Self::Quarterly => "quarterly",
            Self::Annual => "annual",
            Self::Irregular => "irregular",
        }
    }

    /// Parses the wire / DB value.
    pub fn parse(value: &str) -> Result<Self, RecurringError> {
        match value {
            "monthly" => Ok(Self::Monthly),
            "quarterly" => Ok(Self::Quarterly),
            "annual" => Ok(Self::Annual),
            "irregular" => Ok(Self::Irregular),
            other => Err(RecurringError::InvalidRecurringSchedule {
                reason: format!("unknown frequency '{other}'"),
            }),
        }
    }

    /// Months between two due dates; `None` for [`Self::Irregular`].
    const fn period_months(self) -> Option<u32> {
        match self {
            Self::Monthly => Some(1),
            Self::Quarterly => Some(3),
            Self::Annual => Some(12),
            Self::Irregular => None,
        }
    }
}

/// Day of the month a payment falls due: `1..=28`, or the last day of the month.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DueDay {
    Day(u8),
    Last,
}

impl DueDay {
    fn in_month(self, year: i32, month: u32) -> Option<NaiveDate> {
        match self {
            Self::Day(day) => NaiveDate::from_ymd_opt(year, month, u32::from(day)),
            Self::Last => last_day_of_month(year, month),
        }
    }
}

/// Validated schedule configuration: `anchor_month` is set for quarterly and annual items only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FrequencyConfig {
    due_day: DueDay,
    anchor_month: Option<u8>,
}

impl FrequencyConfig {
    #[must_use]
    pub const fn due_day(&self) -> DueDay {
        self.due_day
    }

    #[must_use]
    pub const fn anchor_month(&self) -> Option<u8> {
        self.anchor_month
    }

    /// The stored / wire form, e.g. `{"due_day": 15}` or `{"due_day": "last", "anchor_month": 2}`.
    #[must_use]
    pub fn to_raw(&self) -> RawFrequencyConfig {
        RawFrequencyConfig {
            due_day: Some(match self.due_day {
                DueDay::Day(day) => RawDueDay::Number(i64::from(day)),
                DueDay::Last => RawDueDay::Text("last".to_owned()),
            }),
            anchor_month: self.anchor_month.map(i64::from),
        }
    }
}

/// `due_day` as it arrives on the wire or from `frequency_config JSONB`: a number or a string.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RawDueDay {
    Number(i64),
    Text(String),
}

/// Unvalidated `frequency_config` (wire body / JSONB). [`Schedule::try_new`] validates it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawFrequencyConfig {
    #[serde(default)]
    pub due_day: Option<RawDueDay>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_month: Option<i64>,
}

/// A frequency with its validated configuration (`RC-06`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Schedule {
    frequency: PaymentFrequency,
    config: Option<FrequencyConfig>,
}

impl Schedule {
    /// Validates `(frequency, frequency_config)`: monthly needs a due day and no anchor month;
    /// quarterly and annual need both; irregular takes no configuration at all (`RC-06`).
    pub fn try_new(
        frequency: PaymentFrequency,
        raw: Option<RawFrequencyConfig>,
    ) -> Result<Self, DomainError> {
        let config = match (frequency, raw) {
            (PaymentFrequency::Irregular, None) => None,
            (PaymentFrequency::Irregular, Some(_)) => {
                return Err(schedule_error(
                    "an irregular item takes no frequency_config",
                ));
            }
            (_, None) => {
                return Err(schedule_error(
                    "frequency_config is required for this frequency",
                ));
            }
            (frequency, Some(raw)) => Some(validate_config(frequency, raw)?),
        };
        Ok(Self { frequency, config })
    }

    /// Rebuilds a schedule read back from storage, where `'{}'` stands for "no configuration".
    pub fn from_stored(
        frequency: PaymentFrequency,
        raw: RawFrequencyConfig,
    ) -> Result<Self, DomainError> {
        let raw = (raw != RawFrequencyConfig::default()).then_some(raw);
        Self::try_new(frequency, raw)
    }

    #[must_use]
    pub const fn frequency(&self) -> PaymentFrequency {
        self.frequency
    }

    #[must_use]
    pub const fn config(&self) -> Option<FrequencyConfig> {
        self.config
    }

    fn is_due_month(&self, month: u32) -> bool {
        match (self.frequency, self.config.and_then(|c| c.anchor_month)) {
            (PaymentFrequency::Monthly, _) => true,
            (PaymentFrequency::Quarterly, Some(anchor)) => {
                (month + 12 - u32::from(anchor)).is_multiple_of(3)
            }
            (PaymentFrequency::Annual, Some(anchor)) => month == u32::from(anchor),
            _ => false,
        }
    }
}

/// The earliest due date `>= date`; `None` for an irregular schedule (`RC-07`).
#[must_use]
pub fn first_due_date_on_or_after(schedule: &Schedule, date: NaiveDate) -> Option<NaiveDate> {
    let config = schedule.config?;
    let first_of_month = date.with_day(1)?;
    // Every schedule has a due month within any 13 consecutive months.
    (0..=13u32)
        .filter_map(|offset| first_of_month.checked_add_months(Months::new(offset)))
        .filter(|month_start| schedule.is_due_month(month_start.month()))
        .filter_map(|month_start| {
            config
                .due_day
                .in_month(month_start.year(), month_start.month())
        })
        .find(|candidate| *candidate >= date)
}

/// The next due date strictly after `current`: one period later, anchored to the schedule (the
/// due day is re-resolved in each month, so a month-end item never sticks at `28`) (`RC-08`).
#[must_use]
pub fn advance_due_date(schedule: &Schedule, current: NaiveDate) -> Option<NaiveDate> {
    schedule.frequency.period_months()?;
    let next_month = current.with_day(1)?.checked_add_months(Months::new(1))?;
    first_due_date_on_or_after(schedule, next_month)
}

/// Monthly share of an amount on a schedule: monthly `amount`, quarterly `amount / 3`, annual
/// `amount / 12`, irregular `0`; rounded half-even to 2 decimal places (`RC-09`, ADR-0005).
pub fn monthly_share_of(
    amount: &PositiveMoney,
    frequency: PaymentFrequency,
) -> Result<NonNegativeMoney, DomainError> {
    let share = match frequency.period_months() {
        Some(months) => amount.amount().checked_div(Decimal::from(months)).ok_or(
            DomainError::ArithmeticOverflow {
                operation: "monthly share division",
            },
        )?,
        None => Decimal::ZERO,
    };
    let rounded = share.round_dp_with_strategy(2, RoundingStrategy::MidpointNearestEven);
    let mut two_places = rounded;
    two_places.rescale(2);
    NonNegativeMoney::new(two_places, amount.currency().clone())
}

fn validate_config(
    frequency: PaymentFrequency,
    raw: RawFrequencyConfig,
) -> Result<FrequencyConfig, DomainError> {
    let due_day = match raw.due_day {
        Some(RawDueDay::Number(day)) if (1..=i64::from(MAX_DUE_DAY)).contains(&day) => {
            DueDay::Day(u8::try_from(day).map_err(|_| schedule_error("due_day out of range"))?)
        }
        Some(RawDueDay::Text(text)) if text == "last" => DueDay::Last,
        Some(_) => return Err(schedule_error("due_day must be 1..28 or \"last\"")),
        None => return Err(schedule_error("due_day is required")),
    };
    let anchor_month = match (frequency, raw.anchor_month) {
        (PaymentFrequency::Monthly, None) => None,
        (PaymentFrequency::Monthly, Some(_)) => {
            return Err(schedule_error("a monthly item takes no anchor_month"));
        }
        (_, Some(month)) if (1..=12).contains(&month) => {
            Some(u8::try_from(month).map_err(|_| schedule_error("anchor_month out of range"))?)
        }
        (_, Some(_)) => return Err(schedule_error("anchor_month must be 1..12")),
        (_, None) => {
            return Err(schedule_error(
                "anchor_month is required for this frequency",
            ));
        }
    };
    Ok(FrequencyConfig {
        due_day,
        anchor_month,
    })
}

fn last_day_of_month(year: i32, month: u32) -> Option<NaiveDate> {
    NaiveDate::from_ymd_opt(year, month, 1)?
        .checked_add_months(Months::new(1))?
        .pred_opt()
}

fn schedule_error(reason: &str) -> DomainError {
    RecurringError::InvalidRecurringSchedule {
        reason: reason.to_owned(),
    }
    .into()
}
