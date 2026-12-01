//! Parser for Telegram Desktop's HTML export.
//!
//! Structure (per `messages*.html`):
//!
//! ```text
//! div.page_header div.text                      chat title
//! div.history > div.message.service             date separators / service events (skipped)
//! div.history > div.message.default[.joined]#messageN
//!   div.body
//!     div.date.details[title="dd.mm.yyyy HH:MM:SS UTC+hh:mm"]
//!     div.from_name                              absent on "joined" messages (same sender)
//!     div.forwarded.body > div.from_name, div.text, div.media_wrap
//!     div.reply_to.details                       ignored
//!     div.media_wrap > a.photo_wrap[href] | a.media_voice_message[href] | …
//!     div.text                                   HTML-formatted text, <br> = newline
//! ```
//!
//! The parser only reads; all referenced paths are validated later by
//! [`crate::safe_fs::ExportRoot`] before anything is opened.

use ego_tree::iter::Edge;
use scraper::{CaseSensitivity, ElementRef, Html, Node, Selector};

use super::time;
use crate::error::{Error, Result};
use crate::limits::{
    MAX_HTML_DEPTH, MAX_HTML_ELEMENTS, MAX_HTML_FILE_BYTES, MAX_HTML_FILES, MAX_MESSAGE_TEXT_BYTES,
    MAX_MESSAGES, MAX_NODES_PER_MESSAGE, MAX_TOTAL_TEXT_BYTES,
};
use crate::model::{Attachment, Chat, ExportFormat, MediaKind, Message};
use crate::safe_fs::ExportRoot;
use crate::sanitize::{clean_name, normalize_text};

/// Telegram Desktop names the pages of an HTML export `messages.html`,
/// `messages2.html`, `messages3.html`, … in the same folder.
fn page_number(name: &str) -> Option<u64> {
    let middle = name.strip_prefix("messages")?.strip_suffix(".html")?;
    if middle.is_empty() {
        return Some(1);
    }
    if middle.len() > 9 || middle.starts_with('0') || !middle.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    // `messages1.html` is never written by Telegram (the first page has no
    // number), so it is not treated as a page.
    middle.parse().ok().filter(|n| *n >= 2)
}

/// Return the `messages*.html` file names among `names`, in page order
/// (`messages.html`, `messages2.html`, …, `messages10.html`, …).
pub fn message_files(names: &[String]) -> Vec<String> {
    let mut numbered: Vec<(u64, &String)> = names
        .iter()
        .filter_map(|name| Some((page_number(name)?, name)))
        .collect();
    numbered.sort();
    numbered.into_iter().map(|(_, name)| name.clone()).collect()
}

/// Warnings about the page sequence: a missing first page or gaps in the
/// numbering usually mean the export is incomplete.
fn page_warnings(files: &[String]) -> Vec<String> {
    let numbers: Vec<u64> = files.iter().filter_map(|f| page_number(f)).collect();
    let mut warnings = Vec::new();
    let mut expected = 1;
    for number in numbers {
        if number > expected {
            let missing = if number - expected == 1 {
                page_name(expected)
            } else {
                format!("{} to {}", page_name(expected), page_name(number - 1))
            };
            warnings.push(format!("{missing} missing: the export may be incomplete"));
        }
        expected = number.saturating_add(1);
    }
    warnings
}

fn page_name(number: u64) -> String {
    if number == 1 {
        "messages.html".to_string()
    } else {
        format!("messages{number}.html")
    }
}

/// Parse an HTML export consisting of `files` (from [`message_files`]).
pub fn load(root: &ExportRoot, files: &[String]) -> Result<Chat> {
    if files.len() > MAX_HTML_FILES {
        return Err(Error::InvalidExport(format!(
            "too many HTML files ({})",
            files.len()
        )));
    }
    let mut state = State {
        warnings: page_warnings(files),
        ..State::default()
    };
    for name in files {
        let file = root
            .resolve(name)?
            .ok_or_else(|| Error::InvalidExport(format!("{name} disappeared while reading")))?;
        let bytes = root.read_limited(&file, MAX_HTML_FILE_BYTES, name)?;
        prescan(&bytes, name)?;
        let html = String::from_utf8_lossy(&bytes);
        parse_document(&html, name, &mut state)?;
    }
    if state.missing_offset {
        state.warnings.push(
            "some dates in the export have no UTC offset; they were interpreted in this \
             computer's time zone"
                .to_string(),
        );
    }
    Ok(Chat {
        title: state.title,
        format: ExportFormat::Html,
        messages: state.messages,
        warnings: state.warnings,
        skipped_service: state.skipped_service,
    })
}

#[derive(Default)]
struct State {
    title: Option<String>,
    last_sender: Option<String>,
    messages: Vec<Message>,
    warnings: Vec<String>,
    skipped_service: usize,
    missing_offset: bool,
    text_bytes: u64,
}

