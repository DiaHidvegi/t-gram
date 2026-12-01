<div align="center">

# t-gram

**Put your exported Telegram chats back into Telegram, with original dates, photos, voice messages and videos.**

[![Rust 1.100+](https://img.shields.io/badge/rust-1.100%2B-orange?logo=rust)](https://www.rust-lang.org)
[![unsafe forbidden](https://img.shields.io/badge/unsafe-forbidden-brightgreen)](#security)
[![Platform](https://img.shields.io/badge/platform-macOS%20%7C%20Linux-lightgrey)](#install)
[![Uses](https://img.shields.io/badge/uses-official%20history%20import%20API-2aa1da)](https://core.telegram.org/api/import)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

[Quick start](#quick-start) · [Features](#features) · [How it works](#how-it-works) · [Security](#security) · [CLI](#cli-reference) · [FAQ](#faq)

</div>

---

Telegram can import chat histories from WhatsApp, LINE and KakaoTalk, but not
from **Telegram's own exports**. If you exported a chat with Telegram Desktop
(*Export chat history*), there has been no way to bring it back: after the
other person deleted it, after a chat was lost, or to merge it into a group.

**t-gram** fills that gap. It reads a Telegram Desktop export, converts it into
a format Telegram's official importer accepts, and uploads it through the
[history import API](https://core.telegram.org/api/import). Messages keep
their original timestamps, and every photo, voice note, round video and
sticker goes back in as what it was.

```console
$ t-gram inspect ~/Downloads/ChatExport_2024-11-17 --list-media
Export:      "Alice Example" (HTML export)
Messages:    1840 to import (1840 in export, 212 service entries skipped)
Period:      2019-03-02 08:14 UTC → 2024-11-17 21:40 UTC (written as UTC+00:00)
Senders:     Alice Example (951), Bob Example (889)
Media:       64 files, 48.3 MB (3 files, 41 photos, 2 stickers, 6 videos, 4 video messages, 8 voice messages)
Batches:     1 (imported in one go)

Media files:
  [batch 1] photos/photo_12@14-07-2021_18-02-11.jpg → photo, 211.4 KB
  [batch 1] voice_messages/audio_3@02-08-2021_09-15-40.ogg → voice message, 0:41, 88.0 KB
  [batch 1] round_video_messages/file_1@11-09-2021_12-30-05.mp4 → round video message, 240×240, 0:12, with preview, 640.2 KB
  [batch 1] video_files/video_2@24-12-2022_19-44-31.mp4 → video, 1080×1920, 0:37, with preview, 9.8 MB
  [batch 1] files/thesis_final.pdf → file, "thesis_final.pdf", 2.4 MB
  …

Nothing was sent anywhere. Use `t-gram import` to import.
```

## Features

- 📥 **Both export formats.** HTML (`messages.html`, `messages2.html`, …) and
  machine-readable JSON (`result.json`).
- 🎞️ **Media keeps its original form.** Photos, videos, round video messages,
  voice messages, GIFs, stickers, music and files go back in as what they
  were. See the [full table](#media-fidelity).
- 🕰️ **Original timestamps.** Messages appear at the time they were sent,
  labelled as imported.
- 💬 **Replies keep their context.** Each reply starts with a quote line
  (`↪ Name: start of the message…`) built from the reply links in the export.
- 📦 **No size limit.** Large chats are split into separate imports, and
  temporary failures are retried before anything becomes visible.
- 🧱 **Clear warnings before anything risky.** t-gram checks the destination
  chat and explains, before you confirm, what Telegram will do to messages
  already in it (see the [FAQ](#faq)).
- 🔍 **Offline preview.** `inspect` shows exactly what would be imported, without
  logging in or sending anything.
- 🛡️ **Built for untrusted input.**
  - The export is confined to its own folder.
  - Message text can't forge messages.
  - Your session never touches the disk.

  [More below](#security).
- 🦀 **One self-contained binary.** It is written in Rust with
  `#![forbid(unsafe_code)]`, and talks to Telegram over MTProto through
  [grammers](https://codeberg.org/Lonami/grammers).

## Quick start

### Install

```sh
cargo install --git https://github.com/DiaHidvegi/t-gram
```

Or build from source:

```sh
git clone https://github.com/DiaHidvegi/t-gram
cd t-gram
cargo install --path .       # installs the `t-gram` command into ~/.cargo/bin
```

Both put `t-gram` on your PATH. If you would rather not install it, use
`cargo build --release` and run `./target/release/t-gram` instead.

> [!TIP]
> `command not found: cargo` right after installing Rust? Open a new terminal,
> or run `source "$HOME/.cargo/env"` in the current one.

You need [Rust](https://rustup.rs) 1.100 or newer. The tool is
developed and tested on macOS. Linux should work too.

### 1. Get API credentials

Create an application at <https://my.telegram.org> → **API development tools**.
You get an **API ID** and an **API hash**. Use your own, and never share the
hash.

### 2. Export the chat

In **Telegram Desktop**: open the chat → ⋮ → **Export chat history**. Choose
HTML or JSON, and tick the media types you want to bring back.

Telegram Desktop creates a folder such as `ChatExport_2024-11-17`, containing
`messages.html` (or `result.json`) and folders like `photos/`. The commands
below take **the path to that folder**.

### 3. Preview offline

```sh
t-gram inspect ChatExport_2024-11-17 --list-media
```

### 4. Do a trial import

Create a new, empty group and import a few messages into it, to check the
dates, senders and media. Pick a `--limit` that includes messages from both
people:

```sh
t-gram import ChatExport_2024-11-17 --limit 20
```

> [!WARNING]
> Prefer an **empty** chat. Importing into a chat that already has messages,
> such as the original conversation, irreversibly changes those messages:
> their replies, read checkmarks and even their dates (see the [FAQ](#faq)).
> t-gram shows a warning and asks you to type `IMPORT ANYWAY` first.

### 5. Import

```sh
t-gram import ChatExport_2024-11-17             # pick the destination from your chats
t-gram import ChatExport_2024-11-17 --to @bob   # or by public username
```

You log in with your phone number, the login code and your two-step
verification password if you have one. Then you choose the destination,
review Telegram's own confirmation text, and type `IMPORT`. If anything looks
risky, t-gram lists it in a "Please read before importing" block and asks for
`IMPORT ANYWAY` instead. Examples: the chat already has messages, the import
is split, or a private-chat import contains only one person's messages.

> [!NOTE]
> Telegram allows imports into **private chats with a mutual contact** (you
> both have each other saved as contacts) and into **supergroups** where you
> can change group info.

## How it works

```mermaid
flowchart LR
    A["Telegram Desktop export<br/>messages*.html or result.json<br/>+ media folders"] --> B["safe_fs<br/>confined, verified<br/>file access"]
    B --> C["export<br/>HTML / JSON parsers"]
    C --> D["whatsapp<br/>render, neutralise,<br/>batch"]
    D --> E["import<br/>initHistoryImport →<br/>uploadImportedMedia →<br/>startHistoryImport"]
    E --> F[("Telegram")]
```

1. **Read.** Every file is opened through a confined resolver. The HTML or JSON
   is parsed into messages, senders and attachments.
2. **Convert.** The chat is rendered in WhatsApp's iOS export format, the input
   Telegram's importer understands. Media is described with the attributes
   Telegram needs to show it as it originally appeared, using values from the
   export or read from the files' own headers.
3. **Import.** For each batch, the tool:
   1. uploads the chat file;
   2. uploads every media file;
   3. asks Telegram to start the import.

   Nothing becomes visible in the chat until that last step.

## Media fidelity

| In the original chat | Imported as |
| --- | --- |
| Photo | Photo |
| Video | Video with its size (portrait or landscape), duration and preview |
| Round video message | Round video message |
| Voice message | Voice message with its duration |
| GIF | GIF (silent looping video) |
| Sticker | Sticker with its size, and its emoji (JSON exports) |
| Music | Music with title, performer and duration |
| File | File under its original name, kept a file even if it is an image |

**Replies.** Telegram's import has no concept of replies, and a reply can't be
added to a message afterwards. So t-gram uses the reply links stored in the
export to start each reply with a quote line:

```text
↪ Bob: Oh fun! How far is Abuja from your home?
It's 2 hours by plane and 8 by road
```

It isn't a tappable preview, but it shows what was answered. Use
`--no-reply-quotes` to leave it out.

If Telegram rejects a detail for one file, that file is retried in simpler
form: first without its preview, then as a plain file. One odd file can't
block the import, and each fallback is reported.

## Large chats

There is no limit on chat size. A large chat is split into **batches**, each a
complete import of its own, imported oldest first. By default a batch holds at
most 10,000 messages, 2 GB of media and 64 MB of text.

- **Atomic.** A batch is invisible until it is complete.
- **Patient.** When Telegram is still processing the previous batch, the tool
  waits as long as Telegram asks.
- **Self-healing.** A network drop, expired upload session or server error
  before a batch starts retries the whole batch, up to 3 times.
- **Resumable.** If a run still stops, the tool tells you which batches are
  done and prints the command to continue, for example `--start-batch 4`.

> [!CAUTION]
> Every batch after the first goes into a chat that already has messages. In a
> test, a second import into the same chat got **today's date** instead of the
> original dates. When a chat would be split, t-gram warns you and prints the
> options that import it in one go instead, for example
> `--batch-messages 25000 --batch-media-mb 6000`.

The only limit batching can't remove is Telegram's own **2000 MB per file**.
Such files are imported as a short note, and `inspect` counts them before
anything is uploaded.

## Security

Your chats are private, and an export can come from anywhere, so t-gram treats
its input as untrusted and its credentials as secret.

| Risk | How t-gram handles it |
| --- | --- |
| A crafted export makes the tool upload your other files (`../../.ssh/id_rsa`, symlinks, hard links) | All paths stay inside the export folder. The tool refuses traversal, absolute paths, URLs, symlinks anywhere in the path (`O_NOFOLLOW_ANY` on macOS), hard links, FIFOs, and files swapped after validation (inode and size check). Any violation aborts before anything is sent. |
| Someone in the chat writes `[01/01/2020, 10:00:00] You: …` to forge a message | Lines that could be read as a message header get an invisible neutraliser. Attachment markers are defused. Upload names are randomised on every run. |
| The login session gets stolen | The session lives only in memory. The tool always logs out (`auth.logOut`) on success, errors, Ctrl-C, SIGTERM, a closed terminal, and library panics. |
| Credentials get exposed | The 2FA password and API hash are read without echo and held in self-wiping buffers. The password is verified with SRP, never sent. Credentials are never accepted as command-line arguments. |
| Escape sequences in names or messages hijack your terminal | Everything printed is stripped of control, bidi and zero-width characters, and capped by display width. |
| The chat goes into the wrong destination, or on top of existing messages | The destination is shown with its ID (and phone for contacts), alongside Telegram's confirmation text. Warnings cover a name mismatch and existing messages Telegram would rewrite, and any warning requires typing `IMPORT ANYWAY`. Nothing is sent before you confirm. |
| A hostile export exhausts memory or CPU | HTML is pre-scanned for absurd nesting before parsing. JSON is streamed with a byte budget per message. Every traversal and total are bounded. |
| Malformed input crashes the tool | The crate forbids `unsafe`, and outside tests it denies `unwrap`, `expect`, `panic!` and unchecked indexing. Media headers are read by bounds-checked parsers. |

The only network peer is Telegram. There is no telemetry and no log output.

> [!IMPORTANT]
> Exports contain private conversations. Keep them out of version control:
> this repository ignores `examples/` for local test data.

## CLI reference

```text
t-gram inspect <EXPORT_DIR> [OPTIONS]   Preview offline; sends nothing
t-gram import  <EXPORT_DIR> [OPTIONS]   Log in and import
```

`<EXPORT_DIR>` is the folder Telegram Desktop created, e.g.
`~/Downloads/Telegram Desktop/ChatExport_2024-11-17`. Pass the folder, not the
`messages.html` file inside it. Quote the path if it contains spaces.

| Option | Applies to | Description |
| --- | --- | --- |
| `--list-media` | inspect | List every media file and how it will appear |
| `--write-chat-txt <FILE>` | inspect | Write the generated chat file to a new file, readable only by you |
| `--to <@USERNAME>` | import | Destination by public username (otherwise you pick from your chats) |
| `--start-batch <N>` | import | Resume an interrupted import at batch `N` |
| `--limit <N>` | both | Use only the first `N` messages (trial runs) |
| `--utc-offset <+HH:MM>` | both | Time zone the timestamps are written in (default: your computer's time zone) |
| `--batch-messages <N>` | both | Messages per batch (default 10000; raise it to import in one go) |
| `--batch-media-mb <MB>` | both | Megabytes of media per batch (default 2048) |
| `--no-reply-quotes` | both | Don't start replies with a quote line of the message they answer |

Credentials are prompted for. `TG_API_ID` and `TG_API_HASH` work for
scripting, but typing them is safer.

## Use as a library

The offline pipeline is a plain Rust library:

```rust
use t_gram::{export, safe_fs::ExportRoot, whatsapp};

let root = ExportRoot::open("ChatExport_2024-11-17".as_ref())?;
let chat = export::load(&root)?;
let plan = whatsapp::render(&chat, &root, &whatsapp::RenderOptions::default())?;

println!("{} messages in {} batch(es)", plan.message_count, plan.batches.len());
for media in plan.media() {
    println!("{} → {:?}", media.file.rel_path, media.kind);
}
```

The import protocol (`t_gram::import`) is written against a small
`ImportApi` trait. That makes it testable offline, and lets you plug in
another MTProto client.

## FAQ

<details>
<summary><b>Will the other person see the imported messages?</b></summary>

Yes. Imported messages become part of the chat for everyone in it, marked as
imported and shown at their original dates.
</details>

<details>
<summary><b>Can I undo an import?</b></summary>

Not as a whole, but the imported messages can be deleted like any others. Do
the trial import into a throwaway group first.
</details>

<details>
<summary><b>The times are shifted by a few hours.</b></summary>

The chat file carries no time zone, and Telegram reads its times as your local
time. t-gram therefore writes them in your computer's current time zone. If
your Telegram account was used in a different time zone, re-run with
`--utc-offset +HH:MM`.
</details>

<details>
<summary><b>What happens to messages already in the chat?</b></summary>

Importing into a chat that already has messages was tested, and on every
device Telegram rewrote the existing messages that come after the imported
ones:

- their replies lost the quoted message ("Deleted message", or no quote at
  all);
- their read checkmarks reset from ✓✓ to ✓;
- on a repeated import, their dates changed to the day of the import. So did
  the dates of the newly imported messages.

Their text and media stay, but none of this can be repaired afterwards. t-gram
never edits or deletes messages; this is Telegram's server rewriting the chat.
That is why t-gram checks the destination first. If the chat has messages, it
explains this and asks you to type `IMPORT ANYWAY`.
</details>

<details>
<summary><b>My own message appeared on the other person's side.</b></summary>

In private chats Telegram decides the sides from the sender names in the
import. When an import contained only one person's messages, Telegram put the
user's own message on the other side. Make sure an import, including a trial
with `--limit`, contains messages from both of you. t-gram warns when it
doesn't.
</details>

<details>
<summary><b>Why do I need my own API ID?</b></summary>

Telegram requires every client application to identify itself. Using your own
credentials means nothing is shared with anyone else.
</details>

<details>
<summary><b>Telegram says "not a mutual contact".</b></summary>

For private chats, Telegram only allows imports when you both have each other
saved as contacts. Alternatively, import into a group.
</details>

<details>
<summary><b>What can't be brought back?</b></summary>

- **Voice waveforms.** Voice messages play normally but show flat bars.
- **Sticker packs.** Stickers aren't linked to their pack.
- **Tappable reply previews.** Replies get a quote line instead (see
  [Media fidelity](#media-fidelity)).
- **Reactions, edits and text formatting.**
- **Forwards.** They become a "[Forwarded from …]" line.
- **Locations, contacts and polls.** They become text.

Telegram decides which side of a private chat each message appears on.
</details>

## Development

```sh
cargo test                    # unit, integration and fuzz-style tests
cargo clippy --all-targets    # strict lints, must be clean
cargo fmt
```

```text
src/
├── main.rs         CLI
├── safe_fs.rs      confined, verified file access
├── export/         HTML and JSON parsers (+ time handling)
├── probe.rs        bounds-checked MP4 / Ogg Opus / WebP / JPEG header readers
├── whatsapp.rs     chat-file rendering, neutralisation, batching
├── import.rs       import protocol against the ImportApi trait
├── telegram.rs     grammers integration: login, chat selection, uploads
└── sanitize.rs     text, name and terminal sanitising
tests/pipeline.rs   end-to-end tests on synthetic exports
```

Contributions are welcome. Tests must use **synthetic exports only**; never
commit real chat data.

## License

[MIT](LICENSE) © 2026 Dia Hidvegi

## Acknowledgements

- [grammers](https://codeberg.org/Lonami/grammers) for the MTProto client.
- [scraper](https://github.com/rust-scraper/scraper) /
  [html5ever](https://github.com/servo/html5ever) for HTML parsing.

---

<sub>t-gram is an independent project. It is not affiliated with or endorsed by
Telegram. Use your own API credentials and follow the
<a href="https://core.telegram.org/api/terms">Telegram API Terms of Service</a>.</sub>
