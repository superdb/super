//! Unicode normalization form C as Go's golang.org/x/text/unicode/norm
//! does it: stream-safe (UAX #15), so a run of more than 30 non-starters
//! is broken by U+034F COMBINING GRAPHEME JOINER.

use std::borrow::Cow;

use unicode_normalization::{is_nfc_stream_safe_quick, IsNormalized, UnicodeNormalization};

/// `s` in stream-safe NFC, as Go's `norm.NFC.String`.
pub fn nfc(s: &str) -> Cow<'_, str> {
    match is_nfc_stream_safe_quick(s.chars()) {
        IsNormalized::Yes => Cow::Borrowed(s),
        _ => Cow::Owned(s.chars().stream_safe().nfc().collect()),
    }
}

#[cfg(test)]
mod tests {
    use super::nfc;

    #[test]
    fn stream_safe() {
        // Go inserts a CGJ after each 30 non-starters.
        let s = format!("a{}", "\u{301}".repeat(61));
        let want = format!(
            "\u{e1}{}\u{34f}{}\u{34f}\u{301}",
            "\u{301}".repeat(29),
            "\u{301}".repeat(30),
        );
        assert_eq!(nfc(&s), want);
        assert_eq!(nfc("e\u{301}"), "\u{e9}");
        assert!(matches!(nfc("plain"), std::borrow::Cow::Borrowed(_)));
    }
}