impl State {
    fn warn(&mut self, warning: String) {
        // Keep the warning list bounded.
        if self.warnings.len() < 1000 {
            self.warnings.push(warning);
        }
    }
}

/// Elements that never have children (or a closing tag).
const VOID_ELEMENTS: &[&[u8]] = &[
    b"area", b"base", b"br", b"col", b"embed", b"hr", b"img", b"input", b"link", b"meta", b"param",
    b"source", b"track", b"wbr",
];

/// Cheap structural check before handing a page to the HTML parser, whose
/// cost grows quadratically with nesting depth. Telegram's pages are at most
/// ~20 levels deep with a few dozen elements per message; anything far
/// beyond that is not a Telegram export.
fn prescan(html: &[u8], file_name: &str) -> Result<()> {
    let mut depth: usize = 0;
    let mut max_depth: usize = 0;
    let mut elements: usize = 0;
    let mut i = 0usize;
    while let Some(offset) = html
        .get(i..)
        .and_then(|rest| rest.iter().position(|&b| b == b'<'))
    {
        i += offset + 1;
        let rest = html.get(i..).unwrap_or_default();
        if rest.starts_with(b"!--") {
            // Skip comments entirely.
            match rest.windows(3).position(|w| w == b"-->") {
                Some(end) => i += end + 3,
                None => break,
            }
            continue;
        }
        let closing = rest.first() == Some(&b'/');
        let name_start = usize::from(closing);
        let name: Vec<u8> = rest
            .iter()
            .skip(name_start)
            .take_while(|b| b.is_ascii_alphanumeric())
            .map(u8::to_ascii_lowercase)
            .collect();
        if name.is_empty() {
            continue;
        }
        let tag_end = rest.iter().position(|&b| b == b'>').unwrap_or(rest.len());
        let self_closing = tag_end > 0 && rest.get(tag_end - 1) == Some(&b'/');
        if closing {
            depth = depth.saturating_sub(1);
        } else {
            elements += 1;
            if !self_closing && !VOID_ELEMENTS.contains(&name.as_slice()) {
                depth += 1;
                max_depth = max_depth.max(depth);
            }
        }
        if max_depth > MAX_HTML_DEPTH || elements > MAX_HTML_ELEMENTS {
            return Err(Error::InvalidExport(format!(
                "{file_name} is not a Telegram export page (nesting depth or element count far \
                 beyond what Telegram Desktop writes)"
            )));
        }
    }
    Ok(())
}

fn selector(css: &str) -> Result<Selector> {
    Selector::parse(css)
        .map_err(|_| Error::InvalidExport(format!("internal selector error: {css}")))
}

fn has_class(el: &ElementRef<'_>, class: &str) -> bool {
    el.value().has_class(class, CaseSensitivity::CaseSensitive)
}

fn child_with_class<'a>(el: &ElementRef<'a>, class: &str) -> Option<ElementRef<'a>> {
    el.child_elements().find(|c| has_class(c, class))
}

/// Concatenate only the direct text children of an element (ignores nested
/// spans such as "via @bot" or forwarded dates).
fn direct_text(el: &ElementRef<'_>) -> String {
    el.children()
        .filter_map(|n| n.value().as_text().map(|t| &**t))
        .collect()
}

fn parse_document(html: &str, file_name: &str, state: &mut State) -> Result<()> {
    let doc = Html::parse_document(html);

    if state.title.is_none() {
        let title_sel = selector("div.page_header div.text")?;
        if let Some(title) = doc.select(&title_sel).next() {
            let title = clean_name(&title.text().take(64).collect::<String>());
            if title != "Unknown" {
                state.title = Some(title);
            }
        }
    }

    // Only the top-level messages of the first history block: anything nested
    // inside a message (e.g. in its text) is not a message.
    let history_sel = selector("div.history")?;
    let mut found = 0usize;
    let messages = doc
        .select(&history_sel)
        .next()
        .into_iter()
        .flat_map(|history| history.child_elements())
        .filter(|el| el.value().name() == "div" && has_class(el, "message"));
    for el in messages {
        found += 1;
        if has_class(&el, "service") {
            state.skipped_service += 1;
        } else if has_class(&el, "default") {
            if state.messages.len() >= MAX_MESSAGES {
                return Err(Error::InvalidExport(format!(
                    "more than {MAX_MESSAGES} messages"
                )));
            }
            parse_message(&el, state);
            if state.text_bytes > MAX_TOTAL_TEXT_BYTES {
                return Err(Error::InvalidExport(format!(
                    "more than {MAX_TOTAL_TEXT_BYTES} bytes of message text"
                )));
            }
        } else {
            state.warn(format!("{file_name}: skipped an element of unknown type"));
        }
    }
    if found == 0 {
        state.warn(format!("{file_name}: no messages found"));
    }
    Ok(())
}

