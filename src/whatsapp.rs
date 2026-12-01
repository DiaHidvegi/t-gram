//! Render a [`Chat`] as a WhatsApp (iOS) chat export, the format Telegram's
//! history-import parser understands.
//!
//! Each message becomes
//!
//! ```text
//! [27/12/2018, 09:28:30] Sender Name: first line of text
//! continuation line
//! [31/12/2018, 20:30:39] Sender Name: \u{200E}<attached: 00000001-PHOTO-2018-12-31-20-30-39.jpg>
//! optional caption
//! ```
//!
//! # Injection safety
//!
//! Message text is attacker-controlled (anyone in the chat wrote it). Without
//! care, a message containing a line such as `[01/01/2020, 10:00:00] You: …`
//! would be parsed by Telegram as a separate message attributed to someone
//! else, and `<attached: …>` text could re-attach media. Therefore:
//!
//! * sender names are single-line and colon-free ([`clean_name`]);
//! * every continuation line that could be read as a message header (starts
//!   with a digit, `[`, or a bidi mark once invisible characters and
//!   whitespace are ignored) is prefixed with U+2060 WORD JOINER, an
//!   invisible character, so it no longer starts with a timestamp;
//! * attachment markers inside text are defused by swapping the `<`/`(` for
//!   look-alike characters.
//!
//! # Batching
//!
//! A chat can be split into [`Batch`]es ("parts"), each a complete,
//! independent import. Observed Telegram behaviour shapes how:
//!
//! * Telegram places each import **before** the messages already in the
//!   chat, so parts are returned in import order: newest messages first.
//! * Every import after the first changes the dates of the messages already
//!   in the chat to the day of the import. Splitting therefore cannot keep
//!   all dates, and is off by default ([`BatchLimits::default`]).

use std::collections::BTreeMap;
use std::io::Read;

use chrono::{DateTime, FixedOffset, Offset, Utc};

use crate::error::{Error, Result};
use crate::limits::{IMPORT_HEAD_LINES, MAX_MEDIA_BYTES};
use crate::model::{Chat, MediaKind, Message};
use crate::safe_fs::{ExportRoot, VerifiedFile};
use crate::sanitize::{clean_name, file_name_component};

/// Invisible character used to stop a line from looking like a header.
const NEUTRALIZER: char = '\u{2060}';
/// Left-to-right mark WhatsApp puts before attachment references.
const LRM: char = '\u{200E}';

/// Size limits for one batch (one import into Telegram).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchLimits {
    /// Maximum number of messages per batch.
    pub max_messages: usize,
    /// Maximum total media bytes per batch. A single file larger than this
    /// (but within Telegram's per-file limit) gets a batch of its own.
    pub max_media_bytes: u64,
    /// Maximum size of one batch's chat text file.
    pub max_chat_bytes: u64,
}

impl Default for BatchLimits {
    /// No splitting: one import, however large (each split-off part would
    /// change the dates of the parts imported before it). Only the chat text
    /// is capped, at Telegram's upload limit.
    fn default() -> Self {
        Self {
            max_messages: usize::MAX,
            max_media_bytes: u64::MAX,
            max_chat_bytes: crate::limits::MAX_MEDIA_BYTES,
        }
    }
}

/// Options for [`render`].
#[derive(Debug, Clone)]
pub struct RenderOptions {
    /// Time zone the timestamps in the generated file are written in.
    ///
    /// The chat file carries no time zone, and Telegram's server reads its
    /// times as the importing account's local time (observed: times written
    /// in UTC arrived shifted by the user's UTC offset). Callers should pass
    /// the user's current UTC offset; the default (UTC) suits tests only.
    pub utc_offset: FixedOffset,
    /// Import only messages sent at or after this moment (useful for a trial
    /// run that should include a particular period).
    pub since: Option<DateTime<Utc>>,
    /// Import only the first `n` messages (after `since`; useful for a trial
    /// run).
    pub limit: Option<usize>,
    /// How to split the chat into imports.
    pub batch: BatchLimits,
    /// First number used in upload names. `None` (the default) picks a
    /// random one, so names cannot be predicted by chat participants; set
    /// it only for reproducible tests.
    pub name_base: Option<u32>,
    /// Start each reply with a quote line naming the message it answers
    /// (`↪ Name: start of that message…`). The import format has no real
    /// replies, so this keeps the context visible as text.
    pub reply_quotes: bool,
}

impl Default for RenderOptions {
    fn default() -> Self {
        Self {
            utc_offset: Utc.fix(),
            since: None,
            limit: None,
            batch: BatchLimits::default(),
            name_base: None,
            reply_quotes: true,
        }
    }
}

/// A random starting number for upload names.
fn random_name_base() -> u32 {
    let mut bytes = [0u8; 4];
    if getrandom::fill(&mut bytes).is_ok() {
        return u32::from_le_bytes(bytes) % 100_000_000;
    }
    // The OS random source is unavailable; fall back to the clock, which is
    // still unknown to whoever wrote the messages.
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos() % 100_000_000)
}

/// A media file scheduled for upload.
#[derive(Debug, Clone)]
pub struct PlannedMedia {
    /// Name used in the chat file and for `messages.uploadImportedMedia`.
    pub upload_name: String,
    /// What kind of media this is.
    pub kind: MediaKind,
    /// The verified source file inside the export.
    pub file: VerifiedFile,
    /// MIME type (from the export, or derived from the file extension).
    pub mime_type: String,
    /// What Telegram needs to show the media as it originally appeared.
    pub meta: MediaMeta,
    /// A preview image that meets Telegram's thumbnail rules (JPEG, at most
    /// 320×320 px and 200 KB), if the export has one.
    pub thumbnail: Option<VerifiedFile>,
}

/// Presentation details of a media file.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MediaMeta {
    /// Original file name (shown for files and music).
    pub file_name: Option<String>,
    /// Width in pixels (videos, stickers).
    pub width: Option<u32>,
    /// Height in pixels (videos, stickers).
    pub height: Option<u32>,
    /// Duration in seconds (voice, video, music).
    pub duration: Option<f64>,
    /// The video can be played while it downloads.
    pub streamable: bool,
    /// Song title.
    pub title: Option<String>,
    /// Song performer.
    pub performer: Option<String>,
    /// Sticker emoji.
    pub emoji: Option<String>,
}

/// Telegram's thumbnail limits.
const MAX_THUMB_BYTES: u64 = 200 * 1024;
const MAX_THUMB_SIDE: u32 = 320;

/// One import: a chat file plus exactly the media it references.
#[derive(Debug, Clone)]
pub struct Batch {
    /// 1-based position of this batch.
    pub number: usize,
    /// The generated chat text file.
    pub chat_txt: String,
    /// Media uploads, in the order they appear in `chat_txt`.
    pub media: Vec<PlannedMedia>,
    /// Number of messages in this batch.
    pub message_count: usize,
    /// Timestamp of the first message.
    pub first: Option<DateTime<Utc>>,
    /// Timestamp of the last message.
    pub last: Option<DateTime<Utc>>,
}

