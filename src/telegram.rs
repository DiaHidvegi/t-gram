//! Telegram connection via grammers (MTProto).
//!
//! Security properties:
//!
//! * The session (authorization key) lives **only in memory**
//!   ([`MemorySession`]); nothing is written to disk.
//! * [`Connection::log_out`] calls `auth.logOut`, which destroys the
//!   authorization key on Telegram's side. The CLI always calls it once
//!   logged in, on success, on failure and on Ctrl-C.
//! * The 2FA password is checked with SRP by grammers (it is never sent),
//!   and is held in a zeroizing buffer here.
//! * Everything received from Telegram that is shown to the user is passed
//!   through [`crate::sanitize::for_terminal`] by the caller.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use grammers_client::client::ClientConfiguration;
use grammers_client::{Client, SignInError};
use grammers_mtsender::{AutoSleep, ConnectionParams, InvocationError, SenderPool};
use grammers_session::storages::MemorySession;
use grammers_tl_types as tl;
use tokio::io::AsyncRead;
use tokio::task::JoinHandle;
use zeroize::Zeroizing;

use crate::import::{ApiError, DocAttr, ImportApi, MediaSpec, ParsedHead};

/// Convert a grammers error into an [`ApiError`].
pub fn api_error(error: InvocationError) -> ApiError {
    match error {
        InvocationError::Rpc(rpc) => ApiError::Rpc {
            code: rpc.code,
            name: rpc.name,
            value: rpc.value,
        },
        other => ApiError::Network(other.to_string()),
    }
}

/// Run a grammers future on its own task so that a panic inside the library
/// becomes an error instead of tearing down the program.
async fn guarded<T: Send + 'static>(
    future: impl Future<Output = T> + Send + 'static,
) -> Result<T, ApiError> {
    tokio::spawn(future).await.map_err(|_| {
        ApiError::Network("the Telegram client library failed unexpectedly".to_string())
    })
}

/// A live, in-memory-only connection to Telegram.
pub struct Connection {
    client: Client,
    runner: JoinHandle<()>,
}

impl Connection {
    /// Connect using your own API id from <https://my.telegram.org>.
    pub fn connect(api_id: i32) -> Self {
        let session = Arc::new(MemorySession::default());
        let params = ConnectionParams {
            device_model: "t-gram history importer".to_string(),
            system_version: std::env::consts::OS.to_string(),
            app_version: env!("CARGO_PKG_VERSION").to_string(),
            retry_policy: Box::new(AutoSleep {
                tries: NonZeroU32::MIN.saturating_add(4),
                threshold: Duration::from_secs(15 * 60),
                io_errors_as_flood_of: Some(Duration::from_secs(3)),
            }),
            ..ConnectionParams::default()
        };
        let pool = SenderPool::with_configuration(session, api_id, params);
        let client = Client::with_configuration(
            pool.handle,
            ClientConfiguration {
                auto_cache_peers: true,
            },
        );
        // Updates are not needed; dropping the receiver makes the pool
        // discard them.
        drop(pool.updates);
        let runner = tokio::spawn(pool.runner.run());
        Self { client, runner }
    }

    /// The underlying client.
    pub fn client(&self) -> &Client {
        &self.client
    }

    /// Destroy the authorization on Telegram's side (`auth.logOut`) and
    /// close the connection. Safe to call when not logged in.
    pub async fn log_out(self) -> Result<(), ApiError> {
        let client = self.client.clone();
        let result = tokio::time::timeout(
            Duration::from_secs(30),
            guarded(async move { client.sign_out().await }),
        )
        .await;
        self.client.disconnect();
        let _ = tokio::time::timeout(Duration::from_secs(5), self.runner).await;
        match result {
            Ok(Ok(Ok(_))) => Ok(()),
            // Not logged in in the first place.
            Ok(Ok(Err(InvocationError::Rpc(rpc)))) if rpc.code == 401 => Ok(()),
            Ok(Ok(Err(e))) => Err(api_error(e)),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(ApiError::Network("timed out while logging out".to_string())),
        }
    }
}

/// Interactive input needed to log in.
pub trait Prompter {
    /// Ask for a line of visible input.
    fn line(&mut self, prompt: &str) -> std::io::Result<String>;
    /// Ask for hidden input (password).
    fn secret(&mut self, prompt: &str) -> std::io::Result<Zeroizing<String>>;
    /// Show a message.
    fn info(&mut self, message: &str);
}