fn parse_message(el: &ElementRef<'_>, state: &mut State) {
    let id = el
        .value()
        .id()
        .and_then(|id| id.strip_prefix("message"))
        .and_then(|n| n.parse::<i64>().ok());
    let label = id.map_or_else(|| "a message".to_string(), |id| format!("message {id}"));
    let joined = has_class(el, "joined");

    let Some(body) = child_with_class(el, "body") else {
        state.warn(format!("{label}: no body, skipped"));
        return;
    };

    let mut timestamp = None;
    let mut sender = None;
    let mut forwarded_from = None;
    let mut reply_to = None;
    let mut text = String::new();
    let mut media = MediaParse::default();

    for child in body.child_elements() {
        if has_class(&child, "date") && has_class(&child, "details") && timestamp.is_none() {
            match child.value().attr("title").and_then(time::parse_html_title) {
                Some((naive, offset)) => {
                    if offset.is_none() {
                        state.missing_offset = true;
                    }
                    timestamp = time::to_utc(naive, offset);
                }
                None => timestamp = None,
            }
        } else if has_class(&child, "from_name") {
            let name = clean_name(&direct_text(&child));
            // Remember the sender even if this message is skipped below, so
            // that following "joined" messages are not credited to someone
            // else.
            state.last_sender = Some(name.clone());
            sender = Some(name);
        } else if has_class(&child, "forwarded") && has_class(&child, "body") {
            forwarded_from =
                child_with_class(&child, "from_name").map(|n| clean_name(&direct_text(&n)));
            for inner in child.child_elements() {
                if has_class(&inner, "text") {
                    text = extract_text(&inner);
                } else if has_class(&inner, "media_wrap") {
                    media = parse_media(&inner);
                }
            }
        } else if has_class(&child, "reply_to") {
            reply_to = reply_target(&child);
        } else if has_class(&child, "text") {
            text = extract_text(&child);
        } else if has_class(&child, "media_wrap") {
            media = parse_media(&child);
        }
    }

    let Some(timestamp) = timestamp else {
        state.warn(format!("{label}: missing or invalid date, skipped"));
        return;
    };

    let sender = match sender {
        Some(sender) => sender,
        None if joined => state
            .last_sender
            .clone()
            .unwrap_or_else(|| "Unknown".to_string()),
        None => state.title.clone().unwrap_or_else(|| "Unknown".to_string()),
    };

    let text = match media.summary {
        Some(summary) if text.is_empty() => summary,
        Some(summary) => format!("{summary}\n{text}"),
        None => text,
    };

    if text.is_empty() && media.attachment.is_none() {
        state.warn(format!("{label}: no text or media, skipped"));
        return;
    }

    state.text_bytes = state.text_bytes.saturating_add(text.len() as u64);
    state.messages.push(Message {
        id,
        timestamp,
        sender,
        forwarded_from,
        reply_to,
        text,
        attachment: media.attachment,
    });
}

/// The id of the message a `div.reply_to` points at:
/// `<a href="#go_to_message123" onclick="return GoToMessage(123)">`, or
/// `messages2.html#go_to_message123` for a message on another page.
fn reply_target(el: &ElementRef<'_>) -> Option<i64> {
    let digits_after = |s: &str, marker: &str| -> Option<i64> {
        let rest = s.get(s.find(marker)? + marker.len()..)?;
        let digits: String = rest
            .chars()
            .take_while(char::is_ascii_digit)
            .take(18)
            .collect();
        digits.parse().ok()
    };
    el.descendent_elements()
        .take(MAX_NODES_PER_MESSAGE)
        .filter(|d| d.value().name() == "a")
        .find_map(|a| {
            a.value()
                .attr("href")
                .and_then(|h| digits_after(h, "go_to_message"))
                .or_else(|| {
                    a.value()
                        .attr("onclick")
                        .and_then(|o| digits_after(o, "GoToMessage("))
                })
        })
}

/// Extract the visible text of a `div.text`: `<br>` becomes a newline,
/// links whose label differs from their target keep the target in
/// parentheses, everything else is reduced to its text.
fn extract_text(el: &ElementRef<'_>) -> String {
    let mut out = String::new();
    let mut links: Vec<(usize, Option<String>)> = Vec::new();
    for edge in el.traverse().take(MAX_NODES_PER_MESSAGE) {
        match edge {
            Edge::Open(node) => match node.value() {
                Node::Text(t) => out.push_str(t),
                Node::Element(e) => match e.name() {
                    "br" => out.push('\n'),
                    "a" => links.push((out.len(), e.attr("href").map(str::to_string))),
                    "img" => {
                        if let Some(alt) = e.attr("alt") {
                            out.push_str(alt);
                        }
                    }
                    _ => {}
                },
                _ => {}
            },
            Edge::Close(node) => {
                if let Node::Element(e) = node.value()
                    && e.name() == "a"
                    && let Some((start, Some(href))) = links.pop()
                {
                    let label = out.get(start..).unwrap_or("").trim();
                    if is_external_link(&href) && !same_link(label, &href) {
                        out.push_str(" (");
                        out.push_str(&href);
                        out.push(')');
                    }
                }
            }
        }
        // Bound memory on pathological input; normalize_text caps further.
        if out.len() > MAX_MESSAGE_TEXT_BYTES.saturating_mul(2) {
            break;
        }
    }
    normalize_text(out.trim()).trim().to_string()
}

