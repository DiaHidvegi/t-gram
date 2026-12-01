//! Text sanitisation for untrusted strings.
//!
//! Strings coming from an export (or from Telegram's servers) are untrusted:
//! they can contain terminal escape sequences, Unicode bidi overrides that
//! make text display differently from what it is, or line breaks that would
//! change the meaning of the generated chat file.

use crate::limits::{MAX_MESSAGE_TEXT_BYTES, MAX_NAME_CHARS};

/// Unicode bidirectional formatting characters (embeddings, overrides,
/// isolates and marks). Used for "Trojan Source"-style display spoofing.
fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

/// Characters that act as line breaks in some renderers or parsers.
fn is_line_break(c: char) -> bool {
    matches!(
        c,
        '\n' | '\r' | '\u{000B}' | '\u{000C}' | '\u{0085}' | '\u{2028}' | '\u{2029}'
    )
}

/// Default-ignorable and blank-looking code points: zero-width characters,
/// fillers and variation selectors. Used to make look-alike strings appear
/// identical on screen.
fn is_ignorable(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{034F}'
            | '\u{115F}'
            | '\u{1160}'
            | '\u{17B4}'
            | '\u{17B5}'
            | '\u{180B}'..='\u{180F}'
            | '\u{200B}'..='\u{200F}'
            | '\u{2060}'..='\u{206F}'
            | '\u{3164}'
            | '\u{FE00}'..='\u{FE0F}'
            | '\u{FFA0}'
            | '\u{FFF0}'..='\u{FFF8}'
            | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}'
            | '\u{E0000}'..='\u{E0FFF}'
    )
}

/// Make an untrusted string safe to print on a terminal: removes control
/// characters (including ESC, so no escape sequences survive), bidi
/// controls and invisible characters, collapses whitespace, and truncates to
/// `max_width` terminal columns (so text cannot wrap into fake lines).
pub fn for_terminal(s: &str, max_width: usize) -> String {
    use unicode_width::UnicodeWidthChar;
    let mut out = String::with_capacity(s.len().min(max_width.saturating_mul(4)));
    let mut width = 0usize;
    let mut last_space = false;
    for c in s.chars() {
        let c = if is_line_break(c) || c.is_whitespace() {
            ' '
        } else if c.is_control() || is_bidi_control(c) || is_ignorable(c) || c == '\u{FEFF}' {
            continue;
        } else {
            c
        };
        if c == ' ' {
            if last_space {
                continue;
            }
            last_space = true;
        } else {
            last_space = false;
        }
        let w = c.width().unwrap_or(0);
        if width + w > max_width {
            out.push('…');
            break;
        }
        out.push(c);
        width += w;
    }
    out
}

/// Normalise message text: unify line breaks to `\n`, drop control
/// characters other than `\n`/`\t`, drop BOMs, and cap the length.
pub fn normalize_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len().min(MAX_MESSAGE_TEXT_BYTES));
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        let piece = if c == '\r' {
            // "\r\n" counts as a single break.
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            '\n'
        } else if is_line_break(c) {
            '\n'
        } else if c == '\t' {
            '\t'
        } else if c.is_control() || c == '\u{FEFF}' {
            continue;
        } else {
            c
        };
        if out.len() + piece.len_utf8() > MAX_MESSAGE_TEXT_BYTES {
            break;
        }
        out.push(piece);
    }
    out
}

