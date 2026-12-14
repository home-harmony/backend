//! Value objects of the Recurring Payments context (`RC-02`).

use nutype::nutype;
use serde::{Deserialize, Serialize};

use super::errors::RecurringError;

/// Recurring payment display name: trimmed, `1..=200` chars, control / BiDi safe.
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
pub struct RecurringName(String);

/// Free-text notes: trimmed, at most 1000 chars. Empty after trimming means "no notes", which
/// [`RecurringNotes::parse_optional`] turns into `None`.
#[nutype(
    sanitize(trim),
    validate(not_empty, len_char_max = 1000),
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
pub struct RecurringNotes(String);

impl RecurringNotes {
    /// `None` and blank text become `None`; anything else must be a valid note (`RC-02`).
    pub fn parse_optional(raw: Option<String>) -> Result<Option<Self>, RecurringError> {
        match raw {
            Some(text) if !text.trim().is_empty() => {
                Self::try_new(text)
                    .map(Some)
                    .map_err(|err| RecurringError::InvalidRecurringNotes {
                        reason: err.to_string(),
                    })
            }
            _ => Ok(None),
        }
    }
}

/// What a recurring payment is for. Wire / DB values are lower case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecurringKind {
    Utility,
    Subscription,
    /// May be linked to a loan (ADR-0010).
    Insurance,
    Rent,
    Other,
}

impl RecurringKind {
    /// Wire / DB value.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Utility => "utility",
            Self::Subscription => "subscription",
            Self::Insurance => "insurance",
            Self::Rent => "rent",
            Self::Other => "other",
        }
    }

    /// Parses the wire / DB value; `None` for anything else.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "utility" => Some(Self::Utility),
            "subscription" => Some(Self::Subscription),
            "insurance" => Some(Self::Insurance),
            "rent" => Some(Self::Rent),
            "other" => Some(Self::Other),
            _ => None,
        }
    }
}
