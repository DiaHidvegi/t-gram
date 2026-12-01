//! Parser for Telegram Desktop's machine-readable JSON export
//! (`result.json` of a single-chat export).
//!
//! The file is untrusted and can be very large, so it is parsed as a stream:
//!
//! * each message is converted as soon as it has been read;
//! * every message has a byte budget ([`MAX_JSON_MESSAGE_BYTES`]) enforced
//!   by the reader itself, so no single message can use unbounded memory;
//! * fields are read with small, lenient, capped types instead of generic
//!   JSON values, so unexpected structures are skipped, not built in memory.

use std::cell::Cell;
use std::fmt;
use std::io::{self, BufReader, Read};
use std::marker::PhantomData;
use std::rc::Rc;

use serde::Deserialize;
use serde::de::{self, DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};

use super::time;
use crate::error::{Error, Result};
use crate::limits::{
    MAX_JSON_FILE_BYTES, MAX_JSON_MESSAGE_BYTES, MAX_MESSAGE_TEXT_BYTES, MAX_MESSAGES,
    MAX_TOTAL_TEXT_BYTES,
};
use crate::model::{Attachment, Chat, ExportFormat, MediaKind, Message};
use crate::safe_fs::ExportRoot;
use crate::sanitize::{clean_name, normalize_text};

/// Cap for plain string fields (names, paths, MIME types…).
const MAX_FIELD_BYTES: usize = 4096;
/// Most list items read from a poll.
const MAX_LIST_ITEMS: usize = 100;

// ---------------------------------------------------------------------------
// Lenient, bounded field types