/// Login failures.
#[derive(Debug, thiserror::Error)]
pub enum LoginError {
    /// Telegram refused.
    #[error(transparent)]
    Api(#[from] ApiError),
    /// Reading input failed.
    #[error("input error: {0}")]
    Io(#[from] std::io::Error),
    /// Login could not be completed.
    #[error("{0}")]
    Failed(String),
}

/// Normalise a phone number to `+` and digits.
pub fn normalize_phone(input: &str) -> Option<String> {
    let trimmed = input.trim();
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_digit() || " +-().".contains(c))
    {
        return None;
    }
    let digits: String = trimmed.chars().filter(char::is_ascii_digit).collect();
    if !(7..=16).contains(&digits.len()) {
        return None;
    }
    Some(format!("+{digits}"))
}

/// Log in with phone number, login code and (if enabled) the 2FA password.
pub async fn log_in(
    connection: &Connection,
    api_hash: &str,
    prompter: &mut dyn Prompter,
) -> Result<(), LoginError> {
    let client = connection.client().clone();

    let phone = loop {
        let input = prompter.line(
            "Phone number of your Telegram account (international format, e.g. +36 30 123 4567): ",
        )?;
        match normalize_phone(&input) {
            Some(phone) => break phone,
            None => prompter.info("That does not look like a phone number; try again."),
        }
    };

    let token = {
        let client = client.clone();
        let phone = phone.clone();
        let hash = Zeroizing::new(api_hash.to_string());
        guarded(async move { client.request_login_code(&phone, &hash).await })
            .await?
            .map_err(api_error)?
    };
    let token = Arc::new(token);
    prompter.info("Telegram sent a login code to your Telegram app (or by SMS).");

    for attempt in 1..=3 {
        let code: String = prompter
            .line("Login code: ")?
            .chars()
            .filter(char::is_ascii_digit)
            .collect();
        if code.is_empty() {
            prompter.info("The code consists of digits; try again.");
            continue;
        }
        let result = {
            let client = client.clone();
            let token = Arc::clone(&token);
            guarded(async move { client.sign_in(&token, &code).await }).await?
        };
        match result {
            Ok(_) => return Ok(()),
            Err(SignInError::InvalidCode) => {
                if attempt < 3 {
                    prompter.info("Wrong code; try again.");
                }
            }
            Err(SignInError::PasswordRequired(password_token)) => {
                return check_password(&client, password_token, prompter).await;
            }
            Err(SignInError::SignUpRequired) => {
                return Err(LoginError::Failed(
                    "there is no Telegram account with this phone number".to_string(),
                ));
            }
            Err(SignInError::InvalidPassword(_)) => {
                return Err(LoginError::Failed("unexpected password error".to_string()));
            }
            Err(SignInError::Other(e)) => return Err(api_error(e).into()),
        }
    }
    Err(LoginError::Failed("too many wrong codes".to_string()))
}

async fn check_password(
    client: &Client,
    mut token: grammers_client::client::PasswordToken,
    prompter: &mut dyn Prompter,
) -> Result<(), LoginError> {
    for attempt in 1..=3 {
        let hint = token
            .hint()
            .map(|h| crate::sanitize::for_terminal(h, 64))
            .unwrap_or_else(|| "none".to_string());
        let password =
            prompter.secret(&format!("Two-step verification password (hint: {hint}): "))?;
        let result = {
            let client = client.clone();
            guarded(async move { client.check_password(token, password.as_bytes()).await }).await?
        };
        match result {
            Ok(_) => return Ok(()),
            Err(SignInError::InvalidPassword(new_token)) => {
                token = new_token;
                if attempt < 3 {
                    prompter.info("Wrong password; try again.");
                }
            }
            Err(SignInError::Other(e)) => return Err(api_error(e).into()),
            Err(other) => return Err(LoginError::Failed(other.to_string())),
        }
    }
    Err(LoginError::Failed("too many wrong passwords".to_string()))
}

/// What kind of chat a destination is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetKind {
    /// A one-to-one chat.
    PrivateChat {
        /// Both sides have each other as contacts (required by Telegram).
        mutual_contact: bool,
    },
    /// A supergroup where you can change group info.
    Supergroup,
}

