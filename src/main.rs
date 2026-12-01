//! `t-gram`: re-import a Telegram chat export into Telegram.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::io::{self, BufRead, Read, Write};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, anyhow, bail};
use chrono::{FixedOffset, Local, Offset, Utc};
use clap::{Args, Parser, Subcommand};
use futures_util::FutureExt;
use zeroize::Zeroizing;

mod notice;

use notice::Warning;
use t_gram::export;
use t_gram::import::{self, ImportApi, Progress};
use t_gram::model::MediaKind;
use t_gram::model::{Chat, ExportFormat};
use t_gram::safe_fs::ExportRoot;
use t_gram::sanitize::for_terminal;
use t_gram::telegram::{
    self, Connection, ExistingHistory, Prompter, Target, TargetKind, TelegramImportApi,
};
use t_gram::whatsapp::{self, Batch, BatchLimits, ImportPlan, PlannedMedia, RenderOptions};

#[derive(Parser)]
#[command(
    name = "t-gram",
    version,
    about = "Re-import a Telegram chat export (HTML or JSON) into Telegram",
    long_about = "Re-import a chat exported with Telegram Desktop (\"Export chat history\", HTML or \
JSON) into a Telegram chat, using Telegram's official history-import API.\n\n\
Run `inspect` first: it works offline and shows exactly what would be imported."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Write a zip you share to Telegram on your phone, which then imports it.
    /// No login or API credentials needed; nothing is sent anywhere by t-gram.
    Pack {
        #[command(flatten)]
        export: ExportArgs,
        /// Where to write the zip (must not exist yet). Default: next to the
        /// export folder, named after it.
        #[arg(long, value_name = "FILE")]
        out: Option<PathBuf>,
    },
    /// Check an export offline and show what would be imported. Sends nothing anywhere.
    Inspect {
        #[command(flatten)]
        export: ExportArgs,
        /// Also write the generated WhatsApp-format chat file to this new file
        /// (must not exist yet; created readable only by you).
        #[arg(long, value_name = "FILE")]
        write_chat_txt: Option<PathBuf>,
        /// List every media file that would be uploaded and how it will
        /// appear in Telegram.
        #[arg(long)]
        list_media: bool,
    },
    /// Log in to Telegram and import an export into a chat.
    ///
    /// Needs your own API ID and API hash from https://my.telegram.org, typed
    /// when asked (the hash without echo; TG_API_ID / TG_API_HASH environment
    /// variables also work). The login session is kept in memory only and is
    /// logged out at the end.
    Import {
        #[command(flatten)]
        export: ExportArgs,
        /// Destination by public username (e.g. @someone). Without it you
        /// search your chats and pick one.
        #[arg(long, value_name = "@USERNAME")]
        to: Option<String>,
        /// Resume an interrupted split import at part N (parts are numbered in
        /// import order). Use the same export and options as the first run.
        #[arg(long, value_name = "N")]
        start_batch: Option<usize>,
    },
}

#[derive(Args)]
struct ExportArgs {
    /// The folder Telegram Desktop created (contains messages.html or result.json).
    export_dir: PathBuf,
    /// Time zone for the timestamps in the generated chat file, e.g. +01:00.
    /// Default: this computer's time zone (Telegram reads the times as your
    /// local time). Only change this if a trial import shows shifted times.
    #[arg(long, value_name = "+HH:MM", allow_hyphen_values = true)]
    utc_offset: Option<String>,
    /// Only use messages sent on or after this date, in your local time:
    /// 2019-06-01 or "2019-06-01 18:30". Combine with --limit for a trial
    /// that covers a particular period (e.g. a summer month).
    #[arg(long, value_name = "DATE")]
    since: Option<String>,
    /// Only use the first N messages (from --since on, if given).
    #[arg(long, value_name = "N")]
    limit: Option<usize>,
    /// Split the chat into parts of at most N messages, imported newest
    /// part first. Off by default: each part imported after the first
    /// changes the dates of the parts already in the chat to that day. Only
    /// use it if Telegram refuses one big import.
    #[arg(long, value_name = "N")]
    batch_messages: Option<usize>,
    /// Split the chat into parts of at most MB megabytes of media. Off by
    /// default, for the same reason as --batch-messages.
    #[arg(long, value_name = "MB")]
    batch_media_mb: Option<u64>,
    /// Don't start replies with a quote line ("↪ Name: …") showing the
    /// message they answer. Telegram's import has no real replies.
    #[arg(long)]
    no_reply_quotes: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("error: cannot start async runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    let result = runtime.block_on(async {
        match cli.command {
            Command::Pack { export, out } => pack(&export, out),
            Command::Inspect {
                export,
                write_chat_txt,
                list_media,
            } => inspect(&export, write_chat_txt.as_deref(), list_media),
            Command::Import {
                export,
                to,
                start_batch,
            } => run_import(&export, to, start_batch).await,
        }
    });
    // A prompt interrupted by Ctrl-C leaves a thread blocked on stdin; do
    // not wait for it.
    runtime.shutdown_background();
    match result {
        Ok(code) => code,
        Err(error) => {
            eprintln!("error: {}", for_terminal(&format!("{error:#}"), 4000));
            if let Some(t_gram::Error::UnsafePath { .. }) = error.downcast_ref::<t_gram::Error>() {
                eprintln!(
                    "The export references a file in a way Telegram Desktop never does. It may have been \
                     tampered with. Nothing was uploaded."
                );
            }
            if let Some(hint) = permission_hint(&error) {
                eprintln!("{hint}");
            }
            ExitCode::FAILURE
        }
    }
}

