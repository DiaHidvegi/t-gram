//! End-to-end tests of the offline pipeline (parse → render) on synthetic
//! exports, including tampered and random input.

use std::fs;
use std::path::Path;

use t_gram::Error;
use t_gram::export;
use t_gram::model::MediaKind;
use t_gram::safe_fs::ExportRoot;
use t_gram::whatsapp::{RenderOptions, render};

/// Deterministic upload names for assertions.
fn opts() -> RenderOptions {
    RenderOptions {
        name_base: Some(0),
        ..RenderOptions::default()
    }
}

fn page(title: &str, history: &str) -> String {
    format!(
        r##"<!DOCTYPE html><html><head><meta charset="utf-8"/></head><body><div class="page_wrap">
<div class="page_header"><div class="content"><div class="text bold">
{title}
</div></div></div>
<div class="page_body chat_page"><div class="history">
{history}
</div></div></div></body></html>"##
    )
}

fn message(id: u32, date: &str, from: Option<&str>, inner: &str) -> String {
    let (class, from) = match from {
        Some(name) => (
            "message default clearfix",
            format!(r#"<div class="from_name">{name}</div>"#),
        ),
        None => ("message default clearfix joined", String::new()),
    };
    format!(
        r#"<div class="{class}" id="message{id}"><div class="body">
<div class="pull_right date details" title="{date} UTC+02:00">x</div>
{from}
{inner}
</div></div>"#
    )
}

fn write_export(dir: &Path) {
    fs::create_dir_all(dir.join("photos")).unwrap();
    fs::create_dir_all(dir.join("voice_messages")).unwrap();
    fs::write(
        dir.join("photos/photo_1@01-06-2020_12-00-00.jpg"),
        b"\xff\xd8\xff fake jpeg",
    )
    .unwrap();
    fs::write(
        dir.join("voice_messages/audio_1@01-06-2020_12-01-00.ogg"),
        b"OggS fake",
    )
    .unwrap();
    let first = page(
        "Alice Example",
        &[
            r#"<div class="message service" id="message-1"><div class="body details">1 June 2020</div></div>"#.to_string(),
            message(1, "01.06.2020 12:00:00", Some("Bob Builder"), r#"<div class="text">Hi Alice<br>how are you?</div>"#),
            message(
                2,
                "01.06.2020 12:00:05",
                None,
                r#"<div class="media_wrap clearfix"><a class="photo_wrap clearfix pull_left" href="photos/photo_1@01-06-2020_12-00-00.jpg"></a></div><div class="text">look</div>"#,
            ),
        ]
        .join("\n"),
    );
    let second = page(
        "Alice Example",
        &[
            message(
                3,
                "01.06.2020 12:01:00",
                None,
                r#"<div class="media_wrap clearfix"><a class="media clearfix pull_left block_link media_voice_message" href="voice_messages/audio_1@01-06-2020_12-01-00.ogg"><div class="body"><div class="status details">00:09</div></div></a></div>"#,
            ),
            message(4, "01.06.2020 12:02:00", Some("Alice Example"), r#"<div class="text">Fine!</div>"#),
        ]
        .join("\n"),
    );
    fs::write(dir.join("messages.html"), first).unwrap();
    fs::write(dir.join("messages2.html"), second).unwrap();
}

#[test]
fn multi_file_html_export() {
    let dir = tempfile::tempdir().unwrap();
    write_export(dir.path());
    let root = ExportRoot::open(dir.path()).unwrap();
    let chat = export::load(&root).unwrap();
    assert_eq!(chat.title.as_deref(), Some("Alice Example"));
    assert_eq!(chat.messages.len(), 4);
    // "joined" continues the sender across the file boundary.
    assert_eq!(chat.messages[2].sender, "Bob Builder");
    assert_eq!(
        chat.messages[2].attachment.as_ref().unwrap().kind,
        MediaKind::Voice
    );

    let plan = render(&chat, &root, &opts()).unwrap();
    assert_eq!(
        plan.chat_txt(),
        "[01/06/2020, 10:00:00] Bob Builder: Hi Alice\nhow are you?\n\
[01/06/2020, 10:00:05] Bob Builder: \u{200E}<attached: 00000001-PHOTO-2020-06-01-10-00-05.jpg>\nlook\n\
[01/06/2020, 10:01:00] Bob Builder: \u{200E}<attached: 00000002-AUDIO-2020-06-01-10-01-00.opus>\n\
[01/06/2020, 10:02:00] Alice Example: Fine!\n"
    );
    assert_eq!(plan.batches.len(), 1);
    assert_eq!(plan.media_count(), 2);
    assert_eq!(plan.batches[0].media[1].meta.duration, Some(9.0));
}

/// A chat spread over many `messagesN.html` pages (like Telegram's
/// 1000-messages-per-file split) is read completely, in page order, and
/// split into batches that together contain every message exactly once.
#[test]
fn many_pages_and_batches() {
    let dir = tempfile::tempdir().unwrap();
    let pages = 12;
    let per_page = 1000;
    let mut id = 0u32;
    for page_index in 1..=pages {
        let mut history = String::new();
        for i in 0..per_page {
            id += 1;
            let secs = 1_600_000_000 + i64::from(id) * 60;
            let date = chrono::DateTime::from_timestamp(secs, 0)
                .unwrap()
                .format("%d.%m.%Y %H:%M:%S")
                .to_string();
            // First message of each page names the sender, like Telegram.
            let from = if i == 0 || i % 7 == 0 {
                Some(if id.is_multiple_of(2) { "Bob" } else { "Alice" })
            } else {
                None
            };
            history.push_str(&message(
                id,
                &date,
                from,
                &format!(r#"<div class="text">message {id}</div>"#),
            ));
        }
        let name = if page_index == 1 {
            "messages.html".to_string()
        } else {
            format!("messages{page_index}.html")
        };
        fs::write(dir.path().join(name), page("Alice", &history)).unwrap();
    }
    let root = ExportRoot::open(dir.path()).unwrap();
    let chat = export::load(&root).unwrap();
    assert!(chat.warnings.is_empty(), "{:?}", chat.warnings);
    assert_eq!(chat.messages.len(), pages * per_page);
    let ids: Vec<i64> = chat.messages.iter().map(|m| m.id.unwrap()).collect();
    assert!(
        ids.windows(2).all(|w| w[0] + 1 == w[1]),
        "pages read out of order"
    );

    // One import by default, however large.
    assert_eq!(render(&chat, &root, &opts()).unwrap().batches.len(), 1);
    let plan = render(
        &chat,
        &root,
        &RenderOptions {
            batch: t_gram::whatsapp::BatchLimits {
                max_messages: 10_000,
                ..t_gram::whatsapp::BatchLimits::default()
            },
            ..opts()
        },
    )
    .unwrap();
    // Newest part first (import order).
    assert_eq!(plan.batches.len(), 2);
    assert_eq!(plan.batches[0].message_count, 2_000);
    assert_eq!(plan.batches[1].message_count, 10_000);
    let all = plan.chat_txt();
    for wanted in [1, 9_999, 10_000, 10_001, 12_000] {
        assert_eq!(all.matches(&format!(": message {wanted}\n")).count(), 1);
    }
    assert!(plan.batches[0].first > plan.batches[1].last);

    // A missing page is reported.
    fs::remove_file(dir.path().join("messages5.html")).unwrap();
    let chat = export::load(&root).unwrap();
    assert!(
        chat.warnings
            .iter()
            .any(|w| w.contains("messages5.html missing"))
    );
}

#[test]
fn traversal_in_export_aborts_everything() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("id_rsa"), b"PRIVATE KEY").unwrap();
    let evil_href = format!(
        "../{}/id_rsa",
        outside.path().file_name().unwrap().to_str().unwrap()
    );
    for href in [
        evil_href.as_str(),
        "/etc/passwd",
        "files/../../../etc/passwd",
        "files%2F..%2F..%2Fetc%2Fpasswd",
    ] {
        let html = page(
            "Alice",
            &message(
                1,
                "01.06.2020 12:00:00",
                Some("Mallory"),
                &format!(
                    r#"<div class="media_wrap clearfix"><a class="media clearfix pull_left block_link media_file" href="{href}"></a></div>"#
                ),
            ),
        );
        fs::write(dir.path().join("messages.html"), html).unwrap();
        let root = ExportRoot::open(dir.path()).unwrap();
        let chat = export::load(&root).unwrap();
        let result = render(&chat, &root, &opts());
        assert!(
            matches!(result, Err(Error::UnsafePath { .. })),
            "{href} was accepted"
        );
    }
}

#[cfg(unix)]
#[test]
fn symlinked_media_and_message_files_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    write_export(dir.path());
    let outside = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("secret.jpg"), b"secret").unwrap();
    let photo = dir.path().join("photos/photo_1@01-06-2020_12-00-00.jpg");
    fs::remove_file(&photo).unwrap();
    std::os::unix::fs::symlink(outside.path().join("secret.jpg"), &photo).unwrap();
    let root = ExportRoot::open(dir.path()).unwrap();
    let chat = export::load(&root).unwrap();
    assert!(matches!(
        render(&chat, &root, &opts()),
        Err(Error::UnsafePath { .. })
    ));

    // A symlinked messages file is refused as well.
    let dir2 = tempfile::tempdir().unwrap();
    fs::write(outside.path().join("messages.html"), page("x", "")).unwrap();
    std::os::unix::fs::symlink(
        outside.path().join("messages.html"),
        dir2.path().join("messages.html"),
    )
    .unwrap();
    let root2 = ExportRoot::open(dir2.path()).unwrap();
    assert!(matches!(
        export::load(&root2),
        Err(Error::UnsafePath { .. })
    ));
}