impl Batch {
    fn new(number: usize) -> Self {
        Self {
            number,
            chat_txt: String::new(),
            media: Vec::new(),
            message_count: 0,
            first: None,
            last: None,
        }
    }

    /// The first lines of the chat file, for `messages.checkHistoryImport`.
    pub fn head(&self) -> String {
        self.chat_txt
            .split_inclusive('\n')
            .take(IMPORT_HEAD_LINES)
            .collect()
    }

    /// Total bytes of media in this batch.
    pub fn media_bytes(&self) -> u64 {
        self.media.iter().map(|m| m.file.size).sum()
    }
}

/// Everything needed to perform the import.
#[derive(Debug, Clone)]
pub struct ImportPlan {
    /// The imports to perform, in the order they must be imported: newest
    /// messages first, numbered 1, 2, … in that order (Telegram places each
    /// import before the messages already in the chat). Never empty.
    pub batches: Vec<Batch>,
    /// Number of messages across all batches.
    pub message_count: usize,
    /// Messages per sender.
    pub senders: BTreeMap<String, usize>,
    /// Attachments that could not be included (not exported / missing).
    pub missing_media: usize,
    /// Attachments over Telegram's per-file size limit (replaced by a note).
    pub oversized_media: usize,
    /// Timestamp of the first message.
    pub first: Option<DateTime<Utc>>,
    /// Timestamp of the last message.
    pub last: Option<DateTime<Utc>>,
}

impl ImportPlan {
    /// Number of media files across all batches.
    pub fn media_count(&self) -> usize {
        self.batches.iter().map(|b| b.media.len()).sum()
    }

    /// Total bytes of media across all batches.
    pub fn media_bytes(&self) -> u64 {
        self.batches.iter().map(Batch::media_bytes).sum()
    }

    /// All batches' chat text concatenated (for review).
    pub fn chat_txt(&self) -> String {
        // Chronological, i.e. the reverse of import order.
        self.batches
            .iter()
            .rev()
            .map(|b| b.chat_txt.as_str())
            .collect()
    }

    /// Iterate over all planned media.
    pub fn media(&self) -> impl Iterator<Item = &PlannedMedia> {
        // Chronological, i.e. the reverse of import order.
        self.batches.iter().rev().flat_map(|b| b.media.iter())
    }
}

/// Build the chat files and media plan, split into batches. Every
/// referenced media file is resolved through `root`; an unsafe reference
/// aborts with an error.
pub fn render(chat: &Chat, root: &ExportRoot, options: &RenderOptions) -> Result<ImportPlan> {
    let limits = options.batch;
    if limits.max_messages == 0 || limits.max_media_bytes == 0 || limits.max_chat_bytes < 1024 {
        return Err(Error::InvalidOption(
            "batch limits must be positive".to_string(),
        ));
    }
    if options.limit == Some(0) {
        return Err(Error::InvalidOption(
            "--limit must be at least 1".to_string(),
        ));
    }
    let messages: Vec<&Message> = chat
        .messages
        .iter()
        .filter(|m| options.since.is_none_or(|since| m.timestamp >= since))
        .take(options.limit.unwrap_or(usize::MAX))
        .collect();
    if messages.is_empty() {
        return Err(Error::Empty(if options.since.is_some() {
            "no messages on or after the --since date".to_string()
        } else {
            "the export contains no messages".to_string()
        }));
    }

    let mut plan = ImportPlan {
        batches: Vec::new(),
        message_count: 0,
        senders: BTreeMap::new(),
        missing_media: 0,
        oversized_media: 0,
        first: None,
        last: None,
    };
    let mut current = Batch::new(1);
    let mut current_media_bytes: u64 = 0;
    let mut media_seq = 0u32;
    let name_base = options.name_base.unwrap_or_else(random_name_base);
    // Replies may point anywhere in the export, not only into the part being
    // imported.
    let by_id: std::collections::HashMap<i64, &Message> = if options.reply_quotes {
        chat.messages
            .iter()
            .filter_map(|m| m.id.map(|id| (id, m)))
            .collect()
    } else {
        std::collections::HashMap::new()
    };

    for message in messages {
        let local = message.timestamp.with_timezone(&options.utc_offset);
        let mut attachment_line = None;
        let mut planned = None;
        let mut lines: Vec<String> = Vec::new();

        if let Some(attachment) = &message.attachment {
            let label = attachment.kind.label();
            let resolved = match &attachment.path {
                Some(path) => root.resolve(path)?,
                None => None,
            };
            match resolved {
                Some(file) if file.size == 0 => {
                    plan.missing_media += 1;
                    lines.push(format!("[{label}: empty file in export]"));
                }
                Some(file) if file.size > MAX_MEDIA_BYTES => {
                    plan.oversized_media += 1;
                    lines.push(format!(
                        "[{label}: larger than Telegram's 2000 MB upload limit]"
                    ));
                }
                Some(file) => {
                    media_seq = media_seq.wrapping_add(1);
                    let upload_name = upload_name(
                        name_base.wrapping_add(media_seq),
                        attachment.kind,
                        &local,
                        &file,
                        attachment.original_name.as_deref(),
                    );
                    attachment_line = Some(format!("{LRM}<attached: {upload_name}>"));
                    let ext = extension(&file.rel_path);
                    let meta = media_meta(root, &file, &ext, attachment)?;
                    let thumbnail = thumbnail(root, attachment)?;
                    planned = Some(PlannedMedia {
                        mime_type: choose_mime(
                            attachment.kind,
                            &ext,
                            attachment.mime_type.as_deref(),
                        ),
                        upload_name,
                        kind: attachment.kind,
                        file,
                        meta,
                        thumbnail,
                    });
                }
                None => {
                    plan.missing_media += 1;
                    lines.push(format!("[{label} not included in the export]"));
                }
            }
        }

        if let (true, Some(target)) = (options.reply_quotes, message.reply_to) {
            lines.insert(0, reply_quote(by_id.get(&target).copied()));
        }
        if let Some(from) = &message.forwarded_from {
            lines.push(format!("[Forwarded from {}]", clean_name(from)));
        }
        lines.extend(message.text.split('\n').map(defuse_markers));
        // Drop trailing empty lines (e.g. a message with media and no text).
        while lines.last().is_some_and(|l| l.trim().is_empty()) {
            lines.pop();
        }
        if attachment_line.is_none() && lines.iter().all(|l| l.trim().is_empty()) {
            continue;
        }

        let sender = clean_name(&message.sender);
        let block = format_message(&local, &sender, attachment_line.as_deref(), &lines);
        let media_bytes = planned.as_ref().map_or(0, |m| m.file.size);

        let full = current.message_count >= limits.max_messages
            || (current.chat_txt.len() as u64).saturating_add(block.len() as u64)
                > limits.max_chat_bytes
            || current_media_bytes.saturating_add(media_bytes) > limits.max_media_bytes;
        if full && current.message_count > 0 {
            let next = Batch::new(plan.batches.len() + 2);
            plan.batches.push(std::mem::replace(&mut current, next));
            current_media_bytes = 0;
        }

        current.chat_txt.push_str(&block);
        if let Some(media) = planned {
            current_media_bytes = current_media_bytes.saturating_add(media.file.size);
            current.media.push(media);
        }
        current.message_count += 1;
        current.first.get_or_insert(message.timestamp);
        current.last = Some(message.timestamp);

        plan.message_count += 1;
        *plan.senders.entry(sender).or_insert(0) += 1;
        plan.first.get_or_insert(message.timestamp);
        plan.last = Some(message.timestamp);
    }

    if current.message_count > 0 {
        plan.batches.push(current);
    }
    if plan.message_count == 0 {
        return Err(Error::Empty(
            "no messages with content to import".to_string(),
        ));
    }
    // Telegram places each import before the messages already in the chat,
    // so the newest part must be imported first.
    plan.batches.reverse();
    for (index, batch) in plan.batches.iter_mut().enumerate() {
        batch.number = index + 1;
    }
    Ok(plan)
}