/// Explain macOS privacy blocks ("Operation not permitted" on folders such
/// as Downloads, Desktop or Documents), which look like a bug otherwise.
fn permission_hint(error: &anyhow::Error) -> Option<&'static str> {
    let blocked = error.chain().any(|cause| {
        cause
            .downcast_ref::<io::Error>()
            .is_some_and(|e| e.raw_os_error() == Some(libc::EPERM))
    });
    (blocked && cfg!(target_os = "macos")).then_some(
        "macOS is blocking access to this folder. Allow it in System Settings → Privacy & Security \
         → Files & Folders for the app running this terminal (Terminal, iTerm, VS Code, …) and \
         restart that app, or move the export to a folder outside Downloads, Desktop and Documents.",
    )
}

struct Prepared {
    root: ExportRoot,
    chat: Chat,
    plan: ImportPlan,
    offset: FixedOffset,
}

fn prepare(args: &ExportArgs) -> Result<Prepared> {
    let offset = match &args.utc_offset {
        Some(text) => export::parse_offset(text).ok_or_else(|| {
            anyhow!(
                "invalid --utc-offset {:?}; use a value like +01:00",
                for_terminal(text, 20)
            )
        })?,
        // Telegram reads the chat file's times as the importing account's
        // local time, so write them in this computer's current time zone.
        None => Local::now().offset().fix(),
    };
    let root = ExportRoot::open(&args.export_dir)?;
    let chat = export::load(&root)?;
    let plan = whatsapp::render(
        &chat,
        &root,
        &RenderOptions {
            utc_offset: offset,
            since: args.since.as_deref().map(parse_since).transpose()?,
            limit: args.limit,
            batch: BatchLimits {
                max_messages: args.batch_messages.unwrap_or(usize::MAX),
                max_media_bytes: args
                    .batch_media_mb
                    .map_or(u64::MAX, |mb| mb.saturating_mul(1024 * 1024)),
                ..BatchLimits::default()
            },
            // Random per run: chat participants cannot predict file names.
            name_base: None,
            reply_quotes: !args.no_reply_quotes,
        },
    )?;
    Ok(Prepared {
        root,
        chat,
        plan,
        offset,
    })
}

/// Parse `--since`: `YYYY-MM-DD` or `YYYY-MM-DD HH:MM` (also with `T`), in
/// this computer's time zone.
fn parse_since(text: &str) -> Result<chrono::DateTime<Utc>> {
    use chrono::{NaiveDate, NaiveDateTime, TimeZone};
    let text = text.trim();
    let naive = NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M")
        .or_else(|_| NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M"))
        .ok()
        .or_else(|| {
            NaiveDate::parse_from_str(text, "%Y-%m-%d")
                .ok()
                .and_then(|d| d.and_hms_opt(0, 0, 0))
        })
        .ok_or_else(|| {
            anyhow!(
                "invalid --since {:?}; use a date like 2019-06-01 or \"2019-06-01 18:30\"",
                for_terminal(text, 40)
            )
        })?;
    Local
        .from_local_datetime(&naive)
        .earliest()
        .or_else(|| {
            Local
                .from_local_datetime(&(naive + chrono::Duration::hours(1)))
                .earliest()
        })
        .map(|t| t.with_timezone(&Utc))
        .ok_or_else(|| {
            anyhow!(
                "--since {:?} is not a valid local time",
                for_terminal(text, 40)
            )
        })
}

fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS.get(unit).unwrap_or(&"?"))
}

fn describe_batch(batch: &Batch) -> String {
    let range = match (batch.first, batch.last) {
        (Some(first), Some(last)) => format!(
            "{} → {}",
            first.format("%Y-%m-%d %H:%M"),
            last.format("%Y-%m-%d %H:%M UTC")
        ),
        _ => String::new(),
    };
    format!(
        "part {}: {} messages, {} media ({}), {}",
        batch.number,
        batch.message_count,
        batch.media.len(),
        human_bytes(batch.media_bytes()),
        range
    )
}