/// A possible import destination.
#[derive(Debug, Clone)]
pub struct Target {
    /// Raw peer for API calls.
    pub peer: tl::enums::InputPeer,
    /// Display name (untrusted; sanitise before printing).
    pub name: String,
    /// Public username, if any.
    pub username: Option<String>,
    /// Telegram's numeric id of the person or group.
    pub id: i64,
    /// Phone number, for contacts whose number you can see.
    pub phone: Option<String>,
    /// Chat kind.
    pub kind: TargetKind,
}

fn user_target(user: &tl::types::User) -> Option<Target> {
    if user.is_self || user.bot || user.deleted || user.support {
        return None;
    }
    let access_hash = user.access_hash?;
    let name = [user.first_name.as_deref(), user.last_name.as_deref()]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");
    Some(Target {
        peer: tl::enums::InputPeer::User(tl::types::InputPeerUser {
            user_id: user.id,
            access_hash,
        }),
        name,
        username: user.username.clone(),
        id: user.id,
        phone: user.phone.clone(),
        kind: TargetKind::PrivateChat {
            mutual_contact: user.mutual_contact,
        },
    })
}

/// A supergroup you may import into. With `require_rights`, only groups
/// where you are the creator or have the "change info" admin right.
fn channel_target(channel: &tl::types::Channel, require_rights: bool) -> Option<Target> {
    if !channel.megagroup || channel.broadcast || channel.left || channel.min {
        return None;
    }
    let can_change_info = channel.creator
        || matches!(&channel.admin_rights, Some(tl::enums::ChatAdminRights::Rights(r)) if r.change_info);
    if require_rights && !can_change_info {
        return None;
    }
    Some(Target {
        peer: tl::enums::InputPeer::Channel(tl::types::InputPeerChannel {
            channel_id: channel.id,
            access_hash: channel.access_hash?,
        }),
        name: channel.title.clone(),
        username: channel.username.clone(),
        id: channel.id,
        phone: None,
        kind: TargetKind::Supergroup,
    })
}

/// Result of [`list_targets`].
#[derive(Debug, Default)]
pub struct TargetList {
    /// Eligible destinations, most recent first.
    pub targets: Vec<Target>,
    /// Basic (non-super) groups that were skipped.
    pub skipped_basic_groups: usize,
}

const DIALOG_PAGE: i32 = 100;
const MAX_DIALOG_PAGES: usize = 100;

