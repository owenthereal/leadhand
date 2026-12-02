//! Visible escapes for text a person reads, separate from JSON and stored state.

use std::borrow::Cow;
use std::fmt::Write as _;

use crate::wire::PyStr;

/// Makes terminal controls and bidirectional overrides visible, borrowing unchanged text.
pub fn shown(text: &str) -> Cow<'_, str> {
    if !text.chars().any(escaped) {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if escaped(c) {
            let cp = u32::from(c);
            if cp <= 0x7f {
                write!(out, "\\x{cp:02x}").expect("writing a string cannot fail");
            } else {
                write!(out, "\\u{{{cp:x}}}").expect("writing a string cannot fail");
            }
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

fn escaped(c: char) -> bool {
    matches!(c, '\0'..='\u{8}' | '\u{b}'..='\u{1f}' | '\u{7f}'..='\u{9f}'
        | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// The same display escapes, keeping every lone surrogate in carried text unchanged.
pub fn shown_py(text: &PyStr) -> PyStr {
    PyStr::from_wtf8(shown_bytes(text.as_wtf8()))
        .expect("display escapes preserve well-formed WTF-8")
}

/// Display bytes without replacing undecodable path bytes or WTF-8 surrogates.
pub(crate) fn shown_bytes(text: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len());
    for chunk in text.utf8_chunks() {
        out.extend_from_slice(shown(chunk.valid()).as_bytes());
        out.extend_from_slice(chunk.invalid());
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn assert_safe(text: &[u8]) {
        assert!(!text.contains(&0x1b), "raw ESC in {text:?}");
        let text = String::from_utf8_lossy(text);
        assert!(!text.contains('\u{202e}'), "raw bidi override in {text:?}");
        assert!(text.contains(r"\x1b"), "missing ESC escape in {text:?}");
        assert!(
            text.contains(r"\u{202e}"),
            "missing bidi escape in {text:?}"
        );
    }

    #[test]
    fn display_byte_compatibility_keeps_undecodable_paths() {
        assert_eq!(
            shown_bytes(b"plain \xff\x80\x85\x9f\n\t"),
            b"plain \xff\x80\x85\x9f\n\t"
        );
    }

    #[test]
    fn display_esc_is_visible() {
        assert_eq!(shown("a\x1b[31mb"), r"a\x1b[31mb");
        assert_eq!(shown("a\x1b[31mb").len(), 10);
    }

    #[test]
    fn display_carriage_return_is_visible() {
        assert_eq!(shown("\r"), r"\x0d");
    }

    #[test]
    fn display_bidi_override_is_visible() {
        assert_eq!(shown("\u{202e}"), r"\u{202e}");
    }

    #[test]
    fn display_c1_is_visible() {
        assert_eq!(shown("\u{85}"), r"\u{85}");
    }

    #[test]
    fn display_every_control_in_the_spec_is_visible() {
        for cp in (0..=0x1f).filter(|cp| ![9, 10].contains(cp)).chain([0x7f]) {
            assert_eq!(
                shown(&char::from_u32(cp).unwrap().to_string()),
                format!("\\x{cp:02x}")
            );
        }
        for cp in (0x80..=0x9f).chain(0x202a..=0x202e).chain(0x2066..=0x2069) {
            assert_eq!(
                shown(&char::from_u32(cp).unwrap().to_string()),
                format!("\\u{{{cp:x}}}")
            );
        }
    }

    #[test]
    fn display_compatible_text_is_borrowed() {
        for text in [
            "",
            "plain ✓",
            "\n\t",
            "\u{a0}\u{2029}\u{202f}\u{2065}\u{206a}",
        ] {
            assert!(matches!(shown(text), Cow::Borrowed(s) if s == text));
        }
    }

    #[test]
    fn display_py_controls_are_visible() {
        let text: PyStr = serde_json::from_str(r#""a\ud800\u001b\u202e\udcff""#).unwrap();
        let want: PyStr = serde_json::from_str(r#""a\ud800\\x1b\\u{202e}\udcff""#).unwrap();
        assert_eq!(shown_py(&text), want);
    }

    #[test]
    fn display_py_preserves_lone_surrogates() {
        let text: PyStr = serde_json::from_str(r#""\ud800x\udcff✓\n\t""#).unwrap();
        assert_eq!(shown_py(&text), text);
    }
}