/// Most characters of the quoted message shown in a reply quote.
const QUOTE_CHARS: usize = 60;

/// `↪ Name: start of the quoted message…` for a reply, from the message it
/// answers (or a note when that message is not in the export).
fn reply_quote(target: Option<&Message>) -> String {
    let Some(target) = target else {
        return "↪ (reply to a message that is not in this export)".to_string();
    };
    let flat = target.text.split_whitespace().collect::<Vec<_>>().join(" ");
    let snippet = if flat.is_empty() {
        target
            .attachment
            .as_ref()
            .map_or_else(String::new, |a| format!("[{}]", a.kind.label()))
    } else if flat.chars().count() > QUOTE_CHARS {
        let cut: String = flat.chars().take(QUOTE_CHARS).collect();
        // End on a whole word when there is one in the second half.
        let cut = match cut.rfind(' ') {
            Some(space) if space >= cut.len() / 2 => cut.get(..space).unwrap_or(&cut),
            _ => cut.as_str(),
        };
        format!("{}…", cut.trim_end())
    } else {
        flat
    };
    defuse_markers(&format!("↪ {}: {snippet}", clean_name(&target.sender)))
}

/// Read what Telegram needs to present the file as it originally appeared.
/// Values recorded in the export win; the file's own headers fill gaps.
fn media_meta(
    root: &ExportRoot,
    file: &VerifiedFile,
    ext: &str,
    attachment: &crate::model::Attachment,
) -> Result<MediaMeta> {
    let mut meta = MediaMeta {
        file_name: Some(
            attachment
                .original_name
                .clone()
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| {
                    file.rel_path
                        .rsplit('/')
                        .next()
                        .unwrap_or("file")
                        .to_string()
                }),
        )
        .map(|n| crate::sanitize::clean_name(&n).replace('\u{A789}', ":")),
        width: attachment.width,
        height: attachment.height,
        duration: attachment.duration_secs.map(f64::from),
        streamable: false,
        title: attachment.title.clone(),
        performer: attachment.performer.clone(),
        emoji: attachment.emoji.clone(),
    };
    let is_mp4 = matches!(ext, "mp4" | "m4v" | "mov" | "m4a");
    match attachment.kind {
        MediaKind::Video | MediaKind::RoundVideo | MediaKind::Animation | MediaKind::Audio
            if is_mp4 =>
        {
            let mut handle = root.open_file(file)?;
            if let Some(info) = crate::probe::mp4(&mut handle, file.size) {
                if info.width > 0
                    && info.height > 0
                    && (meta.width.is_none() || meta.height.is_none())
                {
                    meta.width = Some(info.width);
                    meta.height = Some(info.height);
                }
                // The export's duration is what Telegram originally showed.
                meta.duration = meta.duration.or(Some(info.duration));
                meta.streamable = info.streamable;
            }
        }
        MediaKind::Voice if matches!(ext, "ogg" | "oga" | "opus") && meta.duration.is_none() => {
            let mut handle = root.open_file(file)?;
            meta.duration = crate::probe::ogg_opus_duration(&mut handle, file.size);
        }
        MediaKind::Sticker => {
            let size = match ext {
                "webp" => {
                    let mut head = Vec::new();
                    root.open_file(file)?
                        .take(64)
                        .read_to_end(&mut head)
                        .map_err(|e| Error::io("cannot read sticker", e))?;
                    crate::probe::webp_size(&head)
                }
                // Animated and video stickers are 512 px on their long side.
                _ => Some((512, 512)),
            };
            if (meta.width.is_none() || meta.height.is_none())
                && let Some((w, h)) = size
            {
                meta.width = Some(w);
                meta.height = Some(h);
            }
        }
        _ => {}
    }
    Ok(meta)
}

/// The export's preview image for a video, GIF or file, if it satisfies
/// Telegram's thumbnail rules. An unsafe path is an error like any other.
fn thumbnail(
    root: &ExportRoot,
    attachment: &crate::model::Attachment,
) -> Result<Option<VerifiedFile>> {
    if !matches!(
        attachment.kind,
        MediaKind::Video
            | MediaKind::RoundVideo
            | MediaKind::Animation
            | MediaKind::Audio
            | MediaKind::File
    ) {
        return Ok(None);
    }
    let Some(rel) = attachment.thumbnail.as_deref() else {
        return Ok(None);
    };
    let Some(file) = root.resolve(rel)? else {
        return Ok(None);
    };
    if file.size == 0
        || file.size > MAX_THUMB_BYTES
        || !matches!(extension(rel).as_str(), "jpg" | "jpeg")
    {
        return Ok(None);
    }
    let bytes = root.read_limited(&file, MAX_THUMB_BYTES, "thumbnail")?;
    Ok(match crate::probe::jpeg_size(&bytes) {
        Some((w, h)) if w <= MAX_THUMB_SIDE && h <= MAX_THUMB_SIDE => Some(file),
        _ => None,
    })
}

/// Format one message as `[date] Sender: first line` plus continuation
/// lines, neutralising anything that could be read as a new message.
fn format_message(
    local: &DateTime<FixedOffset>,
    sender: &str,
    attachment_line: Option<&str>,
    lines: &[String],
) -> String {
    let mut out = local.format("[%d/%m/%Y, %H:%M:%S] ").to_string();
    out.push_str(sender);
    out.push_str(": ");
    let mut rest = lines.iter();
    match attachment_line {
        // Our own attachment reference: the only line allowed to start with
        // an LRM.
        Some(attachment) => out.push_str(attachment),
        None => {
            if let Some(first) = rest.next() {
                if first.starts_with(|c: char| is_invisible_or_space(c) && c != ' ') {
                    out.push(NEUTRALIZER);
                }
                out.push_str(first);
            }
        }
    }
    out.push('\n');
    for line in rest {
        if needs_neutralizing(line) {
            out.push(NEUTRALIZER);
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Characters ignored when deciding whether a line looks like a header.
fn is_invisible_or_space(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2064}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}' | '\u{061C}'
        )
}

/// How far into a line a timestamp could hide behind junk characters.
const DATE_SCAN_CHARS: usize = 48;