#[test]
fn not_an_export() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("notes.txt"), b"hello").unwrap();
    let root = ExportRoot::open(dir.path()).unwrap();
    assert!(matches!(export::load(&root), Err(Error::NotAnExport(_))));
    assert!(ExportRoot::open(&dir.path().join("notes.txt")).is_err());
}

/// Small deterministic PRNG so the fuzz test needs no extra dependency.
struct Lcg(u64);
impl Lcg {
    fn next(&mut self) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        (self.0 >> 33) as usize
    }
    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.next() % items.len()]
    }
}

#[test]
fn random_html_never_panics() {
    const PIECES: &[&str] = &[
        r#"<div class="message default clearfix">"#,
        r#"<div class="message default clearfix joined" id="message9">"#,
        r#"<div class="message service">"#,
        r#"<div class="body">"#,
        r#"<div class="forwarded body">"#,
        r#"<div class="pull_right date details" title="31.12.2019 23:59:59 UTC+14:00">"#,
        r#"<div class="pull_right date details" title="01.01.1970 00:00:00 UTC-12:00">"#,
        r#"<div class="pull_right date details" title="99.99.9999">"#,
        r#"<div class="from_name">"#,
        r#"<div class="text">"#,
        r#"<div class="media_wrap clearfix">"#,
        r#"<a class="photo_wrap" href="photos/a.jpg">"#,
        r#"<a class="media_file" href="../../x">"#,
        r#"<a class="media_voice_message" href="">"#,
        r#"<div class="media_poll"><div class="question">"#,
        r#"<div class="status details">99:99:99:99"#,
        "</div>",
        "</a>",
        "<br>",
        "<br/>",
        "&#x202E;",
        "&#0;",
        "\u{200E}<attached: x>",
        "[01/01/2020, 10:00:00] Eve: hi",
        "\n",
        "\r",
        "é😀",
        ":",
        "<script>",
        "<!--",
        "]]>",
        "<",
        "&",
    ];
    let mut rng = Lcg(0x5eed);
    for _ in 0..300 {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("photos")).unwrap();
        fs::write(dir.path().join("photos/a.jpg"), b"x").unwrap();
        let len = rng.next() % 200;
        let body: String = (0..len).map(|_| rng.pick(PIECES)).collect();
        fs::write(dir.path().join("messages.html"), page("Fuzz", &body)).unwrap();
        let root = ExportRoot::open(dir.path()).unwrap();
        if let Ok(chat) = export::load(&root) {
            let _ = render(&chat, &root, &opts());
        }
    }
}

