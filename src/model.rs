//! Format-independent representation of a parsed chat export.

use chrono::{DateTime, Utc};

/// A parsed chat export.
#[derive(Debug, Clone, Default)]
pub struct Chat {
    /// Chat title as shown in the export (the other person's name for a
    /// private chat, the group title for groups).
    pub title: Option<String>,
    /// Which export format this was parsed from.
    pub format: ExportFormat,
    /// Messages in chronological order.
    pub messages: Vec<Message>,
    /// Non-fatal problems found while parsing.
    pub warnings: Vec<String>,
    /// Number of service entries skipped (date separators, "X joined", …).
    pub skipped_service: usize,
}

/// The export flavour produced by Telegram Desktop.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ExportFormat {
    /// "Human-readable HTML" (`messages.html`, `messages2.html`, …).
    #[default]
    Html,
    /// "Machine-readable JSON" (`result.json`).
    Json,
}

/// One chat message.
#[derive(Debug, Clone, PartialEq)]
pub struct Message {
    /// Telegram message id from the export, if present (diagnostics only).
    pub id: Option<i64>,
    /// When the message was sent.
    pub timestamp: DateTime<Utc>,
    /// Display name of the sender, already sanitised.
    pub sender: String,
    /// Original author if the message was forwarded.
    pub forwarded_from: Option<String>,
    /// Export id of the message this one replies to, if it is a reply.
    pub reply_to: Option<i64>,
    /// Message text (may be empty when there is an attachment).
    pub text: String,
    /// At most one attachment (Telegram albums are exported as separate
    /// messages).
    pub attachment: Option<Attachment>,
}

/// Kind of media attached to a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub enum MediaKind {
    /// A compressed photo.
    Photo,
    /// A regular video.
    Video,
    /// A round video message.
    RoundVideo,
    /// A GIF (exported as MP4).
    Animation,
    /// A voice message.
    Voice,
    /// A music/audio file.
    Audio,
    /// A sticker.
    Sticker,
    /// Any other file / document.
    #[default]
    File,
}

impl MediaKind {
    /// Human-readable label.
    pub fn label(self) -> &'static str {
        match self {
            MediaKind::Photo => "photo",
            MediaKind::Video => "video",
            MediaKind::RoundVideo => "video message",
            MediaKind::Animation => "GIF",
            MediaKind::Voice => "voice message",
            MediaKind::Audio => "audio file",
            MediaKind::Sticker => "sticker",
            MediaKind::File => "file",
        }
    }
}

/// A media attachment.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Attachment {
    /// What kind of media this is.
    pub kind: MediaKind,
    /// Relative path inside the export directory, or `None` when the media
    /// was not included in the export.
    pub path: Option<String>,
    /// Preview image (`*_thumb.jpg`) inside the export, if any.
    pub thumbnail: Option<String>,
    /// Original file name if the export recorded one (documents, audio).
    pub original_name: Option<String>,
    /// MIME type recorded by the export.
    pub mime_type: Option<String>,
    /// Duration in seconds, if known (voice, video, audio).
    pub duration_secs: Option<u32>,
    /// Width in pixels recorded by the export.
    pub width: Option<u32>,
    /// Height in pixels recorded by the export.
    pub height: Option<u32>,
    /// Song title (audio files).
    pub title: Option<String>,
    /// Song performer (audio files).
    pub performer: Option<String>,
    /// Emoji associated with a sticker.
    pub emoji: Option<String>,
}