fn print_summary(prepared: &Prepared) {
    let Prepared {
        chat, plan, offset, ..
    } = prepared;
    let format = match chat.format {
        ExportFormat::Html => "HTML",
        ExportFormat::Json => "JSON",
    };
    let title = chat
        .title
        .as_deref()
        .map_or_else(|| "(untitled)".to_string(), |t| for_terminal(t, 80));
    println!("Export:      \"{title}\" ({format} export)");
    println!(
        "Messages:    {} to import ({} in export, {} service entries skipped)",
        plan.message_count,
        chat.messages.len(),
        chat.skipped_service
    );
    if let (Some(first), Some(last)) = (plan.first, plan.last) {
        println!(
            "Period:      {} → {} (times written as UTC{}, your time zone)",
            first.format("%Y-%m-%d %H:%M UTC"),
            last.format("%Y-%m-%d %H:%M UTC"),
            offset
        );
    }
    let senders: Vec<String> = plan
        .senders
        .iter()
        .take(10)
        .map(|(name, count)| format!("{} ({count})", for_terminal(name, 48)))
        .collect();
    let more = plan.senders.len().saturating_sub(10);
    println!(
        "Senders:     {}{}",
        senders.join(", "),
        if more > 0 {
            format!(" and {more} more")
        } else {
            String::new()
        }
    );
    let mut kinds: BTreeMap<&str, usize> = BTreeMap::new();
    for media in plan.media() {
        *kinds.entry(media.kind.label()).or_insert(0) += 1;
    }
    let kinds: Vec<String> = kinds
        .iter()
        .map(|(k, n)| format!("{n} {k}{}", if *n == 1 { "" } else { "s" }))
        .collect();
    println!(
        "Media:       {} files, {}{}",
        plan.media_count(),
        human_bytes(plan.media_bytes()),
        if kinds.is_empty() {
            String::new()
        } else {
            format!(" ({})", kinds.join(", "))
        }
    );
    if plan.missing_media > 0 {
        println!(
            "Missing:     {} attachment(s) not in the export (a short note is imported instead)",
            plan.missing_media
        );
    }
    if plan.oversized_media > 0 {
        println!(
            "Too large:   {} file(s) over Telegram's 2000 MB per-file upload limit (a short note \
             is imported instead)",
            plan.oversized_media
        );
    }
    if plan.batches.len() == 1 {
        println!("Parts:       1 (imported in one go)");
    } else {
        println!(
            "Parts:       {} (imported one after another, part 1 = newest messages first)",
            plan.batches.len()
        );
        let shown: Vec<&Batch> = if plan.batches.len() <= 12 {
            plan.batches.iter().collect()
        } else {
            let head = plan.batches.iter().take(5);
            let tail = plan.batches.iter().skip(plan.batches.len() - 5);
            head.chain(tail).collect()
        };
        let mut previous = 0;
        for batch in shown {
            if batch.number > previous + 1 {
                println!("  …");
            }
            println!("  {}", describe_batch(batch));
            previous = batch.number;
        }
    }
    if !chat.warnings.is_empty() {
        println!("Warnings:    {}", chat.warnings.len());
        for warning in chat.warnings.iter().take(10) {
            println!("  - {}", for_terminal(warning, 200));
        }
        if chat.warnings.len() > 10 {
            println!("  - …");
        }
    }
    let warnings = plan_warnings(plan, 1);
    if !warnings.is_empty() {
        println!();
        print!("{}", notice::render("Check before importing", &warnings));
    }
}

/// How a planned media file will appear in Telegram.
fn describe_media(media: &PlannedMedia) -> String {
    let preferred = import::MediaSpec::preferred(media);
    let mut parts: Vec<String> = Vec::new();
    let shown_as = match (&preferred, media.kind) {
        (import::MediaSpec::Photo, _) => "photo",
        (_, MediaKind::Voice) => "voice message",
        (_, MediaKind::RoundVideo) => "round video message",
        (_, MediaKind::Video) => "video",
        (_, MediaKind::Animation) => "GIF",
        (_, MediaKind::Sticker) => "sticker",
        (_, MediaKind::Audio) => "music",
        (_, MediaKind::Photo) => "image file",
        (_, MediaKind::File) => "file",
    };
    parts.push(shown_as.to_string());
    if let (Some(w), Some(h)) = (media.meta.width, media.meta.height) {
        parts.push(format!("{w}×{h}"));
    }
    if let Some(d) = media.meta.duration.filter(|d| *d > 0.0) {
        let secs = d.round() as u64;
        parts.push(format!("{}:{:02}", secs / 60, secs % 60));
    }
    if matches!(media.kind, MediaKind::File | MediaKind::Audio)
        && let Some(name) = &media.meta.file_name
    {
        parts.push(format!("\"{}\"", for_terminal(name, 60)));
    }
    if media.thumbnail.is_some() {
        parts.push("with preview".to_string());
    }
    parts.push(human_bytes(media.file.size));
    parts.join(", ")
}

fn inspect(args: &ExportArgs, write_chat_txt: Option<&Path>, list_media: bool) -> Result<ExitCode> {
    let prepared = prepare(args)?;
    print_summary(&prepared);
    if list_media {
        println!("\nMedia files:");
        for batch in &prepared.plan.batches {
            for media in &batch.media {
                println!(
                    "  [part {}] {} → {}",
                    batch.number,
                    for_terminal(&media.file.rel_path, 80),
                    describe_media(media)
                );
            }
        }
    }
    if let Some(path) = write_chat_txt {
        write_private_new_file(path, prepared.plan.chat_txt().as_bytes())?;
        println!(
            "\nWrote the generated chat file to {} (all parts, readable only by you). It \
             contains your messages: delete it when you are done.",
            path.display()
        );
    }
    println!("\nNothing was sent anywhere. Use `t-gram import` to import.");
    Ok(ExitCode::SUCCESS)
}

/// Create `path` exclusively (fails if it exists, including as a symlink),
/// with owner-only permissions.
fn write_private_new_file(path: &Path, contents: &[u8]) -> Result<()> {
    let mut file = create_private_new_file(path)?;
    file.write_all(contents).context("cannot write file")?;
    file.sync_all().context("cannot write file")?;
    Ok(())
}

/// Create `path` exclusively (fails if it exists, including as a symlink),
/// readable only by you.
fn create_private_new_file(path: &Path) -> Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    options
        .open(path)
        .with_context(|| format!("cannot create {} (it must not exist yet)", path.display()))
}

// ---------------------------------------------------------------------------
// Pack

/// Zip file names: `<base>.zip`, or `<base> (part i of n).zip`.
fn pack_paths(out: Option<&Path>, root: &ExportRoot, parts: usize) -> Result<Vec<PathBuf>> {
    let base = match out {
        Some(path) => path.to_path_buf(),
        None => {
            let name = root
                .path()
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "chat".to_string());
            root.path()
                .parent()
                .unwrap_or(root.path())
                .join(format!("{name}.zip"))
        }
    };
    if parts <= 1 {
        return Ok(vec![base]);
    }
    let stem = base.with_extension("");
    Ok((1..=parts)
        .map(|i| PathBuf::from(format!("{} (part {i} of {parts}).zip", stem.display())))
        .collect())
}

