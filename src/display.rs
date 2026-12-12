//! Escaping for names that come from an archive.
//!
//! Names stored in an archive are untrusted. Printed raw, a name could carry a
//! terminal escape sequence (retitling the window, moving the cursor, hiding
//! text) or a newline that forges an extra line of output. Everything that shows
//! such a name to the user goes through this module. Escaping is display only:
//! stored names and extraction behavior are not affected.

use std::borrow::Cow;
use std::fmt::Write;
use std::path::Path;

/// Characters that affect how surrounding text is laid out or displayed even
/// though `char::is_control` does not cover them: the Unicode line and
/// paragraph separators and the bidirectional formatting characters (UAX #9),
/// which can reorder the text that follows so a name reads differently from what
/// it contains.
fn is_layout_control(c: char) -> bool {
    matches!(
        c,
        '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
    )
}

fn needs_escape(c: char) -> bool {
    c.is_control() || is_layout_control(c)
}

/// Replace control characters in `text` with visible escapes.
///
/// `\n`, `\r` and `\t` become those two-character escapes and every other
/// control character becomes `\u{hex}`. Printable characters, including
/// non-ASCII letters, and backslashes are left as they are, so ordinary names
/// are shown exactly as stored. Text without control characters is returned
/// without allocating.
pub fn escape_control_chars(text: &str) -> Cow<'_, str> {
    if !text.chars().any(needs_escape) {
        return Cow::Borrowed(text);
    }
    let mut escaped = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        match c {
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            c if needs_escape(c) => {
                // Writing to a String cannot fail.
                let _ = write!(escaped, "\\u{{{:x}}}", u32::from(c));
            }
            c => escaped.push(c),
        }
    }
    Cow::Owned(escaped)
}

/// A file system path in a form that is safe to print: lossy UTF-8 with control
/// characters escaped. Use it for paths that contain an archive entry name, such
/// as an output path joined with one.
pub fn escape_path(path: &Path) -> String {
    escape_control_chars(&path.to_string_lossy()).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_without_control_characters_is_returned_unchanged_and_borrowed() {
        let text = "region/r.0.0.mca";
        assert!(matches!(escape_control_chars(text), Cow::Borrowed(t) if t == text));
    }

    #[test]
    fn non_ascii_letters_stay_readable() {
        assert_eq!(
            escape_control_chars("caf\u{e9}/\u{4e16}\u{754c}.txt"),
            "caf\u{e9}/\u{4e16}\u{754c}.txt"
        );
    }

    #[test]
    fn backslashes_are_shown_as_stored() {
        assert_eq!(escape_control_chars("..\\evil.txt"), "..\\evil.txt");
    }

    #[test]
    fn line_breaks_and_tabs_get_short_escapes() {
        assert_eq!(escape_control_chars("a\nb\r\tc"), "a\\nb\\r\\tc");
    }

    #[test]
    fn other_c0_controls_and_delete_become_unicode_escapes() {
        assert_eq!(
            escape_control_chars("a\x1b]0;x\x07\0\x7f"),
            "a\\u{1b}]0;x\\u{7}\\u{0}\\u{7f}"
        );
    }

    #[test]
    fn c1_controls_become_unicode_escapes() {
        // U+009B is the single-character form of the CSI escape introducer.
        assert_eq!(escape_control_chars("a\u{9b}2J"), "a\\u{9b}2J");
    }

    #[test]
    fn layout_controls_become_unicode_escapes() {
        assert_eq!(
            escape_control_chars("a\u{202e}b\u{2028}c\u{2066}d"),
            "a\\u{202e}b\\u{2028}c\\u{2066}d"
        );
    }

    #[test]
    fn escaped_paths_have_control_characters_replaced() {
        assert_eq!(escape_path(Path::new("out/a\x1b.txt")), "out/a\\u{1b}.txt");
    }
}
