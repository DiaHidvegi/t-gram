//! Readable warning blocks for the terminal.
//!
//! ```text
//! ⚠  Please read before importing
//! ──────────────────────────────────────────────────────────────────────────────
//! • This chat already has newer messages
//!   Telegram rewrites the existing messages that come after the imported ones:
//!     – their replies lose the quoted message
//!     – their read checkmarks reset from ✓✓ to ✓
//!   This was seen on every device and cannot be undone.
//! ```
//!
//! All text placed in a warning must already be sanitised with
//! [`t_gram::sanitize::for_terminal`] if it comes from the export or from
//! Telegram.

use std::io::IsTerminal;

use unicode_width::UnicodeWidthStr;

/// Total line width of a warning block.
pub const WIDTH: usize = 78;

/// One warning: a title, an explanation, optional bullet points and a
/// closing sentence.
#[derive(Debug, Clone, Default)]
pub struct Warning {
    title: String,
    lead: String,
    points: Vec<String>,
    tail: String,
}

impl Warning {
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            ..Self::default()
        }
    }

    pub fn lead(mut self, text: impl Into<String>) -> Self {
        self.lead = text.into();
        self
    }

    pub fn point(mut self, text: impl Into<String>) -> Self {
        self.points.push(text.into());
        self
    }

    pub fn tail(mut self, text: impl Into<String>) -> Self {
        self.tail = text.into();
        self
    }
}

/// Colours only on a real terminal, and never when `NO_COLOR` is set.
fn colours() -> bool {
    std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none()
}

fn paint(text: &str, code: &str, colour: bool) -> String {
    if colour {
        format!("\x1b[{code}m{text}\x1b[0m")
    } else {
        text.to_string()
    }
}

/// Greedy word wrap by display width. `first` prefixes the first line,
/// `rest` every following one.
pub fn wrap(text: &str, width: usize, first: &str, rest: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut line = first.to_string();
    let mut line_width = first.width();
    let mut empty = true;
    for word in text.split_whitespace() {
        let word_width = word.width();
        if !empty && line_width + 1 + word_width > width {
            lines.push(std::mem::replace(&mut line, rest.to_string()));
            line_width = rest.width();
            empty = true;
        }
        if !empty {
            line.push(' ');
            line_width += 1;
        }
        line.push_str(word);
        line_width += word_width;
        empty = false;
    }
    if !empty {
        lines.push(line);
    }
    lines
}

/// Render warnings under a heading.
pub fn render(heading: &str, warnings: &[Warning]) -> String {
    render_with(heading, warnings, colours())
}

fn render_with(heading: &str, warnings: &[Warning], colour: bool) -> String {
    let mut out = String::new();
    out.push_str(&paint(&format!("⚠  {heading}"), "1;33", colour));
    out.push('\n');
    out.push_str(&paint(&"─".repeat(WIDTH), "33", colour));
    out.push('\n');
    for (index, warning) in warnings.iter().enumerate() {
        if index > 0 {
            out.push('\n');
        }
        for line in wrap(&warning.title, WIDTH, "• ", "  ") {
            out.push_str(&paint(&line, "1", colour));
            out.push('\n');
        }
        for line in wrap(&warning.lead, WIDTH, "  ", "  ") {
            out.push_str(&line);
            out.push('\n');
        }
        for point in &warning.points {
            for line in wrap(point, WIDTH, "    – ", "      ") {
                out.push_str(&line);
                out.push('\n');
            }
        }
        for line in wrap(&warning.tail, WIDTH, "  ", "  ") {
            out.push_str(&line);
            out.push('\n');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_by_display_width() {
        let lines = wrap("aaa bbb ccc ddd", 9, "• ", "  ");
        assert_eq!(lines, ["• aaa bbb", "  ccc ddd"]);
        assert!(wrap("", 10, "• ", "  ").is_empty());
        // A word longer than the width gets a line of its own.
        assert_eq!(
            wrap("x verylongword y", 6, "", ""),
            ["x", "verylongword", "y"]
        );
        // Wide characters count double.
        assert_eq!(wrap("漢字 漢字", 6, "", ""), ["漢字", "漢字"]);
    }

    #[test]
    fn renders_a_readable_block() {
        let block = render_with(
            "Please read before importing",
            &[
                Warning::new("First problem")
                    .lead("Some explanation that is long enough to need wrapping onto a second line of the block.")
                    .point("a point")
                    .tail("What to do."),
                Warning::new("Second problem").lead("Short."),
            ],
            false,
        );
        assert!(block.starts_with("⚠  Please read before importing\n"));
        assert!(block.contains("\n• First problem\n"));
        assert!(block.contains("\n    – a point\n"));
        assert!(block.contains("\n\n• Second problem\n  Short.\n"));
        assert!(block.lines().all(|l| l.width() <= WIDTH));
        assert!(!block.contains('\x1b'));
        assert!(render_with("x", &[Warning::new("t")], true).contains("\x1b[1;33m"));
    }
}