fn pack(args: &ExportArgs, out: Option<PathBuf>) -> Result<ExitCode> {
    let prepared = prepare(args)?;
    print_summary(&prepared);
    let Prepared { root, plan, .. } = &prepared;
    let paths = pack_paths(out.as_deref(), root, plan.batches.len())?;
    if let Some(existing) = paths.iter().find(|p| p.symlink_metadata().is_ok()) {
        bail!(
            "{} already exists; choose another name with --out",
            existing.display()
        );
    }

    println!();
    let mut largest: u64 = 0;
    for (batch, path) in plan.batches.iter().zip(&paths) {
        let file = create_private_new_file(path)?;
        let written = t_gram::pack::write_zip(std::io::BufWriter::new(file), batch, root)
            .map_err(anyhow::Error::from)
            .and_then(|writer| {
                writer
                    .into_inner()
                    .map_err(|e| anyhow!("cannot write {}: {}", path.display(), e.error()))
            })
            .and_then(|file| file.sync_all().map_err(anyhow::Error::from));
        if let Err(error) = written {
            let _ = std::fs::remove_file(path);
            return Err(error.context(format!("cannot write {}", path.display())));
        }
        let size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        println!("Wrote {} ({})", path.display(), human_bytes(size));
        largest = largest.max(size);
    }

    println!("\nTo import it, on your phone:");
    let steps = [
        "Get the zip onto your phone: send it to yourself in Telegram's Saved Messages and \
         save it to your phone from there (up to 2 GB, 4 GB with Premium; delete it from \
         Saved Messages afterwards), or copy it over a USB cable. Avoid other cloud services: \
         the zip holds your private messages.",
        "Open it in the Files app, tap Share, and choose Telegram.",
        "Telegram recognises the chat history and asks which chat to import it into.",
    ];
    for (number, step) in steps.iter().enumerate() {
        for line in notice::wrap(step, notice::WIDTH, &format!("  {}. ", number + 1), "     ") {
            println!("{line}");
        }
    }
    println!();

    let mut warnings = Vec::new();
    if largest > t_gram::limits::MAX_MEDIA_BYTES {
        warnings.push(
            Warning::new("Too large to send through Saved Messages")
                .lead(format!(
                    "The zip is {}, more than Telegram's 2 GB upload limit (4 GB with Premium).",
                    human_bytes(largest)
                ))
                .tail("Copy it to your phone over a USB cable instead."),
        );
    }
    warnings.extend([
        Warning::new("Use an empty chat or a new group if you can").lead(
            "In a chat that already has messages, Telegram modifies the messages dated later \
             than the imported content: their replies lose the quoted message, read checkmarks \
             reset, and on repeated imports their dates change.",
        ),
        Warning::new("Try a small zip first").lead(
            "For example with --limit 20 into a new group. In a private chat, include messages \
             from both people so Telegram puts them on the right sides.",
        ),
        Warning::new("Telegram's app decides how media is shown").lead(
            "Photos, videos, voice messages and files import as usual. Round videos, GIFs and \
             stickers may arrive as ordinary videos or images; `t-gram import` keeps them exact.",
        ),
    ]);
    if paths.len() > 1 {
        warnings.push(
            Warning::new(format!(
                "Share the {} parts in order: part 1 first",
                paths.len()
            ))
            .lead(
                "Part 1 holds the newest messages: Telegram places each import before the \
                 messages already in the chat. Wait until each part has finished importing \
                 before sharing the next.",
            ),
        );
    }
    warnings.push(Warning::new("The zip contains your private messages").lead(
        "Share it only to Telegram's import (not as a message in a chat), and delete it \
             when you are done.",
    ));
    print!("{}", notice::render("Before you share it", &warnings));
    Ok(ExitCode::SUCCESS)
}

// ---------------------------------------------------------------------------
// Terminal input

fn read_line_blocking(prompt: &str) -> io::Result<String> {
    let mut stdout = io::stdout();
    stdout.write_all(prompt.as_bytes())?;
    stdout.flush()?;
    let mut line = String::new();
    let read = io::stdin().lock().take(4096).read_line(&mut line)?;
    if read == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "input was closed",
        ));
    }
    Ok(line.trim_end_matches(['\r', '\n']).to_string())
}

/// Read a line without blocking the async runtime (so Ctrl-C is noticed).
async fn ask(prompt: &str) -> Result<String> {
    let prompt = prompt.to_string();
    tokio::task::spawn_blocking(move || read_line_blocking(&prompt))
        .await
        .context("input task failed")?
        .context("cannot read input")
}

struct TerminalPrompter;

impl Prompter for TerminalPrompter {
    fn line(&mut self, prompt: &str) -> io::Result<String> {
        read_line_blocking(prompt)
    }

    fn secret(&mut self, prompt: &str) -> io::Result<Zeroizing<String>> {
        rpassword::prompt_password(prompt).map(Zeroizing::new)
    }

    fn info(&mut self, message: &str) {
        println!("{message}");
    }
}

fn credentials() -> Result<(i32, Zeroizing<String>)> {
    println!(
        "You need your own API ID and API hash from https://my.telegram.org → \"API development tools\"."
    );
    let api_id = match std::env::var("TG_API_ID") {
        Ok(value) => value,
        Err(_) => read_line_blocking("API ID: ")?,
    };
    let api_id: i32 = api_id
        .trim()
        .parse()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| anyhow!("the API ID must be a positive number"))?;
    let api_hash = match std::env::var("TG_API_HASH") {
        Ok(value) => Zeroizing::new(value),
        Err(_) => rpassword::prompt_password("API hash (input hidden): ").map(Zeroizing::new)?,
    };
    let api_hash = Zeroizing::new(api_hash.trim().to_string());
    if api_hash.len() != 32 || !api_hash.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!("the API hash must be 32 hexadecimal characters");
    }
    Ok((api_id, api_hash))
}

