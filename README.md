<div align="center">

# t-gram

**Put your exported Telegram chats back into Telegram, with original dates, photos, voice messages and videos.**

[![Rust 1.100+](https://img.shields.io/badge/rust-1.100%2B-orange?logo=rust)](https://www.rust-lang.org)
[![unsafe forbidden](https://img.shields.io/badge/unsafe-forbidden-brightgreen)](#security)
[![Platform](https://img.shields.io/badge/platform-macOS%20%7C%20Linux-lightgrey)](#quick-start)
[![Uses](https://img.shields.io/badge/uses-official%20history%20import%20API-2aa1da)](https://core.telegram.org/api/import)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

[Quick start](#quick-start) · [What gets imported](#what-gets-imported) · [Security](#security) · [CLI](#cli-reference) · [FAQ](#faq)

</div>

---

Telegram imports chat histories from WhatsApp, LINE and KakaoTalk, but not
from **its own exports**. t-gram fills that gap. It converts a Telegram Desktop
export (*Export chat history*, HTML or JSON) into a format Telegram's importer
accepts. You can then share it to Telegram on your phone, or let t-gram upload
it through the [history import API](https://core.telegram.org/api/import).
Messages keep their original dates, and photos, voice notes and videos go back
in as what they were.

## Features

- 📥 **HTML and JSON exports**, including multi-page exports (`messages.html`, `messages2.html`, …).
- 🎞️ **Media keeps its form.** Photos, videos, round videos, voice messages, GIFs, stickers, music and files.
- 💬 **Replies keep their context**, as a quote line built from the reply links in the export.
- 📱 **No login needed** with `pack`: you share the result to Telegram on your phone.
- 🔍 **Offline preview.** `inspect` shows exactly what would be sent, without logging in.
- ⚠️ **Clear warnings** before anything risky, such as importing into a chat that already has messages.
- 🛡️ **Safe with untrusted exports.** Files are confined to the export folder, message text can't forge messages, and the session never touches the disk.

## Quick start

```sh
cargo install --git https://github.com/DiaHidvegi/t-gram   # needs Rust 1.100+ (rustup.rs)
```

First, **export the chat** in Telegram Desktop: ⋮ → *Export chat history*,
HTML or JSON, tick the media you want. This creates a folder like
`ChatExport_2024-11-17`, which is what you pass to t-gram. Then pick one of
two ways to import it.

### Option 1: share a zip from your phone (easiest)

No login or API credentials needed.

1. **Pack** the export into a zip. It lands next to the export folder:
   ```sh
   t-gram pack ChatExport_2024-11-17
   ```
2. **Get the zip onto your phone.** Either send it to yourself in Telegram's
   *Saved Messages* and save it to your phone from there (works up to 2 GB,
   4 GB with Premium; delete it from Saved Messages afterwards), or copy it
   over a USB cable. Avoid other cloud services: the zip holds your private
   messages.
3. **Open it in the Files app → Share → Telegram.** Telegram recognises it as
   a chat history and asks which chat to import it into.

Telegram's app decides how media is shown here. Round videos, GIFs and
stickers may come out as ordinary videos or images; option 2 keeps them exact.

### Option 2: import directly from your computer

Gives exact media types and checks the destination chat first. Needs an API ID
and hash from <https://my.telegram.org> → *API development tools* (use your
own).

```sh
t-gram import ChatExport_2024-11-17             # pick the destination from your chats and contacts
t-gram import ChatExport_2024-11-17 --to @bob   # or by public username
```

You log in (phone number, login code, 2FA password if set), pick the
destination, review Telegram's confirmation text and type `IMPORT`.

**Either way**, `t-gram inspect ChatExport_2024-11-17 --list-media` shows what
would be imported first, offline.

> [!IMPORTANT]
> **Before importing, check these:**
> - **Import into an empty chat or a new group** if you can. In a chat that
>   already has messages, Telegram modifies the messages dated later than the
>   imported content (see the [FAQ](#faq)). Option 2 points this out before you
>   confirm.
> - **Do a trial first** with `--limit 20` into a new group, and make sure it
>   contains messages from both people.
> - **Private chats need a mutual contact.** Groups must be supergroups where
>   you can change group info.

Building from source instead: `git clone` the repository, then
`cargo install --path .`. If `cargo` isn't found right after installing Rust,
open a new terminal.

## What gets imported

`t-gram inspect --list-media` shows, before you import, how each file will
appear:

```console
$ t-gram inspect ChatExport_2024-11-17 --list-media
Messages:    1840 to import (1840 in export, 212 service entries skipped)
Media:       64 files, 48.3 MB (3 files, 41 photos, 2 stickers, 6 videos, 4 video messages, 8 voice messages)
…
Media files:
  [batch 1] voice_messages/audio_3@02-08-2021_09-15-40.ogg → voice message, 0:41, 88.0 KB
  [batch 1] round_video_messages/file_1@11-09-2021_12-30-05.mp4 → round video message, 240×240, 0:12, with preview, 640.2 KB
  [batch 1] files/thesis_final.pdf → file, "thesis_final.pdf", 2.4 MB
```

| Original | Imported as |
| --- | --- |
| Photo, video, GIF | Photo, video (with size, duration and preview), GIF |
| Round video, voice message | Round video message, voice message (with duration) |
| Sticker, music | Sticker (with size and emoji), music (with title and performer) |
| File | File under its original name |
| Reply | Message starting with a quote line: `↪ Bob: Oh fun! How far is…` (`--no-reply-quotes` to turn off) |

**Small differences from the original.** Everything in the table is imported,
but Telegram's import format can't carry a few details:

- **Stickers** appear as stickers, but tapping one doesn't open its sticker
  pack.
- **Replies** show the quote line above, not Telegram's tappable preview that
  jumps to the original message.
- **Reactions, the "edited" label and formatting** (bold, italic, spoilers)
  are not carried over; the text itself is, in its final edited form. Links
  with custom text keep their address in brackets: `this (https://…)`.
- **Forwards, locations, contacts and polls** come through as text, e.g.
  `[Forwarded from Alice]` or `[Location] 47.497912, 19.040235`.

If Telegram rejects a detail for a file, that file is retried in simpler form,
so one odd file can't block the import. Files over Telegram's **2000 MB**
upload limit become a short note.

**Large chats** are imported in one go, however large, and the import is
retried on temporary failures. You can split a chat into parts with
`--batch-messages` / `--batch-media-mb`, but only do so if Telegram refuses one
big import. In tests, Telegram placed each import *before* the messages
already in the chat, and changed the dates of those messages to the day of the
import. t-gram therefore numbers the parts in import order: part 1 holds the
newest messages and goes first. `pack` writes one zip per part.

## Security

| Risk | Protection |
| --- | --- |
| A crafted export makes t-gram upload other files (`../../.ssh/id_rsa`) | Paths are confined to the export folder. Traversal, absolute paths, symlinks (`O_NOFOLLOW_ANY`), hard links, FIFOs and files swapped after checking are all refused. |
| Message text forges messages or attachments | Lines that look like message headers are neutralised, attachment markers defused, and upload names randomised. |
| The login session is stolen | `pack` never logs in. For `import`, the session lives only in memory, and t-gram always logs out: on success, error, Ctrl-C, SIGTERM, a closed terminal, or a panic. |
| Credentials leak | The API hash and 2FA password are read without echo and wiped after use. The password is checked with SRP, so it is never sent. |
| Terminal escape sequences or look-alike names | All printed text is stripped of control, bidi and zero-width characters. |
| Hostile input exhausts memory or crashes the tool | Parsing is bounded and streamed. The code is `unsafe`-free, and outside tests it denies `unwrap`, `panic!` and unchecked indexing. |

The only network peer is Telegram. There is no telemetry and no logging.
Exports are private: this repository ignores `examples/` for local test data.

## CLI reference

```text
t-gram pack    <EXPORT_DIR> [OPTIONS]   write a zip to share to Telegram on your phone
t-gram import  <EXPORT_DIR> [OPTIONS]   log in and import directly
t-gram inspect <EXPORT_DIR> [OPTIONS]   preview offline; sends nothing
```

| Option | Description |
| --- | --- |
| `--out <FILE>` | *(pack)* Where to write the zip (default: next to the export folder) |
| `--list-media` | *(inspect)* List every media file and how it will appear |
| `--write-chat-txt <FILE>` | *(inspect)* Save the generated chat file (new file, readable only by you) |
| `--to <@USERNAME>` | *(import)* Destination by public username |
| `--start-batch <N>` | *(import)* Resume an interrupted split import at part `N` |
| `--since <DATE>` | Only messages from this date on, in your local time (`2019-06-01` or `"2019-06-01 18:30"`) |
| `--limit <N>` | Only the first `N` messages, from `--since` on if given (trial runs) |
| `--utc-offset <+HH:MM>` | Time zone for the timestamps (default: your computer's) |
| `--batch-messages <N>`, `--batch-media-mb <MB>` | Split into parts (off by default; see [Large chats](#what-gets-imported)) |
| `--no-reply-quotes` | No quote line on replies |

Credentials are prompted for. `TG_API_ID` and `TG_API_HASH` also work, but
typing them is safer.

## FAQ

<details>
<summary><b>What happens to messages already in the chat?</b></summary>

When importing into a chat that has messages, Telegram modifies the existing
messages dated later than the imported content, on every device:
- their replies lost the quoted message;
- their read checkmarks reset to ✓;
- on a repeated import, their dates changed to the day of the import.

None of this can be undone. t-gram never edits or deletes messages, but it
warns before you import into a chat that isn't empty. A cleared private chat
counts as empty, and it still shows up as a destination through your contacts.
</details>

<details>
<summary><b>The times are shifted.</b></summary>

Telegram reads the imported times as your local time, so t-gram writes them in
your computer's time zone. If your account normally runs in another time zone,
use `--utc-offset +HH:MM`. Messages sent from other time zones over the years
are fine: each keeps its exact moment. To check a summer-time message, run a
trial with e.g. `--since 2019-07-01 --limit 20`.
</details>

<details>
<summary><b>My own message appeared on the other person's side.</b></summary>

Telegram works out the sides from the sender names. With only one person's
messages in an import, it can guess wrong. Include messages from both of you;
t-gram warns when an import doesn't.
</details>

<details>
<summary><b>Can I undo an import?</b></summary>

Not as a whole, but imported messages can be deleted like any others. They are
visible to everyone in the chat.
</details>

## Development

```sh
cargo test && cargo clippy --all-targets && cargo fmt
```

```text
src/
├── main.rs, notice.rs   CLI and terminal warnings
├── safe_fs.rs           confined, verified file access
├── export/              HTML and JSON parsers
├── probe.rs             MP4 / Ogg Opus / WebP / JPEG header readers
├── whatsapp.rs          chat-file rendering, neutralisation, batching
├── import.rs            import protocol (behind the ImportApi trait)
├── telegram.rs          grammers integration: login, destinations, uploads
└── sanitize.rs          text and terminal sanitising
tests/pipeline.rs        end-to-end tests on synthetic exports
```

The offline pipeline (`export::load` → `whatsapp::render`) also works as a Rust
library. Contributions are welcome; tests must use **synthetic exports only**.

## License

[MIT](LICENSE) © 2026 Dia Hidvegi. Built on
[grammers](https://codeberg.org/Lonami/grammers) and
[scraper](https://github.com/rust-scraper/scraper).

<sub>t-gram is an independent project, not affiliated with or endorsed by
Telegram. Use your own API credentials and follow the
<a href="https://core.telegram.org/api/terms">Telegram API Terms of Service</a>.</sub>