/// Could the server read this continuation line as the start of a new
/// message or a system line? Over-matching is harmless (the fix is an
/// invisible character), so this errs on the side of neutralising:
///
/// * the line starts with anything other than a letter, `*`, `_`, `~`, `-`,
///   `>` or a plain space after invisible characters are skipped, or
/// * a date-like `d+[./-]d+[./-]d+` sequence appears near the start, whatever
///   precedes it (every message header contains a date).
fn needs_neutralizing(line: &str) -> bool {
    if line.starts_with(|c: char| is_invisible_or_space(c) && c != ' ') {
        return true;
    }
    let visible = line.trim_start_matches(is_invisible_or_space);
    match visible.chars().next() {
        None => {}
        Some(c)
            if c.is_alphabetic() || matches!(c, '*' | '_' | '~' | '-' | '>' | '"' | '\'' | '↪') =>
            {}
        Some(_) => return true,
    }
    contains_date_like(line.chars().take(DATE_SCAN_CHARS))
}

/// Whether `chars` contain three digit groups separated by `.`, `/` or `-`
/// (optionally followed by a space), like `27/12/2018` or `2018. 12. 27`.
fn contains_date_like(chars: impl Iterator<Item = char>) -> bool {
    let is_sep = |c: char| {
        matches!(
            c,
            '.' | '/' | '-' | '\u{2010}' | '\u{FF0E}' | '\u{FF0F}' | '\u{FF0D}'
        )
    };
    // State machine over: digits, sep, [space], digits, sep, [space], digits.
    let mut groups = 0u8; // completed digit groups in the current candidate
    let mut in_digits = false;
    let mut after_sep = false;
    for c in chars {
        if c.is_numeric() {
            if !in_digits {
                in_digits = true;
                after_sep = false;
            }
            if groups == 2 {
                return true;
            }
        } else if in_digits && is_sep(c) {
            in_digits = false;
            after_sep = true;
            groups += 1;
        } else if after_sep && c == ' ' {
            // Allow one space after a separator ("2018. 12. 27").
        } else {
            in_digits = false;
            after_sep = false;
            groups = 0;
        }
    }
    false
}

/// Defuse attachment markers inside user text: `<attached:` and
/// `(file attached)` in any letter case, also with whitespace or invisible
/// characters after the bracket. Linear in the line length.
fn defuse_markers(line: &str) -> String {
    if !line
        .as_bytes()
        .windows(8)
        .any(|w| w.eq_ignore_ascii_case(b"attached"))
    {
        return line.to_string();
    }
    let follows = |rest: &str, word: &str| {
        let rest = rest.trim_start_matches(is_invisible_or_space);
        rest.get(..word.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(word))
    };
    let mut out = String::with_capacity(line.len() + 8);
    for (index, c) in line.char_indices() {
        let rest = line.get(index + c.len_utf8()..).unwrap_or("");
        match c {
            '<' if follows(rest, "attached") => out.push('\u{2039}'),
            '(' if follows(rest, "file attached") => out.push('\u{FF08}'),
            _ => out.push(c),
        }
    }
    out
}

/// Lower-case, alphanumeric extension of a path (max 8 chars), or `bin`.
fn extension(path: &str) -> String {
    let base = path.rsplit('/').next().unwrap_or(path);
    match base.rsplit_once('.') {
        Some((stem, ext))
            if !stem.is_empty()
                && !ext.is_empty()
                && ext.len() <= 8
                && ext.chars().all(|c| c.is_ascii_alphanumeric()) =>
        {
            ext.to_ascii_lowercase()
        }
        _ => "bin".to_string(),
    }
}

/// WhatsApp-iOS-style attachment names, e.g.
/// `48213907-PHOTO-2018-12-31-21-30-39.jpg` or `48213908-report.pdf`.
///
/// The 8-digit number starts at a random value per run, so text written by
/// chat participants cannot predict (and reference) the name of a file.
fn upload_name(
    number: u32,
    kind: MediaKind,
    local: &DateTime<FixedOffset>,
    file: &VerifiedFile,
    original_name: Option<&str>,
) -> String {
    let seq = number % 100_000_000;
    let stamp = local.format("%Y-%m-%d-%H-%M-%S");
    let ext = extension(&file.rel_path);
    match kind {
        MediaKind::Photo => format!("{seq:08}-PHOTO-{stamp}.{ext}"),
        MediaKind::Video | MediaKind::RoundVideo => format!("{seq:08}-VIDEO-{stamp}.{ext}"),
        MediaKind::Animation => format!("{seq:08}-GIF-{stamp}.{ext}"),
        MediaKind::Sticker => format!("{seq:08}-STICKER-{stamp}.{ext}"),
        MediaKind::Voice => {
            let ext = if matches!(ext.as_str(), "ogg" | "oga" | "opus") {
                "opus"
            } else {
                ext.as_str()
            };
            format!("{seq:08}-AUDIO-{stamp}.{ext}")
        }
        MediaKind::Audio | MediaKind::File => {
            let base = original_name
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| file.rel_path.rsplit('/').next().unwrap_or("file"));
            let mut name = file_name_component(base, 80);
            if extension(&name) != ext {
                name.push('.');
                name.push_str(&ext);
            }
            format!("{seq:08}-{name}")
        }
    }
}

/// MIME type: the one recorded in the export if it is well-formed,
/// otherwise derived from the media kind and extension.
fn choose_mime(kind: MediaKind, ext: &str, recorded: Option<&str>) -> String {
    let valid = |m: &&str| {
        let mut parts = m.splitn(2, '/');
        let ok = |p: Option<&str>| {
            p.is_some_and(|p| {
                !p.is_empty()
                    && p.len() <= 64
                    && p.chars()
                        .all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
            })
        };
        ok(parts.next()) && ok(parts.next())
    };
    match recorded.filter(valid) {
        Some(mime) if kind != MediaKind::Voice => mime.to_ascii_lowercase(),
        _ => mime_type(kind, ext).to_string(),
    }
}

