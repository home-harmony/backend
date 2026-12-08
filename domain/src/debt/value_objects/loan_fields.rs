//! Validated text value objects for `Loan` and `LoanKind` (`VO-19`, `VO-20`, `VO-21`).

use nutype::nutype;

/// Validated loan display name (`1..=200` trimmed Unicode chars, control/BiDi safe).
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
pub struct LoanName(String);

impl LoanName {
    /// Returns the inner string slice.
    pub fn as_str(&self) -> &str {
        self.as_ref()
    }
}

/// Validated lender or financial institution name (`1..=200` trimmed Unicode chars, control/BiDi safe).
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
pub struct LenderName(String);

impl LenderName {
    /// Returns the inner string slice.
    pub fn as_str(&self) -> &str {
        self.as_ref()
    }
}

/// Validated loan kind display name (`1..=200` trimmed Unicode chars, control/BiDi safe).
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
pub struct LoanKindName(String);

impl LoanKindName {
    /// Returns the inner string slice.
    pub fn as_str(&self) -> &str {
        self.as_ref()
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loan_name_trims_and_enforces_bounds_and_hygiene() {
        assert_eq!(
            LoanName::try_new("  Mortgage  ").unwrap().as_str(),
            "Mortgage"
        );
        assert_eq!(
            LoanName::try_new("a".repeat(200)).unwrap().as_str().len(),
            200
        );
        assert!(matches!(
            LoanName::try_new("   "),
            Err(LoanNameError::NotEmptyViolated)
        ));
        assert!(matches!(
            LoanName::try_new("a".repeat(201)),
            Err(LoanNameError::LenCharMaxViolated)
        ));
        assert!(matches!(
            LoanName::try_new("Car\u{202E}loan"),
            Err(LoanNameError::PredicateViolated)
        ));
    }

    #[test]
    fn lender_name_trims_and_enforces_bounds_and_hygiene() {
        assert_eq!(LenderName::try_new("  maib  ").unwrap().as_str(), "maib");
        assert_eq!(
            LenderName::try_new("b".repeat(200)).unwrap().as_str().len(),
            200
        );
        assert!(matches!(
            LenderName::try_new(""),
            Err(LenderNameError::NotEmptyViolated)
        ));
        assert!(matches!(
            LenderName::try_new("b".repeat(201)),
            Err(LenderNameError::LenCharMaxViolated)
        ));
        assert!(matches!(
            LenderName::try_new("Bank\nCorp"),
            Err(LenderNameError::PredicateViolated)
        ));
    }

    #[test]
    fn loan_kind_name_trims_and_enforces_bounds_and_hygiene() {
        assert_eq!(
            LoanKindName::try_new("  Credit Prima Casa  ")
                .unwrap()
                .as_str(),
            "Credit Prima Casa"
        );
        assert_eq!(
            LoanKindName::try_new("c".repeat(200))
                .unwrap()
                .as_str()
                .len(),
            200
        );
        assert!(matches!(
            LoanKindName::try_new(""),
            Err(LoanKindNameError::NotEmptyViolated)
        ));
        assert!(matches!(
            LoanKindName::try_new("c".repeat(201)),
            Err(LoanKindNameError::LenCharMaxViolated)
        ));
        assert!(matches!(
            LoanKindName::try_new("Kind\0"),
            Err(LoanKindNameError::PredicateViolated)
        ));
    }
}