/// List chats you could import into: private chats and supergroups where
/// you can change group info (main list and archive), followed by contacts
/// you have no chat with (for example after clearing it).
pub async fn list_targets(connection: &Connection) -> Result<TargetList, ApiError> {
    let client = connection.client();
    let mut order: Vec<tl::enums::Peer> = Vec::new();
    let mut seen: HashSet<(u8, i64)> = HashSet::new();
    let mut users: HashMap<i64, tl::types::User> = HashMap::new();
    let mut chats: HashMap<i64, tl::enums::Chat> = HashMap::new();

    for folder_id in [None, Some(1)] {
        let mut offset_date = 0;
        let mut offset_id = 0;
        let mut offset_peer = tl::enums::InputPeer::Empty;
        let mut fetched_in_folder = 0usize;
        for _ in 0..MAX_DIALOG_PAGES {
            let request = tl::functions::messages::GetDialogs {
                exclude_pinned: false,
                folder_id,
                offset_date,
                offset_id,
                offset_peer: offset_peer.clone(),
                limit: DIALOG_PAGE,
                hash: 0,
            };
            let (dialogs, messages, page_chats, page_users, last_page) =
                match client.invoke(&request).await.map_err(api_error)? {
                    tl::enums::messages::Dialogs::Dialogs(d) => {
                        (d.dialogs, d.messages, d.chats, d.users, true)
                    }
                    tl::enums::messages::Dialogs::Slice(d) => {
                        // A page may be shorter than requested even when more
                        // dialogs exist, so compare against the total instead.
                        fetched_in_folder += d.dialogs.len();
                        let total = usize::try_from(d.count).unwrap_or(0);
                        let last = d.dialogs.is_empty() || fetched_in_folder >= total;
                        (d.dialogs, d.messages, d.chats, d.users, last)
                    }
                    tl::enums::messages::Dialogs::NotModified(_) => break,
                };
            for user in page_users {
                if let tl::enums::User::User(user) = user {
                    users.insert(user.id, user);
                }
            }
            for chat in page_chats {
                if let Some(id) = chat_id(&chat) {
                    chats.insert(id, chat);
                }
            }
            let mut last_dialog = None;
            for dialog in &dialogs {
                if let tl::enums::Dialog::Dialog(d) = dialog {
                    if seen.insert(peer_key(&d.peer)) {
                        order.push(d.peer.clone());
                    }
                    last_dialog = Some(d);
                }
            }
            let Some(last) = last_dialog else { break };
            if last_page {
                break;
            }
            let date = messages
                .iter()
                .find_map(|m| match m {
                    tl::enums::Message::Message(m)
                        if m.id == last.top_message
                            && peer_key(&m.peer_id) == peer_key(&last.peer) =>
                    {
                        Some(m.date)
                    }
                    tl::enums::Message::Service(m)
                        if m.id == last.top_message
                            && peer_key(&m.peer_id) == peer_key(&last.peer) =>
                    {
                        Some(m.date)
                    }
                    _ => None,
                })
                .unwrap_or(0);
            let Some(next_peer) = input_peer(&last.peer, &users, &chats) else {
                break;
            };
            if last.top_message == offset_id && date == offset_date {
                break; // no progress; avoid looping forever
            }
            offset_id = last.top_message;
            offset_date = date;
            offset_peer = next_peer;
        }
    }

    let mut list = TargetList::default();
    for peer in &order {
        match peer {
            tl::enums::Peer::User(p) => {
                if let Some(target) = users.get(&p.user_id).and_then(user_target) {
                    list.targets.push(target);
                }
            }
            tl::enums::Peer::Channel(p) => {
                if let Some(tl::enums::Chat::Channel(channel)) = chats.get(&p.channel_id)
                    && let Some(target) = channel_target(channel, true)
                {
                    list.targets.push(target);
                }
            }
            tl::enums::Peer::Chat(_) => list.skipped_basic_groups += 1,
        }
    }

    // A cleared or never-used private chat is not in the chat list, but its
    // contact is a valid destination (private imports need a mutual contact
    // anyway), so add contacts that are not listed yet, sorted by name.
    if let Ok(tl::enums::contacts::Contacts::Contacts(contacts)) = client
        .invoke(&tl::functions::contacts::GetContacts { hash: 0 })
        .await
    {
        let mut extra: Vec<Target> = contacts
            .users
            .iter()
            .filter_map(|u| match u {
                tl::enums::User::User(u) if !seen.contains(&(0, u.id)) => user_target(u),
                _ => None,
            })
            .collect();
        extra.sort_by_key(|t| t.name.to_lowercase());
        list.targets.extend(extra);
    }
    Ok(list)
}

fn chat_id(chat: &tl::enums::Chat) -> Option<i64> {
    match chat {
        tl::enums::Chat::Chat(c) => Some(c.id),
        tl::enums::Chat::Channel(c) => Some(c.id),
        tl::enums::Chat::Forbidden(c) => Some(c.id),
        tl::enums::Chat::ChannelForbidden(c) => Some(c.id),
        _ => None,
    }
}

fn peer_key(peer: &tl::enums::Peer) -> (u8, i64) {
    match peer {
        tl::enums::Peer::User(p) => (0, p.user_id),
        tl::enums::Peer::Chat(p) => (1, p.chat_id),
        tl::enums::Peer::Channel(p) => (2, p.channel_id),
    }
}

fn input_peer(
    peer: &tl::enums::Peer,
    users: &HashMap<i64, tl::types::User>,
    chats: &HashMap<i64, tl::enums::Chat>,
) -> Option<tl::enums::InputPeer> {
    match peer {
        tl::enums::Peer::User(p) => {
            let user = users.get(&p.user_id)?;
            Some(tl::enums::InputPeer::User(tl::types::InputPeerUser {
                user_id: user.id,
                access_hash: user.access_hash?,
            }))
        }
        tl::enums::Peer::Chat(p) => Some(tl::enums::InputPeer::Chat(tl::types::InputPeerChat {
            chat_id: p.chat_id,
        })),
        tl::enums::Peer::Channel(p) => match chats.get(&p.channel_id)? {
            tl::enums::Chat::Channel(c) => {
                Some(tl::enums::InputPeer::Channel(tl::types::InputPeerChannel {
                    channel_id: c.id,
                    access_hash: c.access_hash?,
                }))
            }
            tl::enums::Chat::ChannelForbidden(c) => {
                Some(tl::enums::InputPeer::Channel(tl::types::InputPeerChannel {
                    channel_id: c.id,
                    access_hash: c.access_hash,
                }))
            }
            _ => None,
        },
    }
}

