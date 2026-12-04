//! Text safety predicate shared by every validated display-text value object.

/// Rejects ASCII/Unicode control characters and Unicode BiDi formatting overrides
/// to prevent UI text spoofing and indirect prompt/delimiter injection.
pub(crate) fn is_safe_display_text(value: &str) -> bool {
    !value.chars().any(|c| c.is_control() || is_bidi_override(c))
}

const fn is_bidi_override(c: char) -> bool {
    matches!(
        c,
        '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{200E}' | '\u{200F}' | '\u{061C}'
    )
}