fn truncate(mut s: String, cap: usize) -> String {
    if s.len() > cap {
        let mut end = cap;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
    s
}

/// Drain a sequence without keeping anything.
fn drain_seq<'de, A: SeqAccess<'de>>(mut seq: A) -> Result<(), A::Error> {
    while seq.next_element::<IgnoredAny>()?.is_some() {}
    Ok(())
}

/// Drain a map without keeping anything.
fn drain_map<'de, A: MapAccess<'de>>(mut map: A) -> Result<(), A::Error> {
    while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
    Ok(())
}

/// Any scalar as a capped string; arrays and objects are skipped.
#[derive(Debug, Default, Clone)]
struct Capped(Option<String>);

impl<'de> Deserialize<'de> for Capped {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Capped;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a value")
            }
            fn visit_str<E>(self, v: &str) -> Result<Capped, E> {
                Ok(Capped(Some(truncate(
                    v.chars().take(MAX_FIELD_BYTES).collect(),
                    MAX_FIELD_BYTES,
                ))))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Capped, E> {
                Ok(Capped(Some(v.to_string())))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Capped, E> {
                Ok(Capped(Some(v.to_string())))
            }
            fn visit_f64<E>(self, v: f64) -> Result<Capped, E> {
                Ok(Capped(Some(v.to_string())))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Capped, E> {
                Ok(Capped(None))
            }
            fn visit_unit<E>(self) -> Result<Capped, E> {
                Ok(Capped(None))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Capped, A::Error> {
                drain_seq(seq)?;
                Ok(Capped(None))
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Capped, A::Error> {
                drain_map(map)?;
                Ok(Capped(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

impl Capped {
    fn get(&self) -> Option<&str> {
        self.0.as_deref()
    }
    fn number(&self) -> Option<f64> {
        self.0
            .as_deref()?
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|n| n.is_finite())
    }
    fn whole(&self) -> Option<u32> {
        let n = self.number()?;
        (n >= 0.0 && n <= f64::from(u32::MAX)).then(|| n.round() as u32)
    }
}

/// Telegram's message text: a string, or a list of strings and entity
/// objects `{ "type": …, "text": …, "href"? }`. Capped; everything else is
/// skipped.
#[derive(Debug, Default, Clone)]
struct RichText(String);

impl RichText {
    fn push(&mut self, piece: &str) {
        let room = MAX_MESSAGE_TEXT_BYTES.saturating_sub(self.0.len());
        if room > 0 {
            self.0.push_str(&truncate(piece.to_string(), room));
        }
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct TextEntity {
    text: Capped,
    href: Capped,
}

/// One element of a text list.
struct TextPart(Option<(String, Option<String>)>);

impl<'de> Deserialize<'de> for TextPart {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = TextPart;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("text or a text entity")
            }
            fn visit_str<E>(self, v: &str) -> Result<TextPart, E> {
                Ok(TextPart(Some((
                    truncate(v.to_string(), MAX_MESSAGE_TEXT_BYTES),
                    None,
                ))))
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<TextPart, A::Error> {
                let entity = TextEntity::deserialize(de::value::MapAccessDeserializer::new(map))?;
                Ok(TextPart(entity.text.0.map(|t| (t, entity.href.0))))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<TextPart, A::Error> {
                drain_seq(seq)?;
                Ok(TextPart(None))
            }
            fn visit_i64<E>(self, _: i64) -> Result<TextPart, E> {
                Ok(TextPart(None))
            }
            fn visit_u64<E>(self, _: u64) -> Result<TextPart, E> {
                Ok(TextPart(None))
            }
            fn visit_f64<E>(self, _: f64) -> Result<TextPart, E> {
                Ok(TextPart(None))
            }
            fn visit_bool<E>(self, _: bool) -> Result<TextPart, E> {
                Ok(TextPart(None))
            }
            fn visit_unit<E>(self) -> Result<TextPart, E> {
                Ok(TextPart(None))
            }
        }
        deserializer.deserialize_any(V)
    }
}

impl<'de> Deserialize<'de> for RichText {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = RichText;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("message text")
            }
            fn visit_str<E>(self, v: &str) -> Result<RichText, E> {
                let mut text = RichText::default();
                text.push(v);
                Ok(text)
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<RichText, A::Error> {
                let mut text = RichText::default();
                while let Some(TextPart(part)) = seq.next_element::<TextPart>()? {
                    let Some((piece, href)) = part else { continue };
                    text.push(&piece);
                    if let Some(href) = href {
                        let lower = href.to_ascii_lowercase();
                        if (lower.starts_with("https://") || lower.starts_with("http://"))
                            && piece.trim() != href
                        {
                            text.push(&format!(" ({href})"));
                        }
                    }
                }
                Ok(text)
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<RichText, A::Error> {
                drain_map(map)?;
                Ok(RichText::default())
            }
            fn visit_i64<E>(self, _: i64) -> Result<RichText, E> {
                Ok(RichText::default())
            }
            fn visit_u64<E>(self, _: u64) -> Result<RichText, E> {
                Ok(RichText::default())
            }
            fn visit_f64<E>(self, _: f64) -> Result<RichText, E> {
                Ok(RichText::default())
            }
            fn visit_bool<E>(self, _: bool) -> Result<RichText, E> {
                Ok(RichText::default())
            }
            fn visit_unit<E>(self) -> Result<RichText, E> {
                Ok(RichText::default())
            }
        }
        deserializer.deserialize_any(V)
    }
}

impl RichText {
    fn finish(&self) -> String {
        normalize_text(self.0.trim()).trim().to_string()
    }
}

/// An object of type `T`, or `None` for anything that is not an object.
struct Lenient<T>(Option<T>);

impl<T> Default for Lenient<T> {
    fn default() -> Self {
        Lenient(None)
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Lenient<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V<T>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for V<T> {
            type Value = Lenient<T>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object")
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Lenient<T>, A::Error> {
                T::deserialize(de::value::MapAccessDeserializer::new(map)).map(|v| Lenient(Some(v)))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Lenient<T>, A::Error> {
                drain_seq(seq)?;
                Ok(Lenient(None))
            }
            fn visit_str<E>(self, _: &str) -> Result<Lenient<T>, E> {
                Ok(Lenient(None))
            }
            fn visit_i64<E>(self, _: i64) -> Result<Lenient<T>, E> {
                Ok(Lenient(None))
            }
            fn visit_u64<E>(self, _: u64) -> Result<Lenient<T>, E> {
                Ok(Lenient(None))
            }
            fn visit_f64<E>(self, _: f64) -> Result<Lenient<T>, E> {
                Ok(Lenient(None))
            }
            fn visit_bool<E>(self, _: bool) -> Result<Lenient<T>, E> {
                Ok(Lenient(None))
            }
            fn visit_unit<E>(self) -> Result<Lenient<T>, E> {
                Ok(Lenient(None))
            }
        }
        deserializer.deserialize_any(V(PhantomData))
    }
}

/// A list of `T` (capped at [`MAX_LIST_ITEMS`]); anything else is empty.
struct LenientList<T>(Vec<T>);

impl<T> Default for LenientList<T> {
    fn default() -> Self {
        LenientList(Vec::new())
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for LenientList<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct V<T>(PhantomData<T>);
        impl<'de, T: Deserialize<'de>> Visitor<'de> for V<T> {
            type Value = LenientList<T>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a list")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<LenientList<T>, A::Error> {
                let mut items = Vec::new();
                while items.len() < MAX_LIST_ITEMS {
                    match seq.next_element::<T>()? {
                        Some(item) => items.push(item),
                        None => return Ok(LenientList(items)),
                    }
                }
                drain_seq(seq)?;
                Ok(LenientList(items))
            }
            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<LenientList<T>, A::Error> {
                drain_map(map)?;
                Ok(LenientList::default())
            }
            fn visit_str<E>(self, _: &str) -> Result<LenientList<T>, E> {
                Ok(LenientList::default())
            }
            fn visit_i64<E>(self, _: i64) -> Result<LenientList<T>, E> {
                Ok(LenientList::default())
            }
            fn visit_u64<E>(self, _: u64) -> Result<LenientList<T>, E> {
                Ok(LenientList::default())
            }
            fn visit_f64<E>(self, _: f64) -> Result<LenientList<T>, E> {
                Ok(LenientList::default())
            }
            fn visit_bool<E>(self, _: bool) -> Result<LenientList<T>, E> {
                Ok(LenientList::default())
            }
            fn visit_unit<E>(self) -> Result<LenientList<T>, E> {
                Ok(LenientList::default())
            }
        }
        deserializer.deserialize_any(V(PhantomData))
    }
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Location {
    latitude: Capped,
    longitude: Capped,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Contact {
    first_name: Capped,
    last_name: Capped,
    phone_number: Capped,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct PollAnswer {
    text: RichText,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Poll {
    question: RichText,
    answers: LenientList<Lenient<PollAnswer>>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct JsonMessage {
    id: Capped,
    #[serde(rename = "type")]
    kind: Capped,
    date: Capped,
    date_unixtime: Capped,
    from: Capped,
    forwarded_from: Capped,
    reply_to_message_id: Capped,
    text: RichText,
    photo: Capped,
    file: Capped,
    file_name: Capped,
    thumbnail: Capped,
    media_type: Capped,
    mime_type: Capped,
    duration_seconds: Capped,
    width: Capped,
    height: Capped,
    performer: Capped,
    title: Capped,
    sticker_emoji: Capped,
    location_information: Lenient<Location>,
    contact_information: Lenient<Contact>,
    poll: Lenient<Poll>,
}

// ---------------------------------------------------------------------------
// Streaming

/// A reader that fails once more than the current budget has been read. The
/// parser resets the budget before every message.
struct Budgeted<R> {
    inner: R,
    remaining: Rc<Cell<u64>>,
}

impl<R: Read> Read for Budgeted<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self.remaining.get();
        if left == 0 {
            return Err(io::Error::other(format!(
                "a single entry in result.json is larger than {MAX_JSON_MESSAGE_BYTES} bytes"
            )));
        }
        let max = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        let n = self.inner.read(buf.get_mut(..max).unwrap_or_default())?;
        self.remaining.set(left.saturating_sub(n as u64));
        Ok(n)
    }
}

/// Parse `result.json` in `root`.
pub fn load(root: &ExportRoot) -> Result<Chat> {
    let file = root
        .resolve("result.json")?
        .ok_or_else(|| Error::NotAnExport("result.json not found".to_string()))?;
    if file.size > MAX_JSON_FILE_BYTES {
        return Err(Error::TooLarge {
            what: "result.json".to_string(),
            size: file.size,
            limit: MAX_JSON_FILE_BYTES,
        });
    }
    let handle = root.open_file(&file)?;
    parse(BufReader::with_capacity(1 << 20, handle.take(file.size)))
}

fn parse(reader: impl Read) -> Result<Chat> {
    let budget = Rc::new(Cell::new(MAX_JSON_MESSAGE_BYTES));
    let reader = Budgeted {
        inner: reader,
        remaining: Rc::clone(&budget),
    };
    let mut chat = Chat {
        format: ExportFormat::Json,
        ..Chat::default()
    };
    let mut state = State {
        chat: &mut chat,
        budget,
        missing_offset: false,
        text_bytes: 0,
    };
    // serde_json limits recursion depth (128), so deeply nested input is an
    // error rather than a stack overflow.
    let mut deserializer = serde_json::Deserializer::from_reader(reader);
    let top = TopLevel { state: &mut state }
        .deserialize(&mut deserializer)
        .and_then(|top| deserializer.end().map(|()| top))
        .map_err(|e| Error::InvalidExport(format!("result.json: {e}")))?;
    let missing_offset = state.missing_offset;

    if !top.has_messages {
        return Err(if top.has_chats {
            Error::NotAnExport(
                "this is a full-account export; export the single chat you want to import instead"
                    .to_string(),
            )
        } else {
            Error::NotAnExport("result.json has no \"messages\" list".to_string())
        });
    }
    chat.title = top
        .title
        .as_deref()
        .map(clean_name)
        .filter(|t| t != "Unknown");
    if missing_offset {
        chat.warnings.push(
            "some dates have no Unix timestamp; they were interpreted in this computer's time zone"
                .to_string(),
        );
    }
    Ok(chat)
}

struct State<'a> {
    chat: &'a mut Chat,
    budget: Rc<Cell<u64>>,
    missing_offset: bool,
    text_bytes: u64,
}

/// What the top-level object contained besides the messages.
struct TopInfo {
    title: Option<String>,
    has_messages: bool,
    has_chats: bool,
}

/// Visits the top-level object, streaming the `messages` array.
struct TopLevel<'s, 'c> {
    state: &'s mut State<'c>,
}

impl<'de> DeserializeSeed<'de> for TopLevel<'_, '_> {
    type Value = TopInfo;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<TopInfo, D::Error> {
        deserializer.deserialize_map(self)
    }
}

impl<'de> Visitor<'de> for TopLevel<'_, '_> {
    type Value = TopInfo;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a Telegram chat export object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<TopInfo, A::Error> {
        let mut info = TopInfo {
            title: None,
            has_messages: false,
            has_chats: false,
        };
        loop {
            self.state.budget.set(MAX_JSON_MESSAGE_BYTES);
            let Some(key) = map.next_key::<Capped>()? else {
                break;
            };
            match key.get() {
                Some("name") => info.title = map.next_value::<Capped>()?.0,
                Some("messages") if !info.has_messages => {
                    map.next_value_seed(Messages {
                        state: &mut *self.state,
                    })?;
                    info.has_messages = true;
                }
                other => {
                    // Skipped values are scanned, not stored, so they need no
                    // budget (full-account exports have large ones).
                    info.has_chats |= other == Some("chats");
                    self.state.budget.set(u64::MAX);
                    map.next_value::<IgnoredAny>()?;
                }
            }
        }
        Ok(info)
    }
}

/// Visits the `messages` array, converting one message at a time.
struct Messages<'s, 'c> {
    state: &'s mut State<'c>,
}

impl<'de> DeserializeSeed<'de> for Messages<'_, '_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_seq(self)
    }
}

impl<'de> Visitor<'de> for Messages<'_, '_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a list of messages")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        loop {
            self.state.budget.set(MAX_JSON_MESSAGE_BYTES);
            let Some(Lenient(raw)) = seq.next_element::<Lenient<JsonMessage>>()? else {
                return Ok(());
            };
            if self.state.chat.messages.len() >= MAX_MESSAGES {
                return Err(de::Error::custom(format!(
                    "more than {MAX_MESSAGES} messages"
                )));
            }
            match raw {
                Some(raw) => convert(raw, self.state),
                None => warn(
                    self.state.chat,
                    "skipped an entry that is not a message".to_string(),
                ),
            }
            if self.state.text_bytes > MAX_TOTAL_TEXT_BYTES {
                return Err(de::Error::custom(format!(
                    "more than {MAX_TOTAL_TEXT_BYTES} bytes of message text"
                )));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Conversion

fn convert(raw: JsonMessage, state: &mut State<'_>) {
    let id = raw
        .id
        .number()
        .filter(|n| n.fract() == 0.0)
        .map(|n| n as i64);
    let label = id.map_or_else(|| "a message".to_string(), |id| format!("message {id}"));
    match raw.kind.get() {
        Some("service") => {
            state.chat.skipped_service += 1;
            return;
        }
        Some("message") | None => {}
        Some(_) => {
            warn(
                state.chat,
                format!("{label}: unknown message type, skipped"),
            );
            return;
        }
    }

    let unix = raw
        .date_unixtime
        .get()
        .and_then(|s| s.trim().parse::<i64>().ok());
    let timestamp = match unix {
        Some(seconds) => time::from_unix(seconds),
        None => raw.date.get().and_then(|d| {
            state.missing_offset = true;
            chrono::NaiveDateTime::parse_from_str(d, "%Y-%m-%dT%H:%M:%S")
                .ok()
                .and_then(|naive| time::to_utc(naive, None))
        }),
    };
    let Some(timestamp) = timestamp else {
        warn(
            state.chat,
            format!("{label}: missing or invalid date, skipped"),
        );
        return;
    };

    let sender = match raw.from.get() {
        Some(from) => clean_name(from),
        // `null` in the export means the sender's account was deleted.
        None => "Deleted Account".to_string(),
    };

    let mut text = raw.text.finish();
    if let Some(summary) = summary(&raw) {
        text = if text.is_empty() {
            summary
        } else {
            format!("{summary}\n{text}")
        };
    }

    let attachment = attachment(&raw);
    if text.is_empty() && attachment.is_none() {
        warn(state.chat, format!("{label}: no text or media, skipped"));
        return;
    }

    state.text_bytes = state.text_bytes.saturating_add(text.len() as u64);
    state.chat.messages.push(Message {
        id,
        timestamp,
        sender,
        forwarded_from: raw.forwarded_from.get().map(clean_name),
        reply_to: raw
            .reply_to_message_id
            .number()
            .filter(|n| n.fract() == 0.0)
            .map(|n| n as i64),
        text,
        attachment,
    });
}

fn warn(chat: &mut Chat, warning: String) {
    if chat.warnings.len() < 1000 {
        chat.warnings.push(warning);
    }
}

/// Exported paths for media that was not downloaded look like
/// `(File not included. Change data exporting settings to download.)`.
fn included_path(path: Option<&str>) -> Option<String> {
    let path = path?.trim();
    (!path.is_empty() && !path.starts_with('(')).then(|| path.to_string())
}

fn attachment(raw: &JsonMessage) -> Option<Attachment> {
    let text_field = |c: &Capped| {
        c.get()
            .map(|s| normalize_text(s).replace('\n', " ").trim().to_string())
            .filter(|s| !s.is_empty())
    };
    if raw.photo.get().is_some() {
        return Some(Attachment {
            kind: MediaKind::Photo,
            path: included_path(raw.photo.get()),
            width: raw.width.whole(),
            height: raw.height.whole(),
            ..Attachment::default()
        });
    }
    raw.file.get()?;
    let kind = match raw.media_type.get() {
        Some("voice_message") => MediaKind::Voice,
        Some("video_message") => MediaKind::RoundVideo,
        Some("video_file") => MediaKind::Video,
        Some("animation") => MediaKind::Animation,
        Some("sticker") => MediaKind::Sticker,
        Some("audio_file") => MediaKind::Audio,
        _ => MediaKind::File,
    };
    Some(Attachment {
        kind,
        path: included_path(raw.file.get()),
        thumbnail: included_path(raw.thumbnail.get()),
        original_name: text_field(&raw.file_name),
        mime_type: raw.mime_type.get().map(str::to_string),
        duration_secs: raw.duration_seconds.whole(),
        width: raw.width.whole(),
        height: raw.height.whole(),
        title: text_field(&raw.title),
        performer: text_field(&raw.performer),
        emoji: text_field(&raw.sticker_emoji),
    })
}

fn summary(raw: &JsonMessage) -> Option<String> {
    if let Some(loc) = &raw.location_information.0 {
        let lat = loc.latitude.number()?;
        let lon = loc.longitude.number()?;
        return Some(format!("[Location] {lat:.6}, {lon:.6}"));
    }
    if let Some(contact) = &raw.contact_information.0 {
        let field = |c: &Capped| c.get().unwrap_or("").trim().to_string();
        let name = format!(
            "{} {}",
            field(&contact.first_name),
            field(&contact.last_name)
        );
        let parts: Vec<String> = [name.trim().to_string(), field(&contact.phone_number)]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect();
        return Some(normalize_text(&format!("[Contact] {}", parts.join(", "))).replace('\n', " "));
    }
    if let Some(poll) = &raw.poll.0 {
        let mut lines = vec![poll.question.finish()];
        for answer in poll.answers.0.iter().filter_map(|a| a.0.as_ref()) {
            let text = answer.text.finish();
            if !text.is_empty() {
                lines.push(format!("- {text}"));
            }
        }
        return Some(format!(
            "[Poll] {}",
            normalize_text(&lines.join("\n")).trim()
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_messages_and_media() {
        let json = r#"{
          "name": "Alice Example", "type": "personal_chat", "id": 1,
          "messages": [
            {"id": 1, "type": "service", "date": "2018-12-27T10:00:00", "action": "phone_call"},
            {"id": 2, "type": "message", "date": "2018-12-27T10:28:30", "date_unixtime": "1545902910",
             "from": "Bob", "from_id": "user2", "text": "Hello"},
            {"id": 3, "type": "message", "date_unixtime": 1545902920, "from": "Alice Example", "reply_to_message_id": 2,
             "text": ["see ", {"type": "text_link", "text": "this", "href": "https://x.org"}, {"type": "bold", "text": "!"}]},
            {"id": 4, "type": "message", "date_unixtime": "1545902930", "from": "Bob",
             "photo": "photos/photo_1@27-12-2018_10-28-50.jpg", "width": 1280, "height": 960, "text": "pic"},
            {"id": 5, "type": "message", "date_unixtime": "1545902940", "from": null,
             "file": "voice_messages/audio_1.ogg", "media_type": "voice_message", "mime_type": "audio/ogg",
             "duration_seconds": 7, "text": ""},
            {"id": 6, "type": "message", "date_unixtime": "1545902950", "from": "Bob",
             "file": "(File not included. Change data exporting settings to download.)", "file_name": "big.zip", "text": ""},
            {"id": 7, "type": "message", "date_unixtime": "1545902960", "from": "Bob",
             "location_information": {"latitude": 47.5, "longitude": 19.04}, "text": ""},
            {"id": 8, "type": "message", "date_unixtime": "nonsense", "from": "Bob", "text": "no date", "reply_to_message_id": 2},
            {"id": 9, "type": "message", "date_unixtime": "1545902970", "from": "Bob", "text": ""},
            {"id": 10, "type": "message", "date_unixtime": "1545902980", "from": "Bob",
             "file": "video_files/v.mp4", "thumbnail": "video_files/v.mp4_thumb.jpg", "media_type": "video_file",
             "mime_type": "video/mp4", "duration_seconds": 26, "width": 1920, "height": 1080, "text": ""},
            {"id": 11, "type": "message", "date_unixtime": "1545902990", "from": "Bob",
             "file": "files/song.mp3", "media_type": "audio_file", "performer": "Band", "title": "Song",
             "duration_seconds": 200, "text": ""},
            {"id": 12, "type": "message", "date_unixtime": "1545903000", "from": "Bob",
             "file": "stickers/sticker.webp", "media_type": "sticker", "sticker_emoji": "😀", "width": 512, "height": 512}
          ]
        }"#;
        let chat = parse(json.as_bytes()).unwrap();
        assert_eq!(chat.title.as_deref(), Some("Alice Example"));
        assert_eq!(chat.skipped_service, 1);
        assert_eq!(chat.messages.len(), 9);
        assert_eq!(chat.messages[0].text, "Hello");
        assert_eq!(chat.messages[0].timestamp.timestamp(), 1_545_902_910);
        assert_eq!(chat.messages[1].text, "see this (https://x.org)!");
        assert_eq!(chat.messages[0].reply_to, None);
        assert_eq!(chat.messages[1].reply_to, Some(2));
        let photo = chat.messages[2].attachment.as_ref().unwrap();
        assert_eq!(photo.kind, MediaKind::Photo);
        assert_eq!(
            photo.path.as_deref(),
            Some("photos/photo_1@27-12-2018_10-28-50.jpg")
        );
        assert_eq!((photo.width, photo.height), (Some(1280), Some(960)));
        let voice = chat.messages[3].attachment.as_ref().unwrap();
        assert_eq!(voice.kind, MediaKind::Voice);
        assert_eq!(voice.duration_secs, Some(7));
        assert_eq!(voice.mime_type.as_deref(), Some("audio/ogg"));
        assert_eq!(chat.messages[3].sender, "Deleted Account");
        let missing = chat.messages[4].attachment.as_ref().unwrap();
        assert_eq!(missing.path, None);
        assert_eq!(missing.original_name.as_deref(), Some("big.zip"));
        assert_eq!(chat.messages[5].text, "[Location] 47.500000, 19.040000");
        let video = chat.messages[6].attachment.as_ref().unwrap();
        assert_eq!(video.kind, MediaKind::Video);
        assert_eq!(
            video.thumbnail.as_deref(),
            Some("video_files/v.mp4_thumb.jpg")
        );
        assert_eq!(
            (video.width, video.height, video.duration_secs),
            (Some(1920), Some(1080), Some(26))
        );
        let song = chat.messages[7].attachment.as_ref().unwrap();
        assert_eq!(
            (song.title.as_deref(), song.performer.as_deref()),
            (Some("Song"), Some("Band"))
        );
        let sticker = chat.messages[8].attachment.as_ref().unwrap();
        assert_eq!(sticker.emoji.as_deref(), Some("😀"));
        assert_eq!(chat.warnings.len(), 2);
    }

    #[test]
    fn rejects_full_account_exports_and_garbage() {
        assert!(matches!(
            parse(&br#"{"chats": {"list": []}}"#[..]),
            Err(Error::NotAnExport(_))
        ));
        assert!(matches!(
            parse(&b"not json"[..]),
            Err(Error::InvalidExport(_))
        ));
        assert!(matches!(
            parse(&br#"{"name": "x"}"#[..]),
            Err(Error::NotAnExport(_))
        ));
        // Deep nesting inside a field is skipped iteratively: no stack
        // overflow, no error, the message simply has no text.
        let deep = format!("{}{}", "[".repeat(1_000_000), "]".repeat(1_000_000));
        let doc = format!(
            r#"{{"messages": [{{"type": "message", "date_unixtime": 1545902910, "text": [{deep}, "kept"]}}]}}"#
        );
        let chat = parse(doc.as_bytes()).unwrap();
        assert_eq!(chat.messages[0].text, "kept");
        // Deep nesting where a structure is expected hits serde's depth limit.
        let deep = format!("{}{}", "{\"a\":".repeat(10_000), "}".repeat(10_000));
        assert!(parse(deep.as_bytes()).is_err());
    }

    #[test]
    fn odd_shapes_are_skipped_not_built() {
        let doc = r#"{"name": 5, "messages": [
            null, [], 7, "x",
            {"type": "message", "date_unixtime": 1545902910, "from": ["a"], "text": [[], {}, 1, null, {"text": {"a": 1}}, "ok"],
             "poll": [1, 2], "location_information": "nowhere", "duration_seconds": -5, "photo": {"x": 1}}
        ]}"#;
        let chat = parse(doc.as_bytes()).unwrap();
        assert_eq!(chat.messages.len(), 1);
        assert_eq!(chat.messages[0].text, "ok");
        assert_eq!(chat.messages[0].sender, "Deleted Account");
        assert!(chat.messages[0].attachment.is_none());
    }

    #[test]
    fn oversized_message_is_rejected_without_reading_it_into_memory() {
        let huge = "a".repeat((MAX_JSON_MESSAGE_BYTES + 10) as usize);
        let doc = format!(
            r#"{{"messages": [{{"type": "message", "date_unixtime": 1545902910, "text": "{huge}"}}]}}"#
        );
        let err = parse(doc.as_bytes()).unwrap_err();
        assert!(err.to_string().contains("larger than"), "{err}");
        // Large values outside messages are skipped without a budget.
        let doc = format!(r#"{{"other": "{huge}", "messages": []}}"#);
        assert!(parse(doc.as_bytes()).unwrap().messages.is_empty());
    }

    #[test]
    fn text_is_capped() {
        let parts = vec![format!(r#""{}""#, "b".repeat(1000)); 200].join(",");
        let doc = format!(
            r#"{{"messages": [{{"type": "message", "date_unixtime": 1545902910, "text": [{parts}]}}]}}"#
        );
        let chat = parse(doc.as_bytes()).unwrap();
        assert!(chat.messages[0].text.len() <= MAX_MESSAGE_TEXT_BYTES);
    }
}