/// What the destination chat already contains, relative to the messages
/// about to be imported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExistingHistory {
    /// The chat has no messages.
    Empty,
    /// The chat only has messages older than everything being imported, so
    /// the import is simply added after them.
    OnlyOlder,
    /// The chat has messages dated after the start of the import. Telegram
    /// re-files them behind the imported messages; observed on all devices:
    /// their reply previews lose the quoted message and their read
    /// checkmarks reset. `overlapping` means some fall inside the export's
    /// period (usually the original conversation), i.e. duplicates.
    Newer {
        /// Some existing messages are from the export's own period.
        overlapping: bool,
    },
}

/// Date (Unix seconds) of the newest message in `peer` sent before
/// `before` (0 = now), if there is one.
async fn newest_message_before(
    connection: &Connection,
    peer: &tl::enums::InputPeer,
    before: i32,
) -> Result<Option<i32>, ApiError> {
    let request = tl::functions::messages::GetHistory {
        peer: peer.clone(),
        offset_id: 0,
        offset_date: before,
        add_offset: 0,
        limit: 1,
        max_id: 0,
        min_id: 0,
        hash: 0,
    };
    let messages = match connection
        .client()
        .invoke(&request)
        .await
        .map_err(api_error)?
    {
        tl::enums::messages::Messages::Messages(m) => m.messages,
        tl::enums::messages::Messages::Slice(m) => m.messages,
        tl::enums::messages::Messages::ChannelMessages(m) => m.messages,
        tl::enums::messages::Messages::NotModified(_) => Vec::new(),
    };
    Ok(messages.iter().find_map(|m| match m {
        tl::enums::Message::Message(m) => Some(m.date),
        tl::enums::Message::Service(m) => Some(m.date),
        tl::enums::Message::Empty(_) => None,
    }))
}

/// Classify what `peer` already contains relative to an import spanning
/// `first`..=`last` (Unix seconds). Reads only message dates.
pub async fn existing_history(
    connection: &Connection,
    peer: &tl::enums::InputPeer,
    first: i64,
    last: i64,
) -> Result<ExistingHistory, ApiError> {
    let Some(newest) = newest_message_before(connection, peer, 0).await? else {
        return Ok(ExistingHistory::Empty);
    };
    if i64::from(newest) < first {
        return Ok(ExistingHistory::OnlyOlder);
    }
    let before = i32::try_from(last.saturating_add(1)).unwrap_or(i32::MAX);
    let overlapping = newest_message_before(connection, peer, before)
        .await?
        .is_some_and(|date| i64::from(date) >= first);
    Ok(ExistingHistory::Newer { overlapping })
}

/// Validate a public username (`@name` or `name`).
pub fn normalize_username(input: &str) -> Option<String> {
    let name = input.trim().trim_start_matches('@');
    let valid = (4..=32).contains(&name.len())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    valid.then(|| name.to_string())
}

/// Resolve a public username to a destination. Returns `Ok(None)` if the
/// username does not exist or is not a person / supergroup.
pub async fn resolve_username(
    connection: &Connection,
    username: &str,
) -> Result<Option<Target>, ApiError> {
    let request = tl::functions::contacts::ResolveUsername {
        username: username.to_string(),
        referer: None,
    };
    let resolved = match connection.client().invoke(&request).await {
        Ok(tl::enums::contacts::ResolvedPeer::Peer(resolved)) => resolved,
        Err(InvocationError::Rpc(rpc)) if rpc.name.starts_with("USERNAME_") => return Ok(None),
        Err(e) => return Err(api_error(e)),
    };
    Ok(match resolved.peer {
        tl::enums::Peer::User(p) => resolved.users.iter().find_map(|u| match u {
            tl::enums::User::User(u) if u.id == p.user_id => user_target(u),
            _ => None,
        }),
        tl::enums::Peer::Channel(p) => resolved.chats.iter().find_map(|c| match c {
            tl::enums::Chat::Channel(c) if c.id == p.channel_id => channel_target(c, false),
            _ => None,
        }),
        tl::enums::Peer::Chat(_) => None,
    })
}

