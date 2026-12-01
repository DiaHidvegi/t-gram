//! Hard resource limits.
//!
//! Two kinds of limits live here:
//!
//! * **Telegram's own limits** ([`MAX_MEDIA_BYTES`], [`IMPORT_HEAD_LINES`]),
//!   which no tool can exceed.
//! * **Sanity caps on untrusted input**, which only exist so that a crafted
//!   export cannot exhaust memory. They are set far above anything Telegram
//!   Desktop produces, so a genuine export never hits them.
//!
//! The size of the import itself is not limited: large chats are split into
//! batches (see [`crate::whatsapp::BatchLimits`]).

/// Maximum size of a single `messages*.html` file. Telegram Desktop writes
/// 1000 messages per file (a few MB at most), so this is never reached by a
/// genuine export.
pub const MAX_HTML_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Maximum element nesting depth in an HTML page (Telegram's pages stay
/// below ~20). The HTML parser's cost grows quadratically with depth.
pub const MAX_HTML_DEPTH: usize = 256;

/// Maximum number of elements in one HTML page (Telegram's pages have a
/// few dozen per message, 1000 messages per page).
pub const MAX_HTML_ELEMENTS: usize = 1_000_000;

/// Maximum number of nodes visited when reading one message.
pub const MAX_NODES_PER_MESSAGE: usize = 20_000;

/// Maximum total message text kept in memory (all messages together).
pub const MAX_TOTAL_TEXT_BYTES: u64 = 4 * 1024 * 1024 * 1024;

/// Maximum raw size of one message in `result.json` (Telegram's are a few
/// KB at most).
pub const MAX_JSON_MESSAGE_BYTES: u64 = 4 * 1024 * 1024;

/// Maximum number of `messages*.html` files in one export (100 million
/// messages at 1000 per file).
pub const MAX_HTML_FILES: usize = 100_000;

/// Maximum size of `result.json`. It is parsed as a stream with a per-message
/// budget, so this is only a sanity bound.
pub const MAX_JSON_FILE_BYTES: u64 = 64 * 1024 * 1024 * 1024;

/// Maximum number of messages accepted from one export.
pub const MAX_MESSAGES: usize = 20_000_000;

/// Maximum length (in bytes) of one message's text after extraction.
/// Telegram messages are at most 4096 characters, so this never truncates a
/// genuine message.
pub const MAX_MESSAGE_TEXT_BYTES: usize = 64 * 1024;

/// Maximum length (in chars) of a sender name. Telegram names are at most
/// 64 + 64 characters, titles 128.
pub const MAX_NAME_CHARS: usize = 256;

/// Telegram's upload limit for one file: 4000 parts of 512 KiB (2000 MiB).
/// A single file cannot be split across imports, so larger files are
/// replaced by a note.
pub const MAX_MEDIA_BYTES: u64 = 4000 * 512 * 1024;

/// Maximum length of a relative path referenced by an export.
pub const MAX_REL_PATH_BYTES: usize = 1024;

/// Maximum number of lines sent to `messages.checkHistoryImport`
/// (documented by Telegram).
pub const IMPORT_HEAD_LINES: usize = 100;