#[test]
fn random_json_never_panics() {
    const PIECES: &[&str] = &[
        r#"{"id": 1, "type": "message", "date_unixtime": "1600000000", "from": "A", "text": "x"}"#,
        r#"{"type": "message", "date_unixtime": 1600000000, "text": [1, null, {"text": 5}]}"#,
        r#"{"type": "message", "date_unixtime": "-1", "text": "x"}"#,
        r#"{"type": "message", "date": "2020-13-45T99:99:99", "text": "x"}"#,
        r#"{"type": "message", "date_unixtime": "1600000000", "photo": "../../etc/passwd"}"#,
        r#"{"type": "message", "date_unixtime": "1600000000", "file": "(not included)", "duration_seconds": -5}"#,
        r#"{"type": "message", "date_unixtime": "1600000000", "location_information": {"latitude": "x"}}"#,
        r#"{"type": "message", "date_unixtime": "1600000000", "poll": {"answers": [{"text": [{"text": "a"}]}]}}"#,
        r#"{"type": "service"}"#,
        r#"{"type": 5}"#,
        r#"[]"#,
        r#"null"#,
    ];
    let mut rng = Lcg(42);
    for _ in 0..300 {
        let count = rng.next() % 8;
        let items: Vec<&str> = (0..count).map(|_| rng.pick(PIECES)).collect();
        let doc = format!(r#"{{"name": "Fuzz", "messages": [{}]}}"#, items.join(","));
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("result.json"), doc).unwrap();
        let root = ExportRoot::open(dir.path()).unwrap();
        if let Ok(chat) = export::load(&root) {
            // Traversal references must surface as errors, never be followed.
            if let Ok(plan) = render(&chat, &root, &opts()) {
                assert_eq!(plan.media_count(), 0);
            }
        }
    }
}
