# t-gram

Re-import a chat you exported from Telegram back into Telegram.

Telegram's [history import API](https://core.telegram.org/api/import) accepts
chat exports from WhatsApp, LINE and KakaoTalk, but not Telegram's own
exports. `t-gram` converts a Telegram Desktop export (HTML or JSON) into the
WhatsApp format Telegram's importer understands, then runs the official
import with your messages and media.

## Requirements

- Rust (install with [rustup](https://rustup.rs)). Then `cargo build --release`.
  The binary is at `target/release/t-gram`.
- Your own **API ID and API hash** from <https://my.telegram.org> →
  *API development tools*.
- A destination Telegram accepts for imports:
  - a **private chat with a mutual contact** (you both have each other saved
    as contacts), or
  - a **supergroup** where you are the owner or an admin with the *Change
    group info* right. Basic groups become supergroups when you change
    certain settings, such as making the history visible to new members.

## Usage

1. **Export** the chat in Telegram Desktop: open the chat, then ⋮ → *Export chat
   history*. Pick HTML or JSON and tick the media you want included.

2. **Inspect it offline.** This sends nothing anywhere:

   ```sh
   t-gram inspect ~/Downloads/Telegram\ Desktop/ChatExport_2026-12-01
   ```

   It prints the message count, the date range, the senders and the media.
   Add `--list-media` to see every file and how it will appear (photo, voice
   message, round video, …). Add `--write-chat-txt /some/new/file.txt` to see
   the exact text that would be uploaded. That file is created readable only
   by you; delete it afterwards.

3. **Do a trial import** of a few messages into a throwaway supergroup.
   Check that the dates, senders and media look right:

   ```sh
   t-gram import <export-dir> --limit 20
   ```

4. **Import for real:**

   ```sh
   t-gram import <export-dir>              # pick the destination from your chats
   t-gram import <export-dir> --to @user   # or name it by public username
   ```

   You log in with your phone number, the login code and your two-step
   verification password if you have one. You then pick the destination, see
   Telegram's own confirmation text, and type `IMPORT` to start.

Type the API ID and hash when asked; the hash is read without echo. For
scripting you can set `TG_API_ID` and `TG_API_HASH` instead, but environment
variables can end up in shell history and are visible to other programs you
run, so typing them is safer.

## Media: imported as it originally appeared

Each attachment is uploaded with the details Telegram needs to show it the way
it looked in the original chat. Values the export recorded (for example a
duration) are used first; the files' own headers fill the gaps.

| In the original chat | Imported as |
| --- | --- |
| Photo | Photo |
| Video | Video, with its size (portrait or landscape), duration and the export's preview image |
| Round video message | Round video message (round flag, size, duration, preview) |
| Voice message | Voice message with its duration |
| GIF | GIF (silent looping video) |
| Sticker | Sticker, with its emoji (JSON exports) and size |
| Music | Music, with title, performer and duration |
| File | File with its original name, kept a file even if it is an image or video |

If Telegram rejects one of these details for a file, the tool retries that
file with fewer details (first without the preview, then as a plain file), so
one odd file cannot block the import. Each such fallback is reported.

Some things cannot be reproduced through the import API:

- **Voice waveforms:** voice messages play normally but show flat bars, since
  the export does not include the waveform.
- **Sticker packs:** imported stickers are not linked to their pack.
- **Replies, reactions, edits, text formatting:** not carried over.
- **Forwards:** shown as a "[Forwarded from …]" line.
- **Locations, contacts, polls, calls:** become text.
- **Media missing from the export:** becomes a short note. This happens when
  the media type was not ticked when exporting.

## Large chats: batches and resuming

There is no limit on the size of the chat. HTML exports split into
`messages.html`, `messages2.html`, `messages3.html`, … are read in order, and
a gap in that numbering is reported. A large chat is imported in **batches**,
oldest first. Each batch is a complete import of its own. By default a batch
holds at most 10,000 messages, 2 GB of media and 64 MB of text; the
`--batch-messages` and `--batch-media-mb` options change this. `inspect`
lists the batches.

- Nothing from a batch is visible in the chat until that batch is complete.
- Telegram processes one import per chat at a time. If it asks to wait for the
  previous batch to finish processing, the tool waits automatically.
- A temporary failure (network drop, expired upload session, server error)
  before a batch starts retries that batch from scratch, up to 3 times.
- If a run still stops, the tool says which batches are done and prints the
  command to continue, for example `--start-batch 4`. Use the same export and
  options, so the batches line up and nothing is imported twice.

The one limit that batching cannot remove is Telegram's: a single file can be
at most 2000 MB. Larger files (possible only if you raised Telegram Desktop's
export size limit) are imported as a short note. `inspect` reports how many
there are before anything is uploaded.

## Security model

- **Nothing is written to disk.** The login session (MTProto authorization
  key) lives only in memory. After login the tool always logs out
  (`auth.logOut`, which destroys the key on Telegram's side): on success, on
  errors, on Ctrl-C, when the terminal is closed (SIGHUP), on SIGTERM, and if a
  library panics. If logging out is impossible (for example the network is
  gone), it tells you. Only a hard kill (`kill -9`, power loss) skips this. The
  in-memory key is then lost with the process, but the session "t-gram
  history importer" stays listed under Settings → Devices until Telegram
  expires it, and you can terminate it there.
- **Secrets are never echoed or stored.** The 2FA password and the API hash are
  read without echo and held in buffers that wipe themselves when dropped.
  Copies made inside the Telegram library are outside that guarantee. The
  password is checked with SRP, so it is never sent to Telegram. Credentials are never accepted as
  command-line arguments, because those end up in shell history and process
  lists.
- **The only network peer is Telegram.** All traffic is MTProto with
  Telegram's built-in server keys (via [grammers](https://codeberg.org/Lonami/grammers)).
  There is no telemetry and no logging output.
- **The export folder is treated as untrusted.** Every file is opened through
  a confined resolver, which refuses:
  - `..` path components, absolute paths, URLs and backslashes;
  - percent-encoded tricks;
  - symlinks anywhere in the path;
  - hard links, FIFOs and devices;
  - files changed between validation and upload. Files are opened with
    `O_NOFOLLOW_ANY` on macOS, which refuses a symlink in any path component
    atomically, and each one's device, inode and size are checked against
    what was validated.

  So a crafted export cannot get `~/.ssh/id_rsa` or any other file outside
  the export uploaded. Any such reference aborts the whole run before anything
  is sent.

  Media stored outside Telegram's usual folders (`photos/`, `files/`, …) is
  flagged before you confirm. That catches an export that points at unrelated
  files sitting in the same folder.
- **Malformed or hostile exports cannot exhaust the machine.**
  - HTML pages are pre-scanned for absurd nesting depth or element counts
    before parsing.
  - Every traversal is bounded.
  - `result.json` is streamed with a byte budget per message and bounded
    readers for every field.
  - Total retained text is capped.

  All of these limits sit far above anything Telegram Desktop writes.
- **Message text cannot forge messages.** Text written by others in the chat
  could otherwise contain lines like `[01/01/2020, 10:00:00] You: …` or
  `<attached: …>`.
  - Any continuation line that starts with something other than a letter, or
    has a date near its start, gets an invisible character in front.
  - Attachment markers are replaced with look-alikes.
  - Upload file names start from a random number on every run, so text cannot
    guess another message's media.
  - Sender names are single-line and colon-free.

  Together these keep such text from being parsed as new messages or
  attachments.
- **Your terminal cannot be hijacked.** Before printing, text from the export
  or from Telegram is stripped of:
  - control characters and escape sequences;
  - bidi overrides and zero-width characters.

  It is also capped by display width, so a long name cannot wrap into a fake
  line.
- **Wrong-chat protection.** Before you type `IMPORT`, the tool shows:
  - the destination with its Telegram ID (and phone number for contacts), so
    people with the same name are told apart;
  - Telegram's confirmation text;
  - a warning if the export's chat name and the destination share no word.

  No message text goes to Telegram before you confirm. Nothing becomes
  visible in the chat until a batch's final `startHistoryImport` call. Any
  failure before that leaves the chat untouched.
- The crate forbids `unsafe` code. Outside tests it denies `unwrap`, `expect`,
  `panic!` and unchecked indexing, so malformed input produces errors, not
  crashes.

Exports contain private conversations. Keep them out of version control:
`examples/` is gitignored for that reason.

## Limitations

Telegram documents the import API calls but not the format its server-side
parser accepts. The tool uses WhatsApp's iOS export format (`[dd/mm/yyyy,
HH:MM:SS] Name: text`), which Telegram's own apps import. Some behaviour can
only be confirmed by a trial import:

- **Timestamps** are written in UTC by default. Telegram's official apps send
  their time zone when they connect, but this tool does not, so the server is
  expected to read the times as UTC. If a trial import shows times shifted by
  your UTC offset, use `--utc-offset +HH:MM`.
- **Which side messages appear on** in a private chat is decided by
  Telegram, presumably by matching sender names.
- What cannot be reproduced is listed under "Media" above.
- Imported messages show a small "imported" label and keep their original
  dates. An import can't be undone as a whole, but the messages can be deleted.
