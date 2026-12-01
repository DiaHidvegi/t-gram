//! Parsing of Telegram Desktop chat exports.
//!
//! Supports the two formats Telegram Desktop produces for a single chat:
//! HTML (`messages.html`, `messages2.html`, …) and JSON (`result.json`).
//! If both are present, JSON is preferred because it carries exact Unix
//! timestamps.

pub mod html;
pub mod json;
mod time;

pub use time::parse_offset;

use crate::error::{Error, Result};
use crate::limits::MAX_MESSAGES;
use crate::model::Chat;
use crate::safe_fs::ExportRoot;

/// Load and parse the chat export in `root`.
///
/// The returned messages are sorted chronologically (stable, so messages
/// with equal timestamps keep their export order).
pub fn load(root: &ExportRoot) -> Result<Chat> {
    let names = root.top_level_names()?;
    let mut chat = if names.iter().any(|n| n == "result.json") {
        json::load(root)?
    } else {
        let html_files = html::message_files(&names);
        if html_files.is_empty() {
            return Err(Error::NotAnExport(
                "no messages.html or result.json found; point this at the folder Telegram \
                 Desktop created (e.g. ChatExport_2026-12-01)"
                    .to_string(),
            ));
        }
        html::load(root, &html_files)?
    };

    if chat.messages.len() > MAX_MESSAGES {
        return Err(Error::InvalidExport(format!(
            "export has {} messages, more than the supported maximum of {MAX_MESSAGES}",
            chat.messages.len()
        )));
    }
    if !chat
        .messages
        .windows(2)
        .all(|w| matches!(w, [a, b] if a.timestamp <= b.timestamp))
    {
        chat.warnings
            .push("messages were not in chronological order; they have been sorted".to_string());
        chat.messages.sort_by_key(|m| m.timestamp);
    }
    if chat.messages.is_empty() {
        return Err(Error::Empty("the export contains no messages".to_string()));
    }
    Ok(chat)
}