// ---------------------------------------------------------------------------
// Import

/// How far an import run got, for resume instructions.
#[derive(Clone, Copy, Default)]
struct RunStatus {
    /// Batch currently being imported (1-based).
    batch: Option<usize>,
    /// Whether Telegram was already asked to start that batch.
    starting: bool,
}

/// Tell the user how to continue after an interrupted or failed run.
fn print_resume_hint(status: RunStatus, total: usize, start_uncertain: bool) {
    let Some(batch) = status.batch else {
        eprintln!("Nothing was imported.");
        return;
    };
    let done = if batch > 1 {
        format!("Parts 1 to {} are imported. ", batch - 1)
    } else {
        String::new()
    };
    if start_uncertain {
        let next = if batch < total {
            format!(
                "continue with the same command plus --start-batch {}",
                batch + 1
            )
        } else {
            "the import is complete".to_string()
        };
        eprintln!(
            "{done}The connection ended while part {batch} of {total} was being started, so it may \
             or may not have been imported. Check the chat for its messages: if they are there, \
             {next}; otherwise run the same command plus --start-batch {batch}."
        );
    } else if batch == 1 {
        eprintln!("Nothing was imported. Run the same command again to start over.");
    } else {
        eprintln!(
            "{done}Part {batch} of {total} was not imported (nothing from it is visible). \
             Continue with the same command plus --start-batch {batch}."
        );
    }
}

/// Resolves on Ctrl-C, SIGTERM or SIGHUP (terminal closed), so the session
/// can be logged out before exiting.
async fn shutdown_signal() {
    async fn ctrl_c() {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        async fn wait(kind: SignalKind) {
            match signal(kind) {
                Ok(mut stream) => {
                    stream.recv().await;
                }
                Err(_) => std::future::pending::<()>().await,
            }
        }
        tokio::select! {
            () = ctrl_c() => {}
            () = wait(SignalKind::terminate()) => {}
            () = wait(SignalKind::hangup()) => {}
        }
    }
    #[cfg(not(unix))]
    ctrl_c().await;
}

async fn run_import(
    args: &ExportArgs,
    to: Option<String>,
    start_batch: Option<usize>,
) -> Result<ExitCode> {
    let username = match to {
        Some(to) => Some(
            telegram::normalize_username(&to)
                .ok_or_else(|| anyhow!("--to must be a public username like @someone"))?,
        ),
        None => None,
    };

    let prepared = prepare(args)?;
    let total = prepared.plan.batches.len();
    let start = start_batch.unwrap_or(1);
    if start == 0 || start > total {
        bail!("--start-batch must be between 1 and {total} for this export and these options");
    }
    print_summary(&prepared);
    if start > 1 {
        println!(
            "Resuming:    at part {start} of {total}; parts 1 to {} are assumed to be imported \
             already.",
            start - 1
        );
    }
    println!();

    let (api_id, api_hash) = credentials()?;
    println!("Connecting to Telegram…");
    let connection = Connection::connect(api_id);
    let login = telegram::log_in(&connection, &api_hash, &mut TerminalPrompter).await;
    drop(api_hash);
    if let Err(error) = login {
        let _ = connection.log_out().await;
        return Err(error).context("login failed");
    }
    println!(
        "Logged in. This session exists only in memory and will be logged out when the tool exits.\n"
    );

    // From here on we hold an authorization: always log out, including on
    // errors and Ctrl-C.
    let status = Cell::new(RunStatus::default());
    let session = AssertUnwindSafe(import_session(
        &connection,
        &prepared,
        username,
        start,
        &status,
    ))
    .catch_unwind();
    let outcome = tokio::select! {
        result = session => Some(result.unwrap_or_else(|_| {
            Err(anyhow!("internal error (a library panicked); stopping safely"))
        })),
        () = shutdown_signal() => None,
    };
    match connection.log_out().await {
        Ok(()) => println!("Logged out: the temporary session was destroyed."),
        Err(error) => eprintln!(
            "warning: could not log out ({}). Terminate the session \"t-gram history importer\" in \
             Telegram under Settings → Devices.",
            for_terminal(&error.to_string(), 300)
        ),
    }
    match outcome {
        Some(Ok(code)) => Ok(code),
        Some(Err(error)) => {
            let uncertain = matches!(
                error.downcast_ref::<import::ImportError>(),
                Some(import::ImportError::StartUncertain { .. })
            );
            print_resume_hint(status.get(), total, uncertain);
            Err(error)
        }
        None => {
            eprintln!("Interrupted.");
            let status = status.get();
            print_resume_hint(status, total, status.starting);
            Ok(ExitCode::from(130))
        }
    }
}

fn describe_target(target: &Target) -> String {
    let name = for_terminal(&target.name, 64);
    let username = target
        .username
        .as_deref()
        .map(|u| format!(" (@{})", for_terminal(u, 32)))
        .unwrap_or_default();
    let kind = match target.kind {
        TargetKind::PrivateChat {
            mutual_contact: true,
        } => "private chat",
        TargetKind::PrivateChat {
            mutual_contact: false,
        } => "private chat, NOT a mutual contact (Telegram will refuse)",
        TargetKind::Supergroup => "group",
    };
    let phone = target
        .phone
        .as_deref()
        .map(|p| format!(", +{}", for_terminal(p.trim_start_matches('+'), 20)))
        .unwrap_or_default();
    format!("{name}{username} — {kind} (id {}{phone})", target.id)
}