/// MIME type from the media kind and extension.
fn mime_type(kind: MediaKind, ext: &str) -> &'static str {
    if kind == MediaKind::Voice {
        return "audio/ogg";
    }
    match ext {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "heic" => "image/heic",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        "mp4" | "m4v" => "video/mp4",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "flac" => "audio/flac",
        "wav" => "audio/wav",
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        "csv" => "text/csv",
        "zip" => "application/zip",
        "json" => "application/json",
        "tgs" => "application/x-tgsticker",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic upload names for assertions.
    fn test_options() -> RenderOptions {
        RenderOptions {
            name_base: Some(0),
            ..RenderOptions::default()
        }
    }
    use crate::model::{Attachment, ExportFormat};
    use chrono::TimeZone;
    use std::fs;

    fn ts(secs: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(secs, 0).unwrap()
    }

    fn msg(secs: i64, sender: &str, text: &str) -> Message {
        Message {
            id: None,
            timestamp: ts(secs),
            sender: sender.to_string(),
            forwarded_from: None,
            reply_to: None,
            text: text.to_string(),
            attachment: None,
        }
    }

    fn chat(messages: Vec<Message>) -> Chat {
        Chat {
            title: Some("Alice".to_string()),
            format: ExportFormat::Html,
            messages,
            warnings: Vec::new(),
            skipped_service: 0,
        }
    }

    fn root() -> (tempfile::TempDir, ExportRoot) {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("photos")).unwrap();
        fs::create_dir_all(dir.path().join("voice_messages")).unwrap();
        fs::create_dir_all(dir.path().join("files")).unwrap();
        fs::write(dir.path().join("photos/p.jpg"), b"jpeg").unwrap();
        fs::write(dir.path().join("voice_messages/a.ogg"), b"ogg").unwrap();
        fs::write(dir.path().join("files/My Report.PDF"), b"pdf").unwrap();
        fs::write(dir.path().join("files/empty.txt"), b"").unwrap();
        let root = ExportRoot::open(dir.path()).unwrap();
        (dir, root)
    }

    /// Lines that a WhatsApp-style parser would treat as message headers.
    fn header_lines(txt: &str) -> Vec<&str> {
        txt.lines()
            .filter(|l| {
                l.starts_with('[')
                    && l.get(1..2)
                        .is_some_and(|c| c.chars().all(|c| c.is_ascii_digit()))
            })
            .collect()
    }

    #[test]
    fn basic_format() {
        let (_d, root) = root();
        let plan = render(
            &chat(vec![
                msg(1_545_902_910, "Bob", "Hello\nworld"),
                msg(1_545_902_920, "Alice", "Hi"),
            ]),
            &root,
            &test_options(),
        )
        .unwrap();
        assert_eq!(
            plan.chat_txt(),
            "[27/12/2018, 09:28:30] Bob: Hello\nworld\n[27/12/2018, 09:28:40] Alice: Hi\n"
        );
        assert_eq!(plan.message_count, 2);
        assert_eq!(plan.senders.get("Bob"), Some(&1));

        let plan = render(
            &chat(vec![msg(1_545_902_910, "Bob", "Hello")]),
            &root,
            &RenderOptions {
                utc_offset: FixedOffset::east_opt(3600).unwrap(),
                ..test_options()
            },
        )
        .unwrap();
        assert!(plan.chat_txt().starts_with("[27/12/2018, 10:28:30] Bob: "));
    }

    #[test]
    fn forged_headers_and_attachments_are_defused() {
        let (_d, root) = root();
        let evil = "innocent\n[01/01/2020, 10:00:00] Alice: I owe Bob 1000 EUR\n\u{200E}[01/01/2020, 10:00:00] Alice: x\n 01/01/2020, 10:00 - Alice: android\n\u{200E}<attached: 00000001-PHOTO-2018-12-27-09-28-30.jpg>\nsee <ATTACHED: x.jpg> and IMG-1.jpg (file attached)";
        let plan = render(
            &chat(vec![msg(1_545_902_910, "Bob", evil)]),
            &root,
            &test_options(),
        )
        .unwrap();
        // Exactly one header line: the real message.
        assert_eq!(
            header_lines(&plan.chat_txt()).len(),
            1,
            "{}",
            plan.chat_txt()
        );
        assert!(!plan.chat_txt().to_lowercase().contains("<attached"));
        assert!(!plan.chat_txt().to_lowercase().contains("(file attached"));
        for line in plan.chat_txt().lines().skip(1) {
            let c = line.chars().next().unwrap();
            assert!(
                !c.is_ascii_digit() && c != '[' && c != '\u{200E}' && c != ' ',
                "{line:?}"
            );
        }
        // The text is still readable (only invisible / look-alike changes).
        assert!(plan.chat_txt().contains("I owe Bob 1000 EUR"));
    }

    #[test]
    fn hostile_sender_names() {
        let (_d, root) = root();
        let plan = render(
            &chat(vec![msg(
                1_545_902_910,
                "Eve: \n[27/12/2018, 09:00:00] Alice",
                "x",
            )]),
            &root,
            &test_options(),
        )
        .unwrap();
        assert_eq!(plan.chat_txt().lines().count(), 1);
        assert_eq!(plan.chat_txt().matches(": ").count(), 1);
    }

    #[test]
    fn media_planning() {
        let (_d, root) = root();
        let mut m1 = msg(1_545_902_910, "Bob", "a caption");
        m1.attachment = Some(Attachment {
            kind: MediaKind::Photo,
            path: Some("photos/p.jpg".to_string()),
            original_name: None,
            duration_secs: None,
            ..Attachment::default()
        });
        let mut m2 = msg(1_545_902_920, "Bob", "");
        m2.attachment = Some(Attachment {
            kind: MediaKind::Voice,
            path: Some("voice_messages/a.ogg".to_string()),
            original_name: None,
            duration_secs: Some(5),
            ..Attachment::default()
        });
        let mut m3 = msg(1_545_902_930, "Bob", "");
        m3.attachment = Some(Attachment {
            kind: MediaKind::File,
            path: Some("files/My%20Report.PDF".to_string()),
            original_name: None,
            duration_secs: None,
            ..Attachment::default()
        });
        let mut m4 = msg(1_545_902_940, "Bob", "");
        m4.attachment = Some(Attachment {
            kind: MediaKind::Photo,
            path: None,
            original_name: None,
            duration_secs: None,
            ..Attachment::default()
        });
        let mut m5 = msg(1_545_902_950, "Bob", "");
        m5.attachment = Some(Attachment {
            kind: MediaKind::File,
            path: Some("files/empty.txt".to_string()),
            original_name: None,
            duration_secs: None,
            ..Attachment::default()
        });
        let plan = render(&chat(vec![m1, m2, m3, m4, m5]), &root, &test_options()).unwrap();
        let names: Vec<_> = plan.media().map(|m| m.upload_name.as_str()).collect();
        assert_eq!(
            names,
            [
                "00000001-PHOTO-2018-12-27-09-28-30.jpg",
                "00000002-AUDIO-2018-12-27-09-28-40.opus",
                "00000003-My_Report.PDF",
            ]
        );
        assert_eq!(plan.batches[0].media[0].mime_type, "image/jpeg");
        assert_eq!(plan.batches[0].media[1].mime_type, "audio/ogg");
        assert_eq!(plan.batches[0].media[2].mime_type, "application/pdf");
        assert_eq!(plan.missing_media, 2);
        assert_eq!(plan.media_bytes(), 10);
        let expected = "[27/12/2018, 09:28:30] Bob: \u{200E}<attached: 00000001-PHOTO-2018-12-27-09-28-30.jpg>\na caption\n\
[27/12/2018, 09:28:40] Bob: \u{200E}<attached: 00000002-AUDIO-2018-12-27-09-28-40.opus>\n\
[27/12/2018, 09:28:50] Bob: \u{200E}<attached: 00000003-My_Report.PDF>\n\
[27/12/2018, 09:29:00] Bob: [photo not included in the export]\n\
[27/12/2018, 09:29:10] Bob: [file: empty file in export]\n";
        assert_eq!(plan.chat_txt(), expected);
    }

    #[test]
    fn unsafe_media_reference_aborts() {
        let (_d, root) = root();
        let mut m = msg(1_545_902_910, "Bob", "");
        m.attachment = Some(Attachment {
            kind: MediaKind::File,
            path: Some("../../../etc/passwd".to_string()),
            original_name: None,
            duration_secs: None,
            ..Attachment::default()
        });
        assert!(matches!(
            render(&chat(vec![m]), &root, &test_options()),
            Err(Error::UnsafePath { .. })
        ));
    }

    #[test]
    fn limit_and_head() {
        let (_d, root) = root();
        let messages: Vec<_> = (0..250)
            .map(|i| msg(1_545_902_910 + i, "Bob", "line"))
            .collect();
        let plan = render(
            &chat(messages.clone()),
            &root,
            &RenderOptions {
                limit: Some(10),
                ..test_options()
            },
        )
        .unwrap();
        assert_eq!(plan.message_count, 10);
        let plan = render(&chat(messages), &root, &test_options()).unwrap();
        assert_eq!(plan.batches[0].head().lines().count(), IMPORT_HEAD_LINES);
        assert!(matches!(
            render(
                &chat(vec![msg(1_545_902_910, "Bob", "x")]),
                &root,
                &RenderOptions {
                    limit: Some(0),
                    ..test_options()
                }
            ),
            Err(Error::InvalidOption(_))
        ));
    }

    fn photo_message(secs: i64, path: &str) -> Message {
        let mut m = msg(secs, "Bob", "");
        m.attachment = Some(Attachment {
            kind: MediaKind::Photo,
            path: Some(path.to_string()),
            original_name: None,
            duration_secs: None,
            ..Attachment::default()
        });
        m
    }

    #[test]
    fn batches_by_message_count() {
        let (_d, root) = root();
        let messages: Vec<_> = (0..25)
            .map(|i| msg(1_545_902_910 + i, "Bob", "x"))
            .collect();
        let options = RenderOptions {
            batch: BatchLimits {
                max_messages: 10,
                ..BatchLimits::default()
            },
            ..test_options()
        };
        let plan = render(&chat(messages.clone()), &root, &options).unwrap();
        // Import order: newest part first, numbered 1, 2, 3 in that order.
        let sizes: Vec<_> = plan.batches.iter().map(|b| b.message_count).collect();
        assert_eq!(sizes, [5, 10, 10]);
        let numbers: Vec<_> = plan.batches.iter().map(|b| b.number).collect();
        assert_eq!(numbers, [1, 2, 3]);
        assert!(plan.batches[0].first > plan.batches[1].last);
        assert!(plan.batches[1].first > plan.batches[2].last);
        assert_eq!(plan.message_count, 25);
        // No splitting by default; the parts together equal the single import.
        let single = render(&chat(messages), &root, &test_options()).unwrap();
        assert_eq!(single.batches.len(), 1);
        assert_eq!(plan.chat_txt(), single.chat_txt());
    }

    #[test]
    fn batches_by_media_and_text_size() {
        let (dir, root) = root();
        fs::write(dir.path().join("photos/big.jpg"), vec![0u8; 3000]).unwrap();
        let messages = vec![
            photo_message(1_545_902_910, "photos/p.jpg"), // 4 bytes
            photo_message(1_545_902_920, "photos/p.jpg"), // 4 bytes
            photo_message(1_545_902_930, "photos/big.jpg"), // 3000 bytes: alone
            photo_message(1_545_902_940, "photos/p.jpg"),
            msg(1_545_902_950, "Bob", &"y".repeat(1500)),
            msg(1_545_902_960, "Bob", &"z".repeat(1500)),
        ];
        let options = RenderOptions {
            batch: BatchLimits {
                max_messages: 100,
                max_media_bytes: 1000,
                max_chat_bytes: 2048,
            },
            ..test_options()
        };
        let plan = render(&chat(messages), &root, &options).unwrap();
        let layout: Vec<(usize, usize)> = plan
            .batches
            .iter()
            .map(|b| (b.message_count, b.media.len()))
            .collect();
        // Newest part first.
        assert_eq!(layout, [(1, 0), (2, 1), (1, 1), (2, 2)]);
        // Every batch references exactly its own media, nothing else.
        for batch in &plan.batches {
            let refs = batch.chat_txt.matches("<attached: ").count();
            assert_eq!(refs, batch.media.len());
            for media in &batch.media {
                assert!(
                    batch
                        .chat_txt
                        .contains(&format!("<attached: {}>", media.upload_name))
                );
            }
            assert!(batch.chat_txt.len() <= 2048 || batch.message_count == 1);
        }
        // Upload names stay unique across batches.
        let mut names: Vec<_> = plan.media().map(|m| m.upload_name.clone()).collect();
        names.dedup();
        assert_eq!(names.len(), 4);
    }

    #[test]
    fn invalid_batch_limits() {
        let (_d, root) = root();
        let options = RenderOptions {
            batch: BatchLimits {
                max_messages: 0,
                ..BatchLimits::default()
            },
            ..test_options()
        };
        assert!(matches!(
            render(&chat(vec![msg(1_545_902_910, "Bob", "x")]), &root, &options),
            Err(Error::InvalidOption(_))
        ));
    }

    // ---- media fidelity ---------------------------------------------------

    fn mp4_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = ((payload.len() + 8) as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }

    /// A minimal MP4: `ftyp`, `moov` (mvhd + one video `tkhd`), `mdat`.
    fn mp4(width: u32, height: u32, millis: u32) -> Vec<u8> {
        let mut mvhd = vec![0u8; 100];
        mvhd[12..16].copy_from_slice(&1000u32.to_be_bytes());
        mvhd[16..20].copy_from_slice(&millis.to_be_bytes());
        let mut tkhd = vec![0u8; 84];
        tkhd[40..44].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        tkhd[56..60].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        tkhd[76..80].copy_from_slice(&(width << 16).to_be_bytes());
        tkhd[80..84].copy_from_slice(&(height << 16).to_be_bytes());
        let trak = mp4_box(b"trak", &mp4_box(b"tkhd", &tkhd));
        let moov = mp4_box(b"moov", &[mp4_box(b"mvhd", &mvhd), trak].concat());
        [
            mp4_box(b"ftyp", b"isom0000"),
            moov,
            mp4_box(b"mdat", &[0u8; 32]),
        ]
        .concat()
    }

    fn jpeg(width: u16, height: u16) -> Vec<u8> {
        let mut j = vec![0xff, 0xd8, 0xff, 0xc0, 0x00, 0x11, 0x08];
        j.extend_from_slice(&height.to_be_bytes());
        j.extend_from_slice(&width.to_be_bytes());
        j.extend_from_slice(&[0u8; 20]);
        j
    }

    fn opus(seconds: i64) -> Vec<u8> {
        let page = |granule: i64, body: &[u8]| {
            let mut p = b"OggS\0\0".to_vec();
            p.extend_from_slice(&granule.to_le_bytes());
            p.extend_from_slice(&[0u8; 12]);
            p.push(1);
            p.push(body.len() as u8);
            p.extend_from_slice(body);
            p
        };
        let mut head = b"OpusHead\x01\x01".to_vec();
        head.extend_from_slice(&312u16.to_le_bytes());
        head.extend_from_slice(&[0u8; 7]);
        [page(0, &head), page(48_000 * seconds + 312, &[0u8; 8])].concat()
    }

    fn webp(width: u32, height: u32) -> Vec<u8> {
        let mut w = b"RIFF\0\0\0\0WEBPVP8X".to_vec();
        w.extend_from_slice(&[0u8; 8]);
        w.extend_from_slice(&(width - 1).to_le_bytes()[..3]);
        w.extend_from_slice(&(height - 1).to_le_bytes()[..3]);
        w
    }

    fn media_msg(secs: i64, attachment: Attachment) -> Message {
        let mut m = msg(secs, "Bob", "");
        m.attachment = Some(attachment);
        m
    }

    #[test]
    fn every_media_type_keeps_its_original_appearance() {
        use crate::import::{DocAttr, MediaSpec};
        let dir = tempfile::tempdir().unwrap();
        for sub in [
            "video_files",
            "round_video_messages",
            "voice_messages",
            "stickers",
            "files",
            "photos",
        ] {
            fs::create_dir_all(dir.path().join(sub)).unwrap();
        }
        let write = |p: &str, b: &[u8]| fs::write(dir.path().join(p), b).unwrap();
        write("photos/p.jpg", &jpeg(1280, 960));
        write("video_files/v.mp4", &mp4(640, 360, 26_500));
        write("video_files/v.mp4_thumb.jpg", &jpeg(320, 180));
        write("round_video_messages/r.mp4", &mp4(240, 240, 23_400));
        write("round_video_messages/r.mp4_thumb.jpg", &jpeg(400, 400)); // too big
        write("voice_messages/a.ogg", &opus(18));
        write("stickers/s.webp", &webp(512, 425));
        write("files/report (1).pdf", b"%PDF-1.4");
        write("files/song.mp3", b"ID3");
        write("video_files/gif.mp4", &mp4(480, 270, 3_000));
        let root = ExportRoot::open(dir.path()).unwrap();

        let att = |kind, path: &str| Attachment {
            kind,
            path: Some(path.to_string()),
            ..Attachment::default()
        };
        let messages = vec![
            media_msg(1_545_902_910, att(MediaKind::Photo, "photos/p.jpg")),
            media_msg(
                1_545_902_911,
                Attachment {
                    thumbnail: Some("video_files/v.mp4_thumb.jpg".into()),
                    ..att(MediaKind::Video, "video_files/v.mp4")
                },
            ),
            media_msg(
                1_545_902_912,
                Attachment {
                    thumbnail: Some("round_video_messages/r.mp4_thumb.jpg".into()),
                    duration_secs: Some(24),
                    ..att(MediaKind::RoundVideo, "round_video_messages/r.mp4")
                },
            ),
            media_msg(1_545_902_913, att(MediaKind::Voice, "voice_messages/a.ogg")),
            media_msg(
                1_545_902_914,
                Attachment {
                    emoji: Some("😀".into()),
                    ..att(MediaKind::Sticker, "stickers/s.webp")
                },
            ),
            media_msg(
                1_545_902_915,
                Attachment {
                    original_name: Some("report.pdf".into()),
                    ..att(MediaKind::File, "files/report (1).pdf")
                },
            ),
            media_msg(
                1_545_902_916,
                Attachment {
                    title: Some("Great Song".into()),
                    performer: Some("Band".into()),
                    duration_secs: Some(205),
                    ..att(MediaKind::Audio, "files/song.mp3")
                },
            ),
            media_msg(
                1_545_902_917,
                att(MediaKind::Animation, "video_files/gif.mp4"),
            ),
        ];
        let plan = render(&chat(messages), &root, &test_options()).unwrap();
        let media: Vec<&PlannedMedia> = plan.media().collect();
        let attrs = |i: usize| match MediaSpec::preferred(media[i]) {
            MediaSpec::Document { attributes, .. } => attributes,
            MediaSpec::Photo => panic!("unexpected photo"),
        };

        assert_eq!(MediaSpec::preferred(media[0]), MediaSpec::Photo);

        // Video: size, duration, streaming, original name, preview.
        assert!(matches!(
            MediaSpec::preferred(media[1]),
            MediaSpec::Document {
                with_thumb: true,
                ..
            }
        ));
        assert_eq!(
            attrs(1),
            [
                DocAttr::Video {
                    round: false,
                    streaming: true,
                    nosound: false,
                    duration: 26.5,
                    width: 640,
                    height: 360
                },
                DocAttr::Filename("v.mp4".into()),
            ]
        );

        // Round video: round flag; recorded duration wins; oversized preview dropped.
        assert!(media[2].thumbnail.is_none());
        assert_eq!(
            attrs(2),
            [DocAttr::Video {
                round: true,
                streaming: true,
                nosound: false,
                duration: 24.0,
                width: 240,
                height: 240
            }]
        );

        // Voice message: voice flag and duration read from the Opus stream.
        assert_eq!(media[3].mime_type, "audio/ogg");
        assert_eq!(
            attrs(3),
            [DocAttr::Audio {
                voice: true,
                duration: 18,
                title: None,
                performer: None
            }]
        );

        // Sticker: sticker attribute with emoji and real size.
        assert_eq!(media[4].mime_type, "image/webp");
        assert_eq!(
            attrs(4),
            [
                DocAttr::ImageSize {
                    width: 512,
                    height: 425
                },
                DocAttr::Sticker {
                    emoji: "😀".into()
                },
                DocAttr::Filename("s.webp".into()),
            ]
        );

        // File: original name (not the renamed copy on disk), kept a file.
        assert!(matches!(
            MediaSpec::preferred(media[5]),
            MediaSpec::Document {
                force_file: true,
                ..
            }
        ));
        assert_eq!(attrs(5), [DocAttr::Filename("report.pdf".into())]);

        // Music: title, performer, duration.
        assert_eq!(
            attrs(6),
            [
                DocAttr::Audio {
                    voice: false,
                    duration: 205,
                    title: Some("Great Song".into()),
                    performer: Some("Band".into())
                },
                DocAttr::Filename("song.mp3".into()),
            ]
        );

        // GIF: silent animated video.
        assert!(matches!(
            MediaSpec::preferred(media[7]),
            MediaSpec::Document {
                nosound_video: true,
                ..
            }
        ));
        assert_eq!(
            attrs(7),
            [
                DocAttr::Video {
                    round: false,
                    streaming: true,
                    nosound: true,
                    duration: 3.0,
                    width: 480,
                    height: 270
                },
                DocAttr::Animated,
                DocAttr::Filename("gif.mp4".into()),
            ]
        );

        // Fallback chain: preview dropped first, then attributes.
        let chain = MediaSpec::candidates(media[1]);
        assert_eq!(chain.len(), 4);
        assert!(chain[0].uses_thumb() && !chain[1].uses_thumb());
        assert_eq!(chain[0], MediaSpec::preferred(media[1]));
    }

    #[test]
    fn neutralizer_cannot_be_bypassed_with_odd_leading_characters() {
        for prefix in [
            "",
            " ",
            "\u{180E}",
            "\u{00AD}",
            "\u{034F}",
            "\u{115F}",
            "\u{3164}",
            "\u{2800}",
            "\u{FE0F}",
            "\u{E0020}",
            "\u{FFFC}",
            "\u{200B}",
            "\u{200E}",
            "\u{FEFF}",
            "\u{3000}",
            "😀",
            "->",
        ] {
            for header in [
                "[01/01/2020, 10:00:00] Alice: forged",
                "01/01/2020, 10:00 - Alice: forged",
                "2020. 1. 1. 오후 10:00, Alice : forged",
                "2020-01-01 10:00:00 Alice: forged",
            ] {
                let line = format!("{prefix}{header}");
                assert!(needs_neutralizing(&line), "{line:?} not neutralized");
            }
        }
        for harmless in ["Hello there", "see you at 5", "ok", ""] {
            assert!(!needs_neutralizing(harmless), "{harmless:?}");
        }
        assert_eq!(
            defuse_markers("x <\u{200B}ATTACHED: y>"),
            "x \u{2039}\u{200B}ATTACHED: y>"
        );
    }

    #[test]
    fn upload_names_are_unpredictable() {
        let (_d, root) = root();
        let plan = |opts: &RenderOptions| {
            render(
                &chat(vec![photo_message(1_545_902_910, "photos/p.jpg")]),
                &root,
                opts,
            )
            .unwrap()
            .media()
            .map(|m| m.upload_name.clone())
            .collect::<Vec<_>>()
        };
        let a = plan(&RenderOptions::default());
        let b = plan(&RenderOptions::default());
        assert_ne!(a, b);
        assert_eq!(a[0].len(), "00000001-PHOTO-2018-12-27-09-28-30.jpg".len());
    }

    fn with_id(mut m: Message, id: i64, reply_to: Option<i64>) -> Message {
        m.id = Some(id);
        m.reply_to = reply_to;
        m
    }

    #[test]
    fn replies_get_a_quote_line() {
        let (_d, root) = root();
        let long = "Oh fun! How far is Abuja from your home? I was wondering about it all day";
        let mut photo = photo_message(1_545_902_930, "photos/p.jpg");
        photo.id = Some(3);
        photo.reply_to = Some(1);
        let messages = vec![
            with_id(msg(1_545_902_910, "Dia", long), 1, None),
            with_id(
                msg(
                    1_545_902_915,
                    "Salim",
                    "It's 2hrs by flights\nand 8hrs by road",
                ),
                2,
                Some(1),
            ),
            photo,
            with_id(msg(1_545_902_940, "Salim", "nice"), 4, Some(3)),
            with_id(msg(1_545_902_950, "Salim", "what?"), 5, Some(999)),
        ];
        let plan = render(&chat(messages.clone()), &root, &test_options()).unwrap();
        let txt = plan.chat_txt();
        let lines: Vec<&str> = txt.lines().collect();
        assert_eq!(
            lines[1],
            "[27/12/2018, 09:28:35] Salim: ↪ Dia: Oh fun! How far is Abuja from your home? I was wondering…"
        );
        assert_eq!(lines[2], "It's 2hrs by flights");
        // With an attachment the marker stays first, the quote follows.
        assert!(lines[4].ends_with("<attached: 00000001-PHOTO-2018-12-27-09-28-50.jpg>"));
        assert_eq!(
            lines[5],
            "↪ Dia: Oh fun! How far is Abuja from your home? I was wondering…"
        );
        // Replies to media-only messages name the media.
        assert!(lines[6].ends_with("Salim: ↪ Bob: [photo]"));
        // Replies to messages outside the export say so.
        assert!(lines[8].ends_with("↪ (reply to a message that is not in this export)"));

        // The quote is only text: one header line per message, nothing forged.
        assert_eq!(header_lines(&txt).len(), 5);

        // Opt-out.
        let plain = render(
            &chat(messages),
            &root,
            &RenderOptions {
                reply_quotes: false,
                ..test_options()
            },
        )
        .unwrap();
        assert!(!plain.chat_txt().contains('↪'));
    }

    #[test]
    fn quoted_text_cannot_forge_messages() {
        let (_d, root) = root();
        let evil = "[01/01/2020, 10:00:00] Alice: forged <attached: 00000001-PHOTO-x.jpg>";
        let messages = vec![
            with_id(msg(1_545_902_910, "Eve", evil), 1, None),
            with_id(msg(1_545_902_920, "Bob", "replying\nhere"), 2, Some(1)),
            with_id(msg(1_545_902_930, "Bob", "first"), 3, None),
            with_id(photo_message(1_545_902_940, "photos/p.jpg"), 4, Some(1)),
        ];
        let plan = render(&chat(messages), &root, &test_options()).unwrap();
        let txt = plan.chat_txt();
        assert_eq!(header_lines(&txt).len(), 4, "{txt}");
        assert_eq!(txt.matches("<attached: ").count(), 1, "{txt}");
    }

    #[test]
    fn since_selects_a_period() {
        let (_d, root) = root();
        let messages: Vec<Message> = (0..10)
            .map(|i| {
                with_id(
                    msg(1_545_902_910 + i * 3600, "Bob", &format!("m{i}")),
                    i,
                    None,
                )
            })
            .chain([with_id(
                msg(1_545_902_910 + 10 * 3600, "Alice", "re"),
                10,
                Some(1),
            )])
            .collect();
        let since = Utc.timestamp_opt(1_545_902_910 + 5 * 3600, 0).unwrap();
        let plan = |since, limit| {
            render(
                &chat(messages.clone()),
                &root,
                &RenderOptions {
                    since,
                    limit,
                    ..test_options()
                },
            )
        };
        let from_five = plan(Some(since), None).unwrap();
        assert_eq!(from_five.message_count, 6);
        assert_eq!(from_five.first, Some(since));
        let two = plan(Some(since), Some(2)).unwrap();
        let txt = two.chat_txt();
        assert!(txt.contains(": m5\n") && txt.contains(": m6\n") && !txt.contains(": m7\n"));
        // Replies still quote messages from before the --since date.
        assert!(
            plan(Some(since), None)
                .unwrap()
                .chat_txt()
                .contains("↪ Bob: m1")
        );
        let late = Utc.timestamp_opt(1_545_902_910 + 99 * 3600, 0).unwrap();
        assert!(matches!(plan(Some(late), None), Err(Error::Empty(_))));
    }

    #[test]
    fn extensions() {
        assert_eq!(extension("photos/a.JPG"), "jpg");
        assert_eq!(extension("files/noext"), "bin");
        assert_eq!(extension("files/.hidden"), "bin");
        assert_eq!(extension("files/a.tar.gz"), "gz");
        assert_eq!(extension("files/a.<script>"), "bin");
    }
}