/// Clean a sender / chat name for use in the generated chat file.
///
/// Names are placed in `[date] NAME: text` lines, so they must be a single
/// line and must not contain `:` (which would move the name/text boundary).
/// ASCII colons are replaced by U+A789 (MODIFIER LETTER COLON), which looks
/// the same.
pub fn clean_name(s: &str) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut last_space = true;
    for c in s.chars() {
        if count >= MAX_NAME_CHARS {
            break;
        }
        let c = if is_line_break(c) || c == '\t' || c.is_whitespace() {
            ' '
        } else if c.is_control() || is_bidi_control(c) || c == '\u{FEFF}' {
            continue;
        } else if c == ':' {
            '\u{A789}'
        } else {
            c
        };
        if c == ' ' {
            if last_space {
                continue;
            }
            last_space = true;
        } else {
            last_space = false;
        }
        out.push(c);
        count += 1;
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        "Unknown".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Reduce a file name to characters that are safe inside an
/// `<attached: …>` reference and as an upload file name.
///
/// Keeps letters, digits and `._-+()@,=`; everything else becomes `_`.
/// Leading dots are removed (no hidden files), length is capped.
pub fn file_name_component(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut last_underscore = false;
    for c in s.chars() {
        if out.chars().count() >= max_chars {
            break;
        }
        let keep =
            c.is_alphanumeric() || matches!(c, '.' | '-' | '+' | '(' | ')' | '@' | ',' | '=');
        let c = if keep && !c.is_control() && !is_bidi_control(c) {
            c
        } else {
            '_'
        };
        if c == '_' {
            if last_underscore {
                continue;
            }
            last_underscore = true;
        } else {
            last_underscore = false;
        }
        out.push(c);
    }
    let trimmed = out.trim_start_matches(['.', '_']).trim_end_matches('_');
    if trimmed.is_empty() {
        "file".to_string()
    } else {
        trimmed.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_strips_escapes_and_bidi() {
        let s = "evil\x1b]52;c;ZXZpbA==\x07\x1b[2Jname\u{202E}gnp.exe\nnext";
        let out = for_terminal(s, 100);
        assert!(!out.contains('\x1b'));
        assert!(!out.contains('\x07'));
        assert!(!out.contains('\u{202E}'));
        assert!(!out.contains('\n'));
        assert_eq!(for_terminal("abcdef", 3), "abc…");
        // Look-alikes collapse to the same visible text.
        assert_eq!(
            for_terminal("Al\u{200B}ice  \u{3164}Smith", 40),
            "Alice Smith"
        );
        // Wide characters count double.
        assert_eq!(for_terminal("漢字漢字", 5), "漢字…");
    }

    #[test]
    fn text_normalisation() {
        assert_eq!(
            normalize_text("a\r\nb\rc\u{2028}d\u{0085}e"),
            "a\nb\nc\nd\ne"
        );
        assert_eq!(normalize_text("a\x00b\x1b[31mc\u{FEFF}"), "ab[31mc");
        assert_eq!(normalize_text("tab\there"), "tab\there");
        let long = "é".repeat(MAX_MESSAGE_TEXT_BYTES);
        let out = normalize_text(&long);
        assert!(out.len() <= MAX_MESSAGE_TEXT_BYTES);
        assert!(out.is_char_boundary(out.len()));
    }

    #[test]
    fn names_are_single_line_without_colons() {
        assert_eq!(clean_name("  Dia\nHidvégi  "), "Dia Hidvégi");
        assert_eq!(clean_name("a: b"), "a\u{A789} b");
        assert_eq!(clean_name("\u{202E}\x1b"), "Unknown");
        assert_eq!(clean_name(""), "Unknown");
        assert_eq!(clean_name(&"x".repeat(500)).chars().count(), MAX_NAME_CHARS);
    }

    #[test]
    fn file_name_components() {
        assert_eq!(
            file_name_component("chatgpt_for_good.pdf", 80),
            "chatgpt_for_good.pdf"
        );
        assert_eq!(file_name_component("../../etc/passwd", 80), "etc_passwd");
        assert_eq!(file_name_component("a<b>c:d/e\\f", 80), "a_b_c_d_e_f");
        assert_eq!(file_name_component("Отчёт 2020.pdf", 80), "Отчёт_2020.pdf");
        assert_eq!(file_name_component("...", 80), "file");
        assert_eq!(file_name_component("\u{202E}fdp.exe", 80), "fdp.exe");
    }
}