async fn choose_target(
    connection: &Connection,
    username: Option<String>,
) -> Result<Option<Target>> {
    if let Some(username) = username {
        return telegram::resolve_username(connection, &username)
            .await?
            .map(Some)
            .ok_or_else(|| anyhow!("@{username} is not a person or group you can import into"));
    }
    println!("Loading your chats…");
    let list = telegram::list_targets(connection).await?;
    if list.targets.is_empty() {
        bail!(
            "no chat you can import into was found (private chats, or groups where you can change group info)"
        );
    }
    if list.skipped_basic_groups > 0 {
        println!(
            "({} basic group(s) hidden: Telegram only imports into supergroups.)",
            list.skipped_basic_groups
        );
    }
    loop {
        let query = ask(
            "Search your chats for the destination (part of the name; Enter = all; q = quit): ",
        )
        .await?;
        let query = query.trim().to_lowercase();
        if query == "q" {
            return Ok(None);
        }
        let needle = query.trim_start_matches('@');
        let matches: Vec<&Target> = list
            .targets
            .iter()
            .filter(|t| {
                needle.is_empty()
                    || t.name.to_lowercase().contains(needle)
                    || t.username
                        .as_deref()
                        .is_some_and(|u| u.to_lowercase().contains(needle))
            })
            .take(30)
            .collect();
        if matches.is_empty() {
            println!("No matching chats.");
            continue;
        }
        for (index, target) in matches.iter().enumerate() {
            println!("  [{}] {}", index + 1, describe_target(target));
        }
        let pick = ask(
            "Type the number in [brackets] to choose that chat, or press Enter to search again: ",
        )
        .await?;
        if let Some(target) = pick
            .trim()
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .and_then(|i| matches.get(i))
        {
            return Ok(Some((*target).clone()));
        }
    }
}

/// Whether two names share a whole word (case-insensitive, ignoring
/// punctuation and invisible characters).
fn names_look_related(export_title: &str, target_name: &str) -> bool {
    fn words(s: &str) -> Vec<String> {
        for_terminal(s, 256)
            .to_lowercase()
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.chars().count() >= 2)
            .map(str::to_string)
            .collect()
    }
    let target = words(target_name);
    words(export_title).iter().any(|w| target.contains(w))
}

/// Folders Telegram Desktop puts media into.
const EXPORT_MEDIA_FOLDERS: &[&str] = &[
    "photos",
    "files",
    "video_files",
    "voice_messages",
    "round_video_messages",
    "stickers",
    "animations",
    "audio_files",
    "music",
    "contacts",
];

/// Media references outside Telegram's usual folders. Not dangerous in
/// itself (everything stays confined to the export folder), but worth a
/// look: a tampered export could point at unrelated files that happen to be
/// in the same folder.
fn unusual_media(plan: &ImportPlan) -> Vec<String> {
    plan.media()
        .filter(|m| {
            let mut parts = m.file.rel_path.split('/');
            let first = parts.next().unwrap_or("");
            parts.next().is_none() || !EXPORT_MEDIA_FOLDERS.contains(&first)
        })
        .map(|m| m.file.rel_path.clone())
        .collect()
}

/// Warnings that follow from the export alone (shown by `inspect` and
/// before importing).
fn plan_warnings(plan: &ImportPlan, start: usize) -> Vec<Warning> {
    let mut warnings = Vec::new();
    let parts = plan.batches.len().saturating_sub(start - 1);
    if parts > 1 {
        warnings.push(
            Warning::new(format!("This chat is split into {parts} separate imports"))
                .lead(
                    "Telegram places each import before the messages already in the chat, so \
                     t-gram imports part 1 (the newest messages) first. But each part imported \
                     after the first changes the dates of the parts already in the chat to that \
                     day, as seen in a test.",
                )
                .tail(
                    "Only split if Telegram refuses one big import: leave out --batch-messages \
                     and --batch-media-mb to import in one go.",
                ),
        );
    }
    let unusual = unusual_media(plan);
    if !unusual.is_empty() {
        let mut warning = Warning::new(format!(
            "{} media file(s) are outside Telegram's usual media folders",
            unusual.len()
        ))
        .lead("Make sure they belong to this chat:");
        for path in unusual.iter().take(5) {
            warning = warning.point(for_terminal(path, 60));
        }
        if unusual.len() > 5 {
            warning = warning.point(format!("… and {} more", unusual.len() - 5));
        }
        warnings.push(warning.tail("`t-gram inspect --list-media` shows every file."));
    }
    warnings
}

/// What Telegram was seen to do to existing messages when importing into a
/// chat that already has some.
fn rewrite_points(warning: Warning) -> Warning {
    warning
        .point("their replies lose the quoted message")
        .point("their read checkmarks reset from ✓✓ to ✓")
        .point("on repeated imports, their dates change to the day of the import")
        .tail(
            "This was seen on every device and cannot be undone. Importing into an empty chat \
             or a new group avoids it.",
        )
}