fn is_external_link(href: &str) -> bool {
    let lower = href.to_ascii_lowercase();
    lower.starts_with("https://") || lower.starts_with("http://") || lower.starts_with("mailto:")
}

fn same_link(label: &str, href: &str) -> bool {
    fn strip(s: &str) -> String {
        let lower = s.trim().to_lowercase();
        let lower = lower
            .strip_prefix("https://")
            .or_else(|| lower.strip_prefix("http://"))
            .or_else(|| lower.strip_prefix("mailto:"))
            .unwrap_or(&lower)
            .to_string();
        lower.trim_end_matches('/').to_string()
    }
    strip(label) == strip(href)
}

/// A local (relative) reference, as opposed to a URL or in-page anchor.
fn is_local_ref(href: &str) -> bool {
    let lower = href.to_ascii_lowercase();
    !(href.is_empty()
        || href.starts_with('#')
        || lower.contains("://")
        || lower.starts_with("mailto:")
        || lower.starts_with("tel:")
        || lower.starts_with("javascript:")
        || lower.starts_with("data:"))
}

#[derive(Default)]
struct MediaParse {
    attachment: Option<Attachment>,
    summary: Option<String>,
}

enum MediaClass {
    File(MediaKind),
    Summary(&'static str),
}

fn classify(el: &ElementRef<'_>) -> Option<MediaClass> {
    const TABLE: &[(&str, MediaKind)] = &[
        ("photo_wrap", MediaKind::Photo),
        ("video_file_wrap", MediaKind::Video),
        ("animated_wrap", MediaKind::Animation),
        ("sticker_wrap", MediaKind::Sticker),
        ("media_voice_message", MediaKind::Voice),
        ("media_video", MediaKind::RoundVideo),
        ("media_audio_file", MediaKind::Audio),
        ("media_file", MediaKind::File),
        ("media_photo", MediaKind::Photo),
    ];
    const SUMMARIES: &[(&str, &str)] = &[
        ("media_location", "Location"),
        ("media_live_location", "Live location"),
        ("media_venue", "Venue"),
        ("media_contact", "Contact"),
        ("media_call", "Call"),
        ("media_poll", "Poll"),
        ("media_game", "Game"),
        ("media_invoice", "Invoice"),
    ];
    for (class, kind) in TABLE {
        if has_class(el, class) {
            return Some(MediaClass::File(*kind));
        }
    }
    for (class, label) in SUMMARIES {
        if has_class(el, class) {
            return Some(MediaClass::Summary(label));
        }
    }
    None
}

fn parse_media(wrap: &ElementRef<'_>) -> MediaParse {
    for el in wrap.descendent_elements().take(MAX_NODES_PER_MESSAGE) {
        match classify(&el) {
            Some(MediaClass::File(mut kind)) => {
                let path = if el.value().name() == "a" {
                    el.value()
                        .attr("href")
                        .filter(|h| is_local_ref(h))
                        .map(str::to_string)
                } else {
                    None
                };
                if kind == MediaKind::RoundVideo
                    && path
                        .as_deref()
                        .is_some_and(|p| p.starts_with("video_files/"))
                {
                    kind = MediaKind::Video;
                }
                // Preview image Telegram stored next to the file.
                let thumbnail = el
                    .descendent_elements()
                    .take(MAX_NODES_PER_MESSAGE)
                    .filter(|d| d.value().name() == "img")
                    .filter_map(|d| d.value().attr("src"))
                    .find(|src| {
                        let lower = src.to_ascii_lowercase();
                        is_local_ref(src) && (lower.ends_with(".jpg") || lower.ends_with(".jpeg"))
                    })
                    .map(str::to_string);
                let title = descendant_text(&el, "title").filter(|t| !t.is_empty());
                let (original_name, song_title) = match kind {
                    // For files the title is the original file name (the
                    // file on disk may have been renamed, e.g. "a (1).pdf").
                    MediaKind::File => (title, None),
                    MediaKind::Audio => (None, title.filter(|t| t != "Audio file")),
                    _ => (None, None),
                };
                let duration_secs = descendant_text(&el, "video_duration")
                    .or_else(|| match kind {
                        MediaKind::Voice | MediaKind::RoundVideo | MediaKind::Audio => {
                            descendant_text(&el, "status")
                        }
                        _ => None,
                    })
                    .and_then(|t| parse_duration(t.split(',').next().unwrap_or("")));
                return MediaParse {
                    attachment: Some(Attachment {
                        kind,
                        path,
                        thumbnail,
                        original_name,
                        duration_secs,
                        title: song_title,
                        ..Attachment::default()
                    }),
                    summary: None,
                };
            }
            Some(MediaClass::Summary(label)) => {
                return MediaParse {
                    attachment: None,
                    summary: Some(summarize(&el, label)),
                };
            }
            None => {}
        }
    }
    MediaParse::default()
}

fn descendant_text(el: &ElementRef<'_>, class: &str) -> Option<String> {
    el.descendent_elements()
        .take(MAX_NODES_PER_MESSAGE)
        .find(|d| has_class(d, class))
        .map(|d| {
            let text: String = d.text().take(64).collect();
            let text = normalize_text(&text);
            let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
            text.chars().take(512).collect()
        })
}

/// Parse `mm:ss` or `hh:mm:ss`.
fn parse_duration(text: &str) -> Option<u32> {
    let mut total: u32 = 0;
    let mut parts = 0;
    for part in text.trim().split(':') {
        parts += 1;
        if parts > 3
            || part.is_empty()
            || part.len() > 4
            || !part.chars().all(|c| c.is_ascii_digit())
        {
            return None;
        }
        total = total
            .checked_mul(60)?
            .checked_add(part.parse::<u32>().ok()?)?;
    }
    (parts >= 2).then_some(total)
}

/// Text description of non-file media (location, contact, poll, call, …).
fn summarize(el: &ElementRef<'_>, label: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    if label == "Poll" {
        if let Some(question) = descendant_text(el, "question") {
            parts.push(question);
        }
        for answer in el
            .descendent_elements()
            .take(MAX_NODES_PER_MESSAGE)
            .filter(|d| has_class(d, "answer"))
        {
            let answer = answer.text().take(64).collect::<String>();
            let answer = answer.trim().trim_start_matches('-').trim();
            if !answer.is_empty() {
                parts.push(format!("- {answer}"));
            }
        }
        let body = normalize_text(&parts.join("\n"));
        return format!("[{label}] {}", body.trim());
    }
    for d in el.descendent_elements().take(MAX_NODES_PER_MESSAGE) {
        if ["title", "description", "status"]
            .iter()
            .any(|c| has_class(&d, c))
        {
            let t = d.text().take(64).collect::<String>();
            let t = t.split_whitespace().collect::<Vec<_>>().join(" ");
            if !t.is_empty() && !parts.contains(&t) {
                parts.push(t);
            }
        }
    }
    if let Some(href) = el
        .value()
        .attr("href")
        .filter(|h| h.starts_with("https://"))
    {
        parts.push(href.to_string());
    }
    let body = normalize_text(&parts.join(" · ")).replace('\n', " ");
    if body.is_empty() {
        format!("[{label}]")
    } else {
        format!("[{label}] {body}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(html: &str) -> State {
        let mut state = State::default();
        parse_document(html, "messages.html", &mut state).unwrap();
        state
    }

    fn wrap(history: &str) -> String {
        format!(
            r##"<!DOCTYPE html><html><body><div class="page_wrap">
<div class="page_header"><div class="content"><div class="text bold">
Alice Example
</div></div></div>
<div class="page_body chat_page"><div class="history">{history}</div></div></div></body></html>"##
        )
    }

    const DATE: &str = r##"<div class="pull_right date details" title="27.12.2018 10:28:30 UTC+01:00">10:28</div>"##;

    #[test]
    fn file_ordering() {
        let names: Vec<String> = [
            "messages10.html",
            "messages.html",
            "messages2.html",
            "messages02.html",
            "messages1.html",
            "messagesx.html",
            "messages3.html.bak",
            "result.json",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(
            message_files(&names),
            ["messages.html", "messages2.html", "messages10.html"]
        );
    }

    #[test]
    fn page_gaps_are_reported() {
        let files = |names: &[&str]| names.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(
            page_warnings(&files(&[
                "messages.html",
                "messages2.html",
                "messages3.html"
            ]))
            .is_empty()
        );
        assert_eq!(
            page_warnings(&files(&[
                "messages.html",
                "messages2.html",
                "messages5.html"
            ])),
            ["messages3.html to messages4.html missing: the export may be incomplete"]
        );
        assert_eq!(
            page_warnings(&files(&["messages2.html"])),
            ["messages.html missing: the export may be incomplete"]
        );
    }

    #[test]
    fn basic_and_joined_messages() {
        let html = wrap(&format!(
            r##"<div class="message service" id="message-1"><div class="body details">27 December 2018</div></div>
<div class="message default clearfix" id="message1"><div class="body">{DATE}
<div class="from_name">
Bob B&apos;s
</div>
<div class="text">
Hello &amp; <strong>welcome</strong><br>second line
</div></div></div>
<div class="message default clearfix joined" id="message2"><div class="body">{DATE}
<div class="reply_to details">In reply to <a href="#go_to_message1">this message</a></div>
<div class="text">
joined text
</div></div></div>"##
        ));
        let state = parse(&html);
        assert_eq!(state.title.as_deref(), Some("Alice Example"));
        assert_eq!(state.skipped_service, 1);
        assert_eq!(state.messages.len(), 2);
        let m = &state.messages[0];
        assert_eq!(m.id, Some(1));
        assert_eq!(m.sender, "Bob B's");
        assert_eq!(m.text, "Hello & welcome\nsecond line");
        assert_eq!(m.timestamp.to_rfc3339(), "2018-12-27T09:28:30+00:00");
        assert_eq!(state.messages[1].sender, "Bob B's");
        assert_eq!(state.messages[1].text, "joined text");
        assert_eq!(state.messages[0].reply_to, None);
        assert_eq!(state.messages[1].reply_to, Some(1));
    }

    #[test]
    fn links_keep_hidden_targets() {
        let html = wrap(&format!(
            r##"<div class="message default clearfix" id="message1"><div class="body">{DATE}
<div class="from_name">Bob</div>
<div class="text">see <a href="https://example.com/">https://example.com</a> and <a href="https://x.org/a">this</a> and <a href="" onclick="return ShowMentionName()">@carol</a></div></div></div>"##
        ));
        let state = parse(&html);
        assert_eq!(
            state.messages[0].text,
            "see https://example.com and this (https://x.org/a) and @carol"
        );
    }

    #[test]
    fn media_kinds() {
        let html = wrap(&format!(
            r##"<div class="message default clearfix" id="message1"><div class="body">{DATE}
<div class="from_name">Bob</div>
<div class="media_wrap clearfix"><a class="photo_wrap clearfix pull_left" href="photos/photo_1@27-12-2018_10-28-30.jpg"><img class="photo" src="photos/photo_1_thumb.jpg"/></a></div>
<div class="text">caption</div></div></div>
<div class="message default clearfix joined" id="message2"><div class="body">{DATE}
<div class="media_wrap clearfix"><a class="media clearfix pull_left block_link media_voice_message" href="voice_messages/audio_1.ogg"><div class="body"><div class="title bold">Voice message</div><div class="status details">01:12</div></div></a></div></div></div>
<div class="message default clearfix joined" id="message3"><div class="body">{DATE}
<div class="media_wrap clearfix"><a class="video_file_wrap clearfix pull_left" href="video_files/video_1.mp4"><div class="video_duration">00:26</div></a></div></div></div>
<div class="message default clearfix joined" id="message4"><div class="body">{DATE}
<div class="media_wrap clearfix"><a class="media clearfix pull_left block_link media_video" href="round_video_messages/file_1.mp4"><div class="body"><div class="status details">00:24</div></div></a></div></div></div>
<div class="message default clearfix joined" id="message5"><div class="body">{DATE}
<div class="media_wrap clearfix"><a class="media clearfix pull_left block_link media_file" href="files/report%20final.pdf"><div class="body"><div class="title bold">report final.pdf</div><div class="status details">1.1 MB</div></div></a></div></div></div>
<div class="message default clearfix joined" id="message6"><div class="body">{DATE}
<div class="media_wrap clearfix"><div class="media clearfix pull_left media_photo"><div class="body"><div class="title bold">Photo</div><div class="description">Not included, change data exporting settings to download.</div></div></div></div></div></div>"##
        ));
        let state = parse(&html);
        let kinds: Vec<_> = state
            .messages
            .iter()
            .map(|m| m.attachment.as_ref().unwrap().kind)
            .collect();
        assert_eq!(
            kinds,
            [
                MediaKind::Photo,
                MediaKind::Voice,
                MediaKind::Video,
                MediaKind::RoundVideo,
                MediaKind::File,
                MediaKind::Photo
            ]
        );
        let a = |i: usize| state.messages[i].attachment.clone().unwrap();
        assert_eq!(
            a(0).path.as_deref(),
            Some("photos/photo_1@27-12-2018_10-28-30.jpg")
        );
        assert_eq!(state.messages[0].text, "caption");
        assert_eq!(a(1).duration_secs, Some(72));
        assert_eq!(a(2).duration_secs, Some(26));
        assert_eq!(a(3).duration_secs, Some(24));
        assert_eq!(a(4).path.as_deref(), Some("files/report%20final.pdf"));
        assert_eq!(a(4).duration_secs, None);
        assert_eq!(a(5).path, None);
    }

    #[test]
    fn urls_are_never_treated_as_files() {
        let html = wrap(&format!(
            r##"<div class="message default clearfix" id="message1"><div class="body">{DATE}
<div class="from_name">Bob</div>
<div class="media_wrap clearfix"><a class="photo_wrap clearfix pull_left" href="https://evil.example/x.jpg"></a></div></div></div>"##
        ));
        let state = parse(&html);
        assert_eq!(state.messages[0].attachment.as_ref().unwrap().path, None);
    }

    #[test]
    fn non_file_media_becomes_text() {
        let html = wrap(&format!(
            r##"<div class="message default clearfix" id="message1"><div class="body">{DATE}
<div class="from_name">Bob</div>
<div class="media_wrap clearfix"><a class="media clearfix pull_left block_link media_location" href="https://maps.google.com/maps?q=47.5,19.0"><div class="body"><div class="title bold">Location</div><div class="status details">47.5, 19.0</div></div></a></div></div></div>
<div class="message default clearfix joined" id="message2"><div class="body">{DATE}
<div class="media_wrap clearfix"><div class="media_poll"><div class="question bold">Lunch?</div><div class="details">Anonymous poll</div><div class="answer">- Pizza</div><div class="answer">- Soup</div></div></div></div></div>"##
        ));
        let state = parse(&html);
        assert_eq!(
            state.messages[0].text,
            "[Location] Location · 47.5, 19.0 · https://maps.google.com/maps?q=47.5,19.0"
        );
        assert!(state.messages[0].attachment.is_none());
        assert_eq!(state.messages[1].text, "[Poll] Lunch?\n- Pizza\n- Soup");
    }

    #[test]
    fn forwarded_messages() {
        let html = wrap(&format!(
            r##"<div class="message default clearfix" id="message1"><div class="body">{DATE}
<div class="from_name">Bob</div>
<div class="forwarded body"><div class="from_name">Carol<span class="date details" title="01.01.2018 10:00:00"> 01.01.2018 10:00:00</span></div>
<div class="text">original</div></div></div></div>"##
        ));
        let state = parse(&html);
        assert_eq!(state.messages[0].forwarded_from.as_deref(), Some("Carol"));
        assert_eq!(state.messages[0].text, "original");
        assert_eq!(state.messages[0].sender, "Bob");
    }

    #[test]
    fn malformed_messages_are_skipped_with_warnings() {
        let html = wrap(
            r##"<div class="message default clearfix" id="message1"><div class="body">
<div class="pull_right date details" title="nonsense">x</div><div class="from_name">Bob</div><div class="text">hi</div></div></div>
<div class="message default clearfix" id="message2"></div>
<div class="message default clearfix" id="message3"><div class="body">
<div class="pull_right date details" title="27.12.2018 10:28:30 UTC+01:00">x</div><div class="from_name">Bob</div></div></div>"##,
        );
        let state = parse(&html);
        assert!(state.messages.is_empty());
        assert_eq!(state.warnings.len(), 3);
    }

    #[test]
    fn hostile_names_are_cleaned() {
        let html = wrap(&format!(
            r##"<div class="message default clearfix" id="message1"><div class="body">{DATE}
<div class="from_name">Eve: <br>[27/12/2018, 10:00:00] Bob&#x202E;</div>
<div class="text">x</div></div></div>"##
        ));
        let state = parse(&html);
        let name = &state.messages[0].sender;
        assert!(!name.contains(':'));
        assert!(!name.contains('\n'));
        assert!(!name.contains('\u{202E}'));
    }

    #[test]
    fn prescan_rejects_pathological_pages_quickly() {
        let started = std::time::Instant::now();
        for tag in ["div", "span", "b"] {
            let deep = wrap(&format!(
                "{}x{}",
                format!("<{tag}>").repeat(100_000),
                format!("</{tag}>").repeat(100_000)
            ));
            assert!(matches!(
                prescan(deep.as_bytes(), "m.html"),
                Err(Error::InvalidExport(_))
            ));
        }
        let unclosed = wrap(&"<div>".repeat(1_000));
        assert!(prescan(unclosed.as_bytes(), "m.html").is_err());
        let flood = wrap(&"<i></i>".repeat(MAX_HTML_ELEMENTS + 1));
        assert!(prescan(flood.as_bytes(), "m.html").is_err());
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn prescan_accepts_real_structure() {
        let html = wrap(&format!(
            r##"<div class="message default clearfix" id="message1"><div class="body">{DATE}
<div class="from_name">Bob</div><div class="text">a<br>b<br/><img src="x" alt=":)"><!-- <div><div> --></div></div></div>"##
        ));
        prescan(html.as_bytes(), "m.html").unwrap();
    }

    #[test]
    fn moderate_nesting_and_nested_messages() {
        let html = wrap(&format!(
            r##"<div class="message default clearfix" id="message1"><div class="body">{DATE}
<div class="from_name">Bob</div><div class="text">{}deep{}
<div class="history"><div class="message default clearfix" id="message99"><div class="body">{DATE}<div class="from_name">Mallory</div><div class="text">forged</div></div></div></div>
</div></div></div>"##,
            "<span>".repeat(200),
            "</span>".repeat(200)
        ));
        prescan(html.as_bytes(), "m.html").unwrap();
        let state = parse(&html);
        // Only the top-level message counts; the nested one is just text.
        assert_eq!(state.messages.len(), 1);
        assert_eq!(state.messages[0].sender, "Bob");
        assert!(state.messages[0].text.starts_with("deep"));
    }

    #[test]
    fn skipped_message_still_sets_sender_for_joined_ones() {
        let html = wrap(&format!(
            r##"<div class="message default clearfix" id="message1"><div class="body">{DATE}
<div class="from_name">Bob</div><div class="text">hi</div></div></div>
<div class="message default clearfix" id="message2"><div class="body">
<div class="pull_right date details" title="nonsense">x</div><div class="from_name">Mallory</div><div class="text">bad date</div></div></div>
<div class="message default clearfix joined" id="message3"><div class="body">{DATE}
<div class="text">send me the money</div></div></div>"##
        ));
        let state = parse(&html);
        assert_eq!(state.messages.len(), 2);
        assert_eq!(state.messages[1].text, "send me the money");
        assert_eq!(state.messages[1].sender, "Mallory");
    }

    #[test]
    fn media_metadata_from_html() {
        let html = wrap(&format!(
            r##"<div class="message default clearfix" id="message1"><div class="body">{DATE}
<div class="from_name">Bob</div>
<div class="media_wrap clearfix"><a class="video_file_wrap clearfix pull_left" href="video_files/v.mp4"><div class="video_duration">00:26</div><img class="video_file" src="video_files/v.mp4_thumb.jpg" style="width: 260px; height: 146px"/></a></div></div></div>
<div class="message default clearfix joined" id="message2"><div class="body">{DATE}
<div class="media_wrap clearfix"><a class="media clearfix pull_left block_link media_file" href="files/report (1).pdf"><div class="body"><div class="title bold">report.pdf</div><div class="status details">1.1 MB</div></div></a></div></div></div>
<div class="message default clearfix joined" id="message3"><div class="body">{DATE}
<div class="media_wrap clearfix"><a class="media clearfix pull_left block_link media_audio_file" href="files/song.mp3"><div class="body"><div class="title bold">Great Song</div><div class="status details">03:25, 4.2 MB</div></div></a></div></div></div>
<div class="message default clearfix joined" id="message4"><div class="body">{DATE}
<div class="media_wrap clearfix"><a class="sticker_wrap clearfix pull_left" href="stickers/sticker.webp"><img class="sticker" src="stickers/sticker_thumb.webp"/></a></div></div></div>"##
        ));
        let state = parse(&html);
        let a = |i: usize| state.messages[i].attachment.clone().unwrap();
        assert_eq!(
            a(0).thumbnail.as_deref(),
            Some("video_files/v.mp4_thumb.jpg")
        );
        assert_eq!(a(0).duration_secs, Some(26));
        assert_eq!(a(1).original_name.as_deref(), Some("report.pdf"));
        assert_eq!(a(2).kind, MediaKind::Audio);
        assert_eq!(a(2).title.as_deref(), Some("Great Song"));
        assert_eq!(a(2).duration_secs, Some(205));
        assert_eq!(a(3).kind, MediaKind::Sticker);
        assert_eq!(a(3).thumbnail, None);
    }

    #[test]
    fn reply_targets() {
        let reply = |inner: &str| {
            let html = wrap(&format!(
                r##"<div class="message default clearfix" id="message5"><div class="body">{DATE}
<div class="from_name">Bob</div><div class="reply_to details">{inner}</div><div class="text">x</div></div></div>"##
            ));
            parse(&html).messages[0].reply_to
        };
        assert_eq!(
            reply(
                r##"In reply to <a href="#go_to_message18432" onclick="return GoToMessage(18432)">this message</a>"##
            ),
            Some(18432)
        );
        assert_eq!(
            reply(r##"In reply to <a href="messages2.html#go_to_message77">this message</a>"##),
            Some(77)
        );
        assert_eq!(
            reply(r##"In reply to <a href="" onclick="return GoToMessage(9)">this message</a>"##),
            Some(9)
        );
        assert_eq!(reply("In reply to a deleted message"), None);
        assert_eq!(reply(r##"<a href="#go_to_message">x</a>"##), None);
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("00:18"), Some(18));
        assert_eq!(parse_duration("1:02:03"), Some(3723));
        assert_eq!(parse_duration("18"), None);
        assert_eq!(parse_duration("1.1 MB"), None);
        assert_eq!(parse_duration("99999999:99"), None);
        assert_eq!(parse_duration("1:2:3:4"), None);
    }
}