/// [`ImportApi`] backed by a live connection.
pub struct TelegramImportApi<'a> {
    connection: &'a Connection,
}

impl<'a> TelegramImportApi<'a> {
    /// Wrap a logged-in connection.
    pub fn new(connection: &'a Connection) -> Self {
        Self { connection }
    }
}

fn clamp_i32(value: u32) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}

fn document_attribute(attribute: &DocAttr) -> tl::enums::DocumentAttribute {
    use tl::enums::DocumentAttribute as A;
    match attribute {
        DocAttr::Filename(name) => A::Filename(tl::types::DocumentAttributeFilename {
            file_name: name.clone(),
        }),
        DocAttr::Audio {
            voice,
            duration,
            title,
            performer,
        } => A::Audio(tl::types::DocumentAttributeAudio {
            voice: *voice,
            duration: clamp_i32(*duration),
            title: title.clone(),
            performer: performer.clone(),
            waveform: None,
        }),
        DocAttr::Video {
            round,
            streaming,
            nosound,
            duration,
            width,
            height,
        } => A::Video(tl::types::DocumentAttributeVideo {
            round_message: *round,
            supports_streaming: *streaming,
            nosound: *nosound,
            duration: *duration,
            w: clamp_i32(*width),
            h: clamp_i32(*height),
            preload_prefix_size: None,
            video_start_ts: None,
            video_codec: None,
        }),
        DocAttr::ImageSize { width, height } => {
            A::ImageSize(tl::types::DocumentAttributeImageSize {
                w: clamp_i32(*width),
                h: clamp_i32(*height),
            })
        }
        DocAttr::Animated => A::Animated,
        DocAttr::Sticker { emoji } => A::Sticker(tl::types::DocumentAttributeSticker {
            mask: false,
            alt: emoji.clone(),
            stickerset: tl::enums::InputStickerSet::Empty,
            mask_coords: None,
        }),
    }
}

fn input_media(
    spec: &MediaSpec,
    file: tl::enums::InputFile,
    thumb: Option<tl::enums::InputFile>,
) -> tl::enums::InputMedia {
    match spec {
        MediaSpec::Photo => {
            tl::enums::InputMedia::UploadedPhoto(tl::types::InputMediaUploadedPhoto {
                spoiler: false,
                live_photo: false,
                file,
                stickers: None,
                ttl_seconds: None,
                video: None,
            })
        }
        MediaSpec::Document {
            mime_type,
            attributes,
            with_thumb,
            force_file,
            nosound_video,
        } => tl::enums::InputMedia::UploadedDocument(tl::types::InputMediaUploadedDocument {
            nosound_video: *nosound_video,
            force_file: *force_file,
            spoiler: false,
            file,
            thumb: if *with_thumb { thumb } else { None },
            mime_type: mime_type.clone(),
            attributes: attributes.iter().map(document_attribute).collect(),
            stickers: None,
            video_cover: None,
            video_timestamp: None,
            ttl_seconds: None,
        }),
    }
}