/// Warnings about what the destination chat already contains.
fn destination_warnings(existing: Option<ExistingHistory>, start: usize) -> Vec<Warning> {
    let warning = match existing {
        Some(ExistingHistory::Empty) => return Vec::new(),
        _ if start > 1 => Warning::new(format!(
            "Resuming at part {start}: this chat already has the earlier parts"
        ))
        .lead(
            "In a test, a second import into the same chat got today's date instead of the \
             original dates.",
        ),
        Some(ExistingHistory::Newer { overlapping: true }) => rewrite_points(
            Warning::new("This chat already has messages from the same period as the export").lead(
                "That is probably the original conversation, so those messages would appear \
                 twice. Telegram also rewrites the existing messages that come after the \
                 imported ones:",
            ),
        ),
        Some(ExistingHistory::Newer { overlapping: false }) => rewrite_points(
            Warning::new("This chat already has newer messages")
                .lead("Telegram rewrites the existing messages that come after the imported ones:"),
        ),
        Some(ExistingHistory::OnlyOlder) => Warning::new("This chat already has older messages")
            .lead(
                "They are older than everything being imported. But in a test, a second import \
                 into the same chat got today's date instead of the original dates.",
            )
            .tail("Importing into an empty chat or a new group avoids this."),
        None => rewrite_points(
            Warning::new("Could not check whether this chat is empty").lead(
                "If it has messages, Telegram rewrites the ones that come after the imported \
                 messages:",
            ),
        ),
    };
    vec![warning]
}

