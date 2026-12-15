//! Value objects of the Future Planning context (`SG-02`, `SG-06`, `SG-15`, `SG-26`).

use std::fmt;

use nutype::nutype;
use serde::{Deserialize, Serialize};

use super::errors::PlanningError;

/// Savings goal display name: trimmed, `1..=200` Unicode chars, control/BiDi safe (`SG-02`).
#[nutype(
    sanitize(trim),
    validate(
        not_empty,
        len_char_max = 200,
        predicate = crate::shared_kernel::text::is_safe_display_text
    ),
    derive(
        Debug,
        Clone,
        PartialEq,
        Eq,
        Hash,
        AsRef,
        Display,
        Into,
        Serialize,
        Deserialize
    )
)]
pub struct GoalName(String);

impl GoalName {
    /// Returns the inner string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.as_ref()
    }
}

/// Savings goal icon identifier: trimmed, `1..=50` Unicode chars, control/BiDi safe (`SG-06`).
#[nutype(
    sanitize(trim),
    validate(
        not_empty,
        len_char_max = 50,
        predicate = crate::shared_kernel::text::is_safe_display_text
    ),
    derive(
        Debug,
        Clone,
        PartialEq,
        Eq,
        Hash,
        AsRef,
        Display,
        Into,
        Serialize,
        Deserialize
    )
)]
pub struct GoalIcon(String);

impl GoalIcon {
    /// Returns the inner string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.as_ref()
    }
}

/// Contribution note: trimmed, `1..=200` Unicode chars (`SG-15`). Empty after trim becomes `None`.
#[nutype(
    sanitize(trim),
    validate(not_empty, len_char_max = 200),
    derive(
        Debug,
        Clone,
        PartialEq,
        Eq,
        Hash,
        AsRef,
        Display,
        Into,
        Serialize,
        Deserialize
    )
)]
pub struct ContributionNote(String);

impl ContributionNote {
    /// Returns the inner string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.as_ref()
    }

    /// `None` and blank text become `None`; anything else must be a valid note (`SG-15`).
    pub fn parse_optional(raw: Option<String>) -> Result<Option<Self>, PlanningError> {
        match raw {
            Some(text) if !text.trim().is_empty() => Self::try_new(text).map(Some).map_err(|err| {
                PlanningError::InvalidContributionNote {
                    reason: err.to_string(),
                }
            }),
            _ => Ok(None),
        }
    }
}

/// Stored lifecycle status of a [`super::SavingsGoal`] (`S6-P0-11`, `SG-08`, `SG-09`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalStatus {
    InProgress,
    Achieved,
    Cancelled,
}

impl GoalStatus {
    /// Wire / DB value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InProgress => "in_progress",
            Self::Achieved => "achieved",
            Self::Cancelled => "cancelled",
        }
    }

    /// Parses the wire / DB value; `None` for anything else.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "in_progress" => Some(Self::InProgress),
            "achieved" => Some(Self::Achieved),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }
}

impl fmt::Display for GoalStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Computed savings pace of a goal on read (`SG-26`, `SG-27`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalPace {
    OnTrack,
    Behind,
    NoTargetDate,
    Achieved,
}

impl GoalPace {
    /// Wire value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OnTrack => "on_track",
            Self::Behind => "behind",
            Self::NoTargetDate => "no_target_date",
            Self::Achieved => "achieved",
        }
    }
}

impl fmt::Display for GoalPace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