impl ImportApi for TelegramImportApi<'_> {
    type Peer = tl::enums::InputPeer;
    type File = tl::enums::InputFile;

    async fn check_history_import(&self, head: &str) -> Result<ParsedHead, ApiError> {
        let request = tl::functions::messages::CheckHistoryImport {
            import_head: head.to_string(),
        };
        let tl::enums::messages::HistoryImportParsed::Parsed(parsed) = self
            .connection
            .client()
            .invoke(&request)
            .await
            .map_err(api_error)?;
        Ok(ParsedHead {
            private_chat: parsed.pm,
            group: parsed.group,
            title: parsed.title,
        })
    }

    async fn check_peer(&self, peer: &Self::Peer) -> Result<String, ApiError> {
        let request = tl::functions::messages::CheckHistoryImportPeer { peer: peer.clone() };
        let tl::enums::messages::CheckedHistoryImportPeer::Peer(checked) = self
            .connection
            .client()
            .invoke(&request)
            .await
            .map_err(api_error)?;
        Ok(checked.confirm_text)
    }

    async fn upload<R: AsyncRead + Unpin>(
        &self,
        reader: &mut R,
        size: usize,
        name: &str,
    ) -> Result<Self::File, ApiError> {
        self.connection
            .client()
            .upload_stream(reader, size, name.to_string())
            .await
            .map(|uploaded| uploaded.raw)
            .map_err(|e| ApiError::Network(e.to_string()))
    }

    async fn init_import(
        &self,
        peer: &Self::Peer,
        file: Self::File,
        media_count: i32,
    ) -> Result<i64, ApiError> {
        let request = tl::functions::messages::InitHistoryImport {
            peer: peer.clone(),
            file,
            media_count,
        };
        let tl::enums::messages::HistoryImport::Import(import) = self
            .connection
            .client()
            .invoke(&request)
            .await
            .map_err(api_error)?;
        Ok(import.id)
    }

    async fn upload_media(
        &self,
        peer: &Self::Peer,
        import_id: i64,
        file_name: &str,
        file: Self::File,
        thumb: Option<Self::File>,
        spec: &MediaSpec,
    ) -> Result<(), ApiError> {
        let request = tl::functions::messages::UploadImportedMedia {
            peer: peer.clone(),
            import_id,
            file_name: file_name.to_string(),
            media: input_media(spec, file, thumb),
        };
        self.connection
            .client()
            .invoke(&request)
            .await
            .map_err(api_error)?;
        Ok(())
    }

    async fn start_import(&self, peer: &Self::Peer, import_id: i64) -> Result<bool, ApiError> {
        let request = tl::functions::messages::StartHistoryImport {
            peer: peer.clone(),
            import_id,
        };
        self.connection
            .client()
            .invoke(&request)
            .await
            .map_err(api_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phones() {
        assert_eq!(
            normalize_phone("+36 30 123 4567").as_deref(),
            Some("+36301234567")
        );
        assert_eq!(
            normalize_phone("(555) 123-4567").as_deref(),
            Some("+5551234567")
        );
        assert_eq!(normalize_phone("123"), None);
        assert_eq!(normalize_phone("+36abc1234567"), None);
        assert_eq!(normalize_phone("1".repeat(20).as_str()), None);
    }

    #[test]
    fn usernames() {
        assert_eq!(
            normalize_username("@some_user").as_deref(),
            Some("some_user")
        );
        assert_eq!(normalize_username("abc"), None);
        assert_eq!(normalize_username("bad-name"), None);
        assert_eq!(normalize_username("@user\x1b[2J"), None);
    }

    fn user(id: i64) -> tl::types::User {
        tl::types::User {
            is_self: false,
            contact: true,
            mutual_contact: true,
            deleted: false,
            bot: false,
            bot_chat_history: false,
            bot_nochats: false,
            verified: false,
            restricted: false,
            min: false,
            bot_inline_geo: false,
            support: false,
            scam: false,
            apply_min_photo: false,
            fake: false,
            bot_attach_menu: false,
            premium: false,
            attach_menu_enabled: false,
            bot_can_edit: false,
            close_friend: false,
            stories_hidden: false,
            stories_unavailable: false,
            contact_require_premium: false,
            bot_business: false,
            bot_has_main_app: false,
            bot_forum_view: false,
            bot_forum_can_manage_topics: false,
            bot_can_manage_bots: false,
            bot_guestchat: false,
            bot_guard: false,
            bot_forum_sidebar: false,
            id,
            access_hash: Some(7),
            first_name: Some("Alice".into()),
            last_name: Some("Example".into()),
            username: None,
            phone: None,
            photo: None,
            status: None,
            bot_info_version: None,
            restriction_reason: None,
            bot_inline_placeholder: None,
            lang_code: None,
            emoji_status: None,
            usernames: None,
            stories_max_id: None,
            color: None,
            profile_color: None,
            bot_active_users: None,
            bot_verification_icon: None,
            send_paid_messages_stars: None,
            linked_community_id: None,
        }
    }

    #[test]
    fn user_targets() {
        let t = user_target(&user(5)).unwrap();
        assert_eq!(t.name, "Alice Example");
        assert_eq!(
            t.kind,
            TargetKind::PrivateChat {
                mutual_contact: true
            }
        );
        let mut bot = user(6);
        bot.bot = true;
        assert!(user_target(&bot).is_none());
        let mut me = user(7);
        me.is_self = true;
        assert!(user_target(&me).is_none());
        let mut min = user(8);
        min.access_hash = None;
        assert!(user_target(&min).is_none());
    }
}