async fn import_session(
    connection: &Connection,
    prepared: &Prepared,
    username: Option<String>,
    start: usize,
    status: &Cell<RunStatus>,
) -> Result<ExitCode> {
    let Prepared {
        root, chat, plan, ..
    } = prepared;
    let batches: Vec<&Batch> = plan.batches.iter().skip(start - 1).collect();
    let Some(first_batch) = batches.first() else {
        bail!("nothing to import");
    };
    let total = plan.batches.len();
    let api = TelegramImportApi::new(connection);

    let Some(target) = choose_target(connection, username).await? else {
        println!("Cancelled; nothing was imported.");
        return Ok(ExitCode::SUCCESS);
    };
    let confirm_text = api
        .check_peer(&target.peer)
        .await
        .context("Telegram does not allow importing into this chat")?;

    let title = chat.title.as_deref().unwrap_or("(untitled)");
    let messages: usize = batches.iter().map(|b| b.message_count).sum();
    let media: usize = batches.iter().map(|b| b.media.len()).sum();
    let media_bytes: u64 = batches.iter().map(|b| b.media_bytes()).sum();
    println!("\nReady to import");
    println!(
        "  From:  \"{}\" · {messages} messages · {media} media files ({})",
        for_terminal(title, 48),
        human_bytes(media_bytes)
    );
    println!("  Into:  {}", describe_target(&target));
    for line in notice::wrap(
        &for_terminal(&confirm_text, 1000),
        notice::WIDTH,
        "  Telegram says: ",
        "                 ",
    ) {
        println!("{line}");
    }

    let period = (
        batches.first().and_then(|b| b.first),
        batches.last().and_then(|b| b.last),
    );
    let existing = match period {
        (Some(first), Some(last)) => telegram::existing_history(
            connection,
            &target.peer,
            first.timestamp(),
            last.timestamp(),
        )
        .await
        .ok(),
        _ => None,
    };
    let mut warnings = destination_warnings(existing, start);
    if !names_look_related(title, &target.name) {
        warnings.push(
            Warning::new("The names don't match")
                .lead(format!(
                    "The export is called \"{}\", the destination \"{}\".",
                    for_terminal(title, 48),
                    for_terminal(&target.name, 48)
                ))
                .tail("Make sure this is the right chat."),
        );
    }
    if matches!(target.kind, TargetKind::PrivateChat { .. }) && plan.senders.len() < 2 {
        warnings.push(
            Warning::new("All messages being imported are from one person")
                .lead(
                    "Telegram works out which side each message belongs on from the sender \
                     names. With only one name, a test import put the user's own message on the \
                     other person's side.",
                )
                .tail("Include messages from both of you (for a trial, raise --limit)."),
        );
    }
    warnings.extend(plan_warnings(plan, start));

    println!();
    let confirm_word = if warnings.is_empty() {
        "IMPORT"
    } else {
        print!(
            "{}",
            notice::render("Please read before importing", &warnings)
        );
        println!();
        "IMPORT ANYWAY"
    };
    for line in notice::wrap(
        "The imported messages will be visible to everyone in that chat. An import cannot be \
         undone automatically (the messages can be deleted afterwards).",
        notice::WIDTH,
        "",
        "",
    ) {
        println!("{line}");
    }
    let answer = ask(&format!(
        "Type {confirm_word} to start (anything else cancels): "
    ))
    .await?;
    if answer.trim() != confirm_word {
        println!("Cancelled; nothing was imported.");
        return Ok(ExitCode::SUCCESS);
    }

    // Only now, after confirmation, does any message text go to Telegram:
    // first the format check on the opening lines.
    println!("Checking the generated chat file with Telegram…");
    let parsed = api
        .check_history_import(&first_batch.head())
        .await
        .context("Telegram rejected the chat file; nothing was imported")?;
    if parsed.group && matches!(target.kind, TargetKind::PrivateChat { .. }) {
        println!(
            "Note: Telegram reads the export as a group chat; importing into the private chat anyway."
        );
    }

    let options = import::RunOptions::default();
    for batch in batches {
        let number = batch.number;
        status.set(RunStatus {
            batch: Some(number),
            starting: false,
        });
        let prefix = if total > 1 {
            format!("[part {number}/{total}] ")
        } else {
            String::new()
        };
        if total > 1 {
            println!("\n{}", describe_batch(batch));
        }
        import::run(
            &api,
            &target.peer,
            batch,
            root,
            &options,
            |progress| match progress {
                Progress::ChatFile { bytes } => {
                    println!("{prefix}Uploading the chat file ({})…", human_bytes(bytes));
                }
                Progress::Waiting { seconds } => println!(
                    "{prefix}Telegram is still processing an earlier import into this chat (or is \
                     rate-limiting); waiting {} min {} s, then continuing automatically…",
                    seconds / 60,
                    seconds % 60
                ),
                Progress::Initialized => println!("{prefix}Import created on Telegram."),
                Progress::Media {
                    index,
                    total,
                    bytes,
                } => println!(
                    "{prefix}Uploading media {index}/{total} ({})…",
                    human_bytes(bytes)
                ),
                Progress::MediaFallback { index } => println!(
                    "{prefix}  media {index}: Telegram rejected the preferred format; sent as a \
                     plain file instead."
                ),
                Progress::Starting => {
                    status.set(RunStatus {
                        batch: Some(number),
                        starting: true,
                    });
                    println!("{prefix}Starting the import…");
                }
                Progress::Retrying {
                    attempt,
                    of,
                    reason,
                } => {
                    status.set(RunStatus {
                        batch: Some(number),
                        starting: false,
                    });
                    println!(
                        "{prefix}Temporary problem ({}). Nothing from this part is visible yet; \
                         trying the part again (attempt {attempt} of {of}) shortly…",
                        for_terminal(&reason, 300)
                    );
                }
            },
        )
        .await?;
        println!("{prefix}Handed to Telegram.");
    }

    println!(
        "\nDone. Telegram processes imports in the background; the messages will appear in the \
         chat shortly."
    );
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_print_once_with_a_hint_for_macos_privacy_blocks() {
        let error = anyhow::Error::new(t_gram::Error::Io {
            context: "cannot list export directory".to_string(),
            source: io::Error::from_raw_os_error(libc::EPERM),
        });
        let text = format!("{error:#}");
        assert_eq!(text.matches("not permitted").count(), 1, "{text}");
        assert!(text.starts_with("cannot list export directory: "));
        assert_eq!(permission_hint(&error).is_some(), cfg!(target_os = "macos"));
        let other = anyhow::Error::new(io::Error::from_raw_os_error(libc::ENOENT));
        assert!(permission_hint(&other).is_none());
    }

    #[test]
    fn destination_warnings_render_within_width() {
        use unicode_width::UnicodeWidthStr;
        for existing in [
            None,
            Some(ExistingHistory::OnlyOlder),
            Some(ExistingHistory::Newer { overlapping: false }),
            Some(ExistingHistory::Newer { overlapping: true }),
        ] {
            let block = notice::render(
                "Please read before importing",
                &destination_warnings(existing, 1),
            );
            assert!(block.lines().all(|l| l.width() <= notice::WIDTH), "{block}");
        }
        assert!(destination_warnings(Some(ExistingHistory::Empty), 1).is_empty());
        if std::env::var_os("SHOW_WARNINGS").is_some() {
            let mut all =
                destination_warnings(Some(ExistingHistory::Newer { overlapping: true }), 1);
            all.push(
                Warning::new("All messages being imported are from one person")
                    .lead("Telegram works out which side each message belongs on from the sender names. With only one name, a test import put the user's own message on the other person's side.")
                    .tail("Include messages from both of you (for a trial, raise --limit)."),
            );
            println!("{}", notice::render("Please read before importing", &all));
        }
    }

    #[test]
    fn since_dates() {
        let day = parse_since("2019-06-01").unwrap();
        let minute = parse_since("2019-06-01 18:30").unwrap();
        assert_eq!(parse_since("2019-06-01T18:30").unwrap(), minute);
        assert_eq!((minute - day).num_minutes(), 18 * 60 + 30);
        assert_eq!(
            day.with_timezone(&Local)
                .format("%Y-%m-%d %H:%M")
                .to_string(),
            "2019-06-01 00:00"
        );
        for bad in [
            "",
            "yesterday",
            "01.06.2019",
            "2019-13-01",
            "2019-06-01 25:00",
        ] {
            assert!(parse_since(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn pack_file_names() {
        let dir = tempfile::tempdir().unwrap();
        let export = dir.path().join("ChatExport_2024-11-17");
        std::fs::create_dir(&export).unwrap();
        let root = ExportRoot::open(&export).unwrap();
        let parent = root.path().parent().unwrap().to_path_buf();
        // Default: next to the export folder, named after it.
        assert_eq!(
            pack_paths(None, &root, 1).unwrap(),
            [parent.join("ChatExport_2024-11-17.zip")]
        );
        assert_eq!(
            pack_paths(Some(Path::new("/x/chat.zip")), &root, 2).unwrap(),
            [
                PathBuf::from("/x/chat (part 1 of 2).zip"),
                PathBuf::from("/x/chat (part 2 of 2).zip")
            ]
        );
    }

    #[test]
    fn byte_formatting() {
        assert_eq!(human_bytes(10), "10 B");
        assert_eq!(human_bytes(1536), "1.5 KB");
        assert_eq!(human_bytes(10 * 1024 * 1024), "10.0 MB");
    }

    #[test]
    fn related_names() {
        assert!(names_look_related("Salim Sulley Wangabi", "Salim"));
        assert!(!names_look_related("Alice Example", "Bob"));
    }

    #[test]
    fn private_file_is_exclusive() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat.txt");
        write_private_new_file(&path, b"x").unwrap();
        assert!(write_private_new_file(&path, b"y").is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            let link = dir.path().join("link.txt");
            std::os::unix::fs::symlink(dir.path().join("target.txt"), &link).unwrap();
            assert!(write_private_new_file(&link, b"z").is_err());
            assert!(!dir.path().join("target.txt").exists());
        }
    }
}
