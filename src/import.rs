//! The history-import protocol (<https://core.telegram.org/api/import>),
//! independent of the network library so it can be tested offline.
//!
//! Order of operations:
//!
//! 1. `messages.checkHistoryImport` with the first 100 lines (done by the
//!    caller before choosing a destination, see [`ImportApi::check_history_import`]);
//! 2. `messages.checkHistoryImportPeer` (caller; shows a confirmation text);
//! 3. upload the chat file and `messages.initHistoryImport`;
//! 4. upload every media file and `messages.uploadImportedMedia`;
//! 5. `messages.startHistoryImport`.
//!
//! Steps 3–5 are repeated for every [`Batch`]. Nothing from a batch becomes
//! visible in the destination chat before its step 5, so any failure before
//! that leaves the chat untouched and the batch can be retried.

use std::fmt;
use std::time::Duration;

use tokio::io::AsyncRead;

use crate::model::MediaKind;
use crate::safe_fs::ExportRoot;
use crate::whatsapp::{Batch, PlannedMedia};

/// File name of the chat text file inside a WhatsApp iOS export.
pub const CHAT_FILE_NAME: &str = "_chat.txt";

/// An error returned by Telegram or the network layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiError {
    /// Telegram rejected the request.
    Rpc {
        /// HTTP-like error code.
        code: i32,
        /// Error name, e.g. `USER_NOT_MUTUAL_CONTACT`, with any number
        /// removed (`FLOOD_WAIT_30` becomes `FLOOD_WAIT`, value `30`).
        name: String,
        /// The number that was part of the name, if any.
        value: Option<u32>,
    },
    /// Connection or protocol failure.
    Network(String),
}

impl ApiError {
    /// Whether this is an RPC error with the given name.
    pub fn is(&self, name: &str) -> bool {
        matches!(self, ApiError::Rpc { name: n, .. } if n == name)
    }

    /// A human explanation for well-known errors.
    pub fn explanation(&self) -> Option<String> {
        let ApiError::Rpc { name, value, .. } = self else {
            return None;
        };
        let text = match name.as_str() {
            "USER_NOT_MUTUAL_CONTACT" => "Importing into a private chat requires that you and the other person have \
                 each other saved as contacts (a mutual contact)."
                .to_string(),
            "CHAT_ADMIN_REQUIRED" => {
                "You must be an admin with the \"Change group info\" right in that group.".to_string()
            }
            "IMPORT_FORMAT_UNRECOGNIZED" => "Telegram did not recognise the generated chat file. Run `t-gram inspect \
                 --write-chat-txt <file>` to look at what would be sent."
                .to_string(),
            "IMPORT_FORMAT_DATE_INVALID" => {
                "Telegram rejected a date in the generated chat file. Try a trial import with --limit, \
                 or a different --utc-offset."
                    .to_string()
            }
            "IMPORT_FILE_INVALID" => "Telegram considered the generated chat file invalid.".to_string(),
            "PREVIOUS_CHAT_IMPORT_ACTIVE_WAIT_MIN" => format!(
                "Another import into this chat is still running. Wait {} minute(s) and try again.",
                value.unwrap_or(0)
            ),
            "PEER_ID_INVALID" => "Telegram does not accept this chat as an import destination.".to_string(),
            "IMPORT_ID_INVALID" => "The import session expired. Start again.".to_string(),
            "MEDIA_INVALID" => "Telegram rejected a media file.".to_string(),
            "FLOOD_WAIT" => format!(
                "Telegram is rate-limiting this account. Wait {} second(s) and try again.",
                value.unwrap_or(0)
            ),
            "PHONE_NUMBER_INVALID" => "The phone number is not valid.".to_string(),
            "PHONE_NUMBER_BANNED" => "This phone number is banned from Telegram.".to_string(),
            "PHONE_NUMBER_FLOOD" | "PHONE_PASSWORD_FLOOD" => {
                "Too many login attempts. Wait a while before trying again.".to_string()
            }
            "PHONE_CODE_EXPIRED" => "The login code expired. Start again.".to_string(),
            "API_ID_INVALID" | "API_ID_PUBLISHED_FLOOD" => {
                "The API ID / API hash are not valid. Get your own from https://my.telegram.org.".to_string()
            }
            "AUTH_KEY_UNREGISTERED" | "SESSION_REVOKED" => {
                "The login session was terminated (for example from another device).".to_string()
            }
            _ => return None,
        };
        Some(text)
    }
}

impl fmt::Display for ApiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ApiError::Rpc { code, name, value } => {
                write!(f, "Telegram error {code} {name}")?;
                if let Some(value) = value {
                    write!(f, " ({value})")?;
                }
                if let Some(explanation) = self.explanation() {
                    write!(f, ": {explanation}")?;
                }
                Ok(())
            }
            ApiError::Network(message) => write!(f, "network error: {message}"),
        }
    }
}

impl std::error::Error for ApiError {}

/// What Telegram parsed from the head of the chat file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedHead {
    /// The file looks like a private (one-to-one) chat.
    pub private_chat: bool,
    /// The file looks like a group chat.
    pub group: bool,
    /// Chat title, if Telegram found one.
    pub title: Option<String>,
}

/// A document attribute (mirrors Telegram's `DocumentAttribute`).
#[derive(Debug, Clone, PartialEq)]
pub enum DocAttr {
    /// Original file name.
    Filename(String),
    /// Voice message or music.
    Audio {
        /// A voice message (as opposed to music).
        voice: bool,
        /// Seconds.
        duration: u32,
        /// Song title.
        title: Option<String>,
        /// Song performer.
        performer: Option<String>,
    },
    /// Video, round video message, GIF or video sticker.
    Video {
        /// A round video message.
        round: bool,
        /// Can be played while downloading.
        streaming: bool,
        /// Has no sound (GIFs).
        nosound: bool,
        /// Seconds.
        duration: f64,
        /// Pixels.
        width: u32,
        /// Pixels.
        height: u32,
    },
    /// Image dimensions (stickers).
    ImageSize {
        /// Pixels.
        width: u32,
        /// Pixels.
        height: u32,
    },
    /// Shown as a GIF.
    Animated,
    /// Shown as a sticker.
    Sticker {
        /// The emoji the sticker stands for.
        emoji: String,
    },
}

/// How a media file is described to Telegram.
#[derive(Debug, Clone, PartialEq)]
pub enum MediaSpec {
    /// Upload as a compressed photo.
    Photo,
    /// Upload as a document.
    Document {
        /// MIME type.
        mime_type: String,
        /// Attributes that decide how Telegram shows it.
        attributes: Vec<DocAttr>,
        /// Attach the export's preview image.
        with_thumb: bool,
        /// Keep it a file even if it is an image or video.
        force_file: bool,
        /// A video without sound (GIFs).
        nosound_video: bool,
    },
}

impl MediaSpec {
    fn document(media: &PlannedMedia, attributes: Vec<DocAttr>) -> Self {
        MediaSpec::Document {
            mime_type: media.mime_type.clone(),
            attributes,
            with_thumb: false,
            force_file: false,
            nosound_video: false,
        }
    }

    /// The richest description, reproducing how the media originally
    /// appeared (photo, voice message, round video, GIF, sticker, music,
    /// video or file).
    pub fn preferred(media: &PlannedMedia) -> Self {
        let meta = &media.meta;
        let duration = meta
            .duration
            .filter(|d| d.is_finite() && *d >= 0.0)
            .unwrap_or(0.0);
        let seconds = duration.round().min(f64::from(i32::MAX as u32)) as u32;
        let size = meta
            .width
            .zip(meta.height)
            .filter(|(w, h)| *w > 0 && *h > 0);
        let file_name = meta.file_name.clone().map(DocAttr::Filename);
        let video = |round: bool, nosound: bool| {
            size.map(|(width, height)| DocAttr::Video {
                round,
                streaming: meta.streamable,
                nosound,
                duration,
                width,
                height,
            })
        };
        let with_thumb = media.thumbnail.is_some();
        let mut spec = match media.kind {
            MediaKind::Photo if matches!(media.mime_type.as_str(), "image/jpeg" | "image/png") => {
                return MediaSpec::Photo;
            }
            MediaKind::Photo => Self::document(media, file_name.into_iter().collect()),
            MediaKind::Voice => Self::document(
                media,
                vec![DocAttr::Audio {
                    voice: true,
                    duration: seconds,
                    title: None,
                    performer: None,
                }],
            ),
            MediaKind::Video => Self::document(
                media,
                video(false, false).into_iter().chain(file_name).collect(),
            ),
            MediaKind::RoundVideo => {
                Self::document(media, video(true, false).into_iter().collect())
            }
            MediaKind::Animation => {
                let mut spec = Self::document(
                    media,
                    video(false, true)
                        .into_iter()
                        .chain([DocAttr::Animated])
                        .chain(file_name)
                        .collect(),
                );
                if let MediaSpec::Document { nosound_video, .. } = &mut spec {
                    *nosound_video = true;
                }
                spec
            }
            MediaKind::Audio => Self::document(
                media,
                std::iter::once(DocAttr::Audio {
                    voice: false,
                    duration: seconds,
                    title: meta.title.clone(),
                    performer: meta.performer.clone(),
                })
                .chain(file_name)
                .collect(),
            ),
            MediaKind::Sticker => {
                let sticker = DocAttr::Sticker {
                    emoji: meta.emoji.clone().unwrap_or_default(),
                };
                let (w, h) = size.unwrap_or((512, 512));
                let mut attributes = if media.mime_type == "video/webm" {
                    vec![DocAttr::Video {
                        round: false,
                        streaming: false,
                        nosound: true,
                        duration,
                        width: w,
                        height: h,
                    }]
                } else {
                    vec![DocAttr::ImageSize {
                        width: w,
                        height: h,
                    }]
                };
                attributes.push(sticker);
                attributes.extend(file_name);
                Self::document(media, attributes)
            }
            MediaKind::File => {
                let mut spec = Self::document(media, file_name.into_iter().collect());
                if let MediaSpec::Document { force_file, .. } = &mut spec {
                    *force_file = true;
                }
                spec
            }
        };
        if let MediaSpec::Document {
            with_thumb: thumb, ..
        } = &mut spec
        {
            *thumb = with_thumb;
        }
        spec
    }

    /// Descriptions to try in order: the preferred one, then progressively
    /// simpler ones in case Telegram rejects a detail (first the preview
    /// image, then the attributes), ending with a plain file.
    pub fn candidates(media: &PlannedMedia) -> Vec<Self> {
        let preferred = Self::preferred(media);
        let mut list = vec![preferred.clone()];
        if let MediaSpec::Document {
            mime_type,
            attributes,
            with_thumb: true,
            force_file,
            nosound_video,
        } = &preferred
        {
            list.push(MediaSpec::Document {
                mime_type: mime_type.clone(),
                attributes: attributes.clone(),
                with_thumb: false,
                force_file: *force_file,
                nosound_video: *nosound_video,
            });
        }
        let named: Vec<DocAttr> = media
            .meta
            .file_name
            .clone()
            .map(DocAttr::Filename)
            .into_iter()
            .collect();
        for attributes in [named, Vec::new()] {
            let spec = Self::document(media, attributes);
            if !list.contains(&spec) {
                list.push(spec);
            }
        }
        list
    }

    /// Whether this description uses the preview image.
    pub fn uses_thumb(&self) -> bool {
        matches!(
            self,
            MediaSpec::Document {
                with_thumb: true,
                ..
            }
        )
    }
}

/// The Telegram operations needed for an import.
#[allow(async_fn_in_trait)]
pub trait ImportApi {
    /// Identifies the destination chat.
    type Peer;
    /// An uploaded file.
    type File: Clone;

    /// `messages.checkHistoryImport`.
    async fn check_history_import(&self, head: &str) -> Result<ParsedHead, ApiError>;
    /// `messages.checkHistoryImportPeer`; returns the confirmation text.
    async fn check_peer(&self, peer: &Self::Peer) -> Result<String, ApiError>;
    /// Upload `size` bytes from `reader` (`upload.saveFilePart`).
    async fn upload<R: AsyncRead + Unpin>(
        &self,
        reader: &mut R,
        size: usize,
        name: &str,
    ) -> Result<Self::File, ApiError>;
    /// `messages.initHistoryImport`; returns the import id.
    async fn init_import(
        &self,
        peer: &Self::Peer,
        file: Self::File,
        media_count: i32,
    ) -> Result<i64, ApiError>;
    /// `messages.uploadImportedMedia`. `thumb` is only passed with specs
    /// that use the preview image.
    async fn upload_media(
        &self,
        peer: &Self::Peer,
        import_id: i64,
        file_name: &str,
        file: Self::File,
        thumb: Option<Self::File>,
        spec: &MediaSpec,
    ) -> Result<(), ApiError>;
    /// `messages.startHistoryImport`.
    async fn start_import(&self, peer: &Self::Peer, import_id: i64) -> Result<bool, ApiError>;
    /// Wait (overridable so tests do not actually sleep).
    async fn sleep(&self, duration: Duration) {
        tokio::time::sleep(duration).await;
    }
}

/// Errors from [`run`].
#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    /// A local problem (file changed, unsafe path, …).
    #[error(transparent)]
    Local(#[from] crate::Error),
    /// Telegram or the network failed during `step`. The batch was **not**
    /// started, so nothing from it is visible in the chat.
    #[error("{step}: {source}")]
    Api {
        /// What was being done.
        step: String,
        /// The error.
        #[source]
        source: ApiError,
    },
    /// Telegram answered `false` to `messages.startHistoryImport`.
    #[error("Telegram did not confirm the start of the import")]
    NotStarted,
    /// The connection failed while asking Telegram to start the import, so
    /// it is unknown whether the batch was imported.
    #[error(
        "the connection failed while starting the import; it may or may not have started: {source}"
    )]
    StartUncertain {
        /// The error.
        #[source]
        source: ApiError,
    },
}

impl ImportError {
    /// Whether the batch can safely be attempted again from scratch: the
    /// failure happened before the import was started and looks transient.
    pub fn is_retryable(&self) -> bool {
        match self {
            ImportError::Api { source, .. } => match source {
                ApiError::Network(_) => true,
                ApiError::Rpc { code, name, .. } => *code >= 500 || name == "IMPORT_ID_INVALID",
            },
            _ => false,
        }
    }
}

/// Progress notifications from [`run`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Progress {
    /// Uploading the chat text file.
    ChatFile {
        /// Its size.
        bytes: u64,
    },
    /// Telegram is still processing an earlier import into this chat (or is
    /// rate-limiting); waiting before trying again.
    Waiting {
        /// How long.
        seconds: u64,
    },
    /// The import was created on Telegram's side.
    Initialized,
    /// Uploading media file `index` (1-based) of `total`.
    Media {
        /// 1-based position.
        index: usize,
        /// Number of media files.
        total: usize,
        /// Size of this file.
        bytes: u64,
    },
    /// Telegram rejected the preferred media type; retrying as a plain file.
    MediaFallback {
        /// 1-based position.
        index: usize,
    },
    /// Asking Telegram to start the import.
    Starting,
    /// A transient failure occurred before the batch was started; the whole
    /// batch is being attempted again.
    Retrying {
        /// The attempt about to be made (2 = first retry).
        attempt: u32,
        /// Maximum attempts.
        of: u32,
        /// What went wrong.
        reason: String,
    },
}

/// Retry and wait behaviour of [`run`].
#[derive(Debug, Clone)]
pub struct RunOptions {
    /// How many times to wait for an earlier import into the same chat to
    /// finish (Telegram's `PREVIOUS_CHAT_IMPORT_ACTIVE_WAIT_xMIN`) or for a
    /// long flood wait, before giving up.
    pub max_waits: u32,
    /// Attempts per batch for transient failures before the batch started.
    pub attempts: u32,
    /// Pause between attempts.
    pub retry_pause: Duration,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            max_waits: 48,
            attempts: 3,
            retry_pause: Duration::from_secs(30),
        }
    }
}

fn api(step: impl Into<String>) -> impl FnOnce(ApiError) -> ImportError {
    let step = step.into();
    move |source| ImportError::Api { step, source }
}

/// How long Telegram asks us to wait before a new import, if at all.
fn requested_wait(error: &ApiError) -> Option<Duration> {
    match error {
        ApiError::Rpc { name, value, .. } if name == "PREVIOUS_CHAT_IMPORT_ACTIVE_WAIT_MIN" => {
            let minutes = u64::from(value.unwrap_or(1).max(1));
            Some(Duration::from_secs(
                minutes.saturating_mul(60).saturating_add(15),
            ))
        }
        ApiError::Rpc {
            name,
            value: Some(seconds),
            ..
        } if name == "FLOOD_WAIT" => {
            Some(Duration::from_secs(u64::from(*seconds).saturating_add(5)))
        }
        _ => None,
    }
}

/// Import one batch into `peer` (steps 3–5).
///
/// If Telegram is still processing an earlier import into the same chat,
/// this waits as Telegram asks. Transient failures before the import is
/// started retry the whole batch (safe: nothing is visible yet). Media files
/// are re-opened through `root`, which verifies they are the same files that
/// were validated when the plan was built.
pub async fn run<A: ImportApi>(
    api_client: &A,
    peer: &A::Peer,
    batch: &Batch,
    root: &ExportRoot,
    options: &RunOptions,
    mut progress: impl FnMut(Progress),
) -> Result<(), ImportError> {
    let attempts = options.attempts.max(1);
    let mut attempt = 1;
    loop {
        match run_once(api_client, peer, batch, root, options, &mut progress).await {
            Ok(()) => return Ok(()),
            Err(error) if attempt < attempts && error.is_retryable() => {
                attempt += 1;
                progress(Progress::Retrying {
                    attempt,
                    of: attempts,
                    reason: error.to_string(),
                });
                api_client.sleep(options.retry_pause).await;
            }
            Err(error) => return Err(error),
        }
    }
}

async fn run_once<A: ImportApi>(
    api_client: &A,
    peer: &A::Peer,
    batch: &Batch,
    root: &ExportRoot,
    options: &RunOptions,
    progress: &mut impl FnMut(Progress),
) -> Result<(), ImportError> {
    let media_count = i32::try_from(batch.media.len()).map_err(|_| {
        crate::Error::InvalidExport("too many media files in one batch".to_string())
    })?;
    let chat_bytes = batch.chat_txt.as_bytes();

    let mut waits = 0;
    let import_id = loop {
        progress(Progress::ChatFile {
            bytes: chat_bytes.len() as u64,
        });
        let mut reader = chat_bytes;
        let chat_file = api_client
            .upload(&mut reader, chat_bytes.len(), CHAT_FILE_NAME)
            .await
            .map_err(api("uploading the chat file"))?;
        match api_client.init_import(peer, chat_file, media_count).await {
            Ok(import_id) => break import_id,
            Err(error) => match requested_wait(&error) {
                Some(wait) if waits < options.max_waits => {
                    waits += 1;
                    progress(Progress::Waiting {
                        seconds: wait.as_secs(),
                    });
                    api_client.sleep(wait).await;
                }
                _ => return Err(api("starting the import")(error)),
            },
        }
    };
    progress(Progress::Initialized);

    let total = batch.media.len();
    for (position, media) in batch.media.iter().enumerate() {
        let index = position + 1;
        progress(Progress::Media {
            index,
            total,
            bytes: media.file.size,
        });
        let size = usize::try_from(media.file.size)
            .map_err(|_| crate::Error::InvalidExport("media file too large".to_string()))?;
        let handle = root.open_file(&media.file)?;
        let mut reader = tokio::fs::File::from_std(handle);
        let uploaded = api_client
            .upload(&mut reader, size, &media.upload_name)
            .await
            .map_err(api(format!("uploading media {index}/{total}")))?;

        let candidates = MediaSpec::candidates(media);
        let thumb = match &media.thumbnail {
            Some(thumb) if candidates.iter().any(MediaSpec::uses_thumb) => {
                let size = usize::try_from(thumb.size)
                    .map_err(|_| crate::Error::InvalidExport("thumbnail too large".to_string()))?;
                let mut reader = tokio::fs::File::from_std(root.open_file(thumb)?);
                let name = format!("{}_thumb.jpg", media.upload_name);
                Some(
                    api_client
                        .upload(&mut reader, size, &name)
                        .await
                        .map_err(api(format!(
                            "uploading the preview of media {index}/{total}"
                        )))?,
                )
            }
            _ => None,
        };

        let step = format!("attaching media {index}/{total}");
        let mut last_error = None;
        for (attempt, spec) in candidates.iter().enumerate() {
            if attempt > 0 {
                progress(Progress::MediaFallback { index });
            }
            let thumb = if spec.uses_thumb() {
                thumb.clone()
            } else {
                None
            };
            match api_client
                .upload_media(
                    peer,
                    import_id,
                    &media.upload_name,
                    uploaded.clone(),
                    thumb,
                    spec,
                )
                .await
            {
                Ok(()) => {
                    last_error = None;
                    break;
                }
                // Telegram rejected a detail of this description: try a
                // simpler one. Anything else is not about the description.
                Err(error @ ApiError::Rpc { code: 400, .. }) if !error.is("IMPORT_ID_INVALID") => {
                    last_error = Some(error);
                }
                Err(error) => return Err(api(step)(error)),
            }
        }
        if let Some(error) = last_error {
            return Err(api(step)(error));
        }
    }

    progress(Progress::Starting);
    match api_client.start_import(peer, import_id).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(ImportError::NotStarted),
        // No definite answer from Telegram: the import may have started.
        Err(error @ ApiError::Network(_)) => Err(ImportError::StartUncertain { source: error }),
        Err(error @ ApiError::Rpc { code: 500.., .. }) => {
            Err(ImportError::StartUncertain { source: error })
        }
        Err(error) => Err(api("finishing the import")(error)),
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
    use crate::model::{Attachment, Chat, ExportFormat, Message};
    use crate::whatsapp::{RenderOptions, render};
    use chrono::{TimeZone, Utc};
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::fs;
    use tokio::io::AsyncReadExt;

    /// Scriptable fake Telegram.
    #[derive(Default)]
    struct Mock {
        calls: RefCell<Vec<String>>,
        uploads: RefCell<Vec<(String, Vec<u8>)>>,
        reject_media: RefCell<Vec<MediaSpec>>,
        init_errors: RefCell<VecDeque<ApiError>>,
        media_errors: RefCell<VecDeque<ApiError>>,
        start_results: RefCell<VecDeque<Result<bool, ApiError>>>,
        sleeps: RefCell<Vec<Duration>>,
        next_import_id: RefCell<i64>,
        specs: RefCell<Vec<MediaSpec>>,
    }

    fn rpc(code: i32, name: &str, value: Option<u32>) -> ApiError {
        ApiError::Rpc {
            code,
            name: name.to_string(),
            value,
        }
    }

    impl ImportApi for Mock {
        type Peer = &'static str;
        type File = usize;

        async fn check_history_import(&self, _head: &str) -> Result<ParsedHead, ApiError> {
            Ok(ParsedHead::default())
        }
        async fn check_peer(&self, _peer: &Self::Peer) -> Result<String, ApiError> {
            Ok("ok".to_string())
        }
        async fn upload<R: AsyncRead + Unpin>(
            &self,
            reader: &mut R,
            size: usize,
            name: &str,
        ) -> Result<usize, ApiError> {
            let mut data = Vec::new();
            reader
                .take(size as u64)
                .read_to_end(&mut data)
                .await
                .unwrap();
            assert_eq!(data.len(), size);
            let mut uploads = self.uploads.borrow_mut();
            uploads.push((name.to_string(), data));
            Ok(uploads.len() - 1)
        }
        async fn init_import(
            &self,
            peer: &Self::Peer,
            file: usize,
            media_count: i32,
        ) -> Result<i64, ApiError> {
            self.calls
                .borrow_mut()
                .push(format!("init {peer} file{file} media{media_count}"));
            if let Some(error) = self.init_errors.borrow_mut().pop_front() {
                return Err(error);
            }
            let mut id = self.next_import_id.borrow_mut();
            *id += 1;
            Ok(*id)
        }
        async fn upload_media(
            &self,
            _peer: &Self::Peer,
            import_id: i64,
            file_name: &str,
            file: usize,
            thumb: Option<usize>,
            spec: &MediaSpec,
        ) -> Result<(), ApiError> {
            assert_eq!(thumb.is_some(), spec.uses_thumb());
            self.specs.borrow_mut().push(spec.clone());
            let kind = if *spec == MediaSpec::Photo {
                "photo"
            } else {
                "doc"
            };
            self.calls
                .borrow_mut()
                .push(format!("media#{import_id} {file_name} file{file} {kind}"));
            if let Some(error) = self.media_errors.borrow_mut().pop_front() {
                return Err(error);
            }
            if self.reject_media.borrow().contains(spec) {
                return Err(rpc(400, "MEDIA_INVALID", None));
            }
            Ok(())
        }
        async fn start_import(&self, _peer: &Self::Peer, import_id: i64) -> Result<bool, ApiError> {
            self.calls.borrow_mut().push(format!("start#{import_id}"));
            self.start_results
                .borrow_mut()
                .pop_front()
                .unwrap_or(Ok(true))
        }
        async fn sleep(&self, duration: Duration) {
            self.sleeps.borrow_mut().push(duration);
        }
    }

    fn setup() -> (tempfile::TempDir, ExportRoot, Batch) {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("photos")).unwrap();
        fs::write(dir.path().join("photos/a.jpg"), b"JPEGDATA").unwrap();
        fs::write(dir.path().join("photos/b.jpg"), b"MORE").unwrap();
        let root = ExportRoot::open(dir.path()).unwrap();
        let message = |secs: i64, path: &str| Message {
            id: None,
            timestamp: Utc.timestamp_opt(secs, 0).unwrap(),
            sender: "Bob".to_string(),
            forwarded_from: None,
            reply_to: None,
            text: "hi".to_string(),
            attachment: Some(Attachment {
                kind: MediaKind::Photo,
                path: Some(path.to_string()),
                original_name: None,
                duration_secs: None,
                ..Attachment::default()
            }),
        };
        let chat = Chat {
            title: None,
            format: ExportFormat::Html,
            messages: vec![
                message(1_545_902_910, "photos/a.jpg"),
                message(1_545_902_920, "photos/b.jpg"),
            ],
            warnings: vec![],
            skipped_service: 0,
        };
        let mut plan = render(&chat, &root, &test_options()).unwrap();
        assert_eq!(plan.batches.len(), 1);
        let batch = plan.batches.remove(0);
        (dir, root, batch)
    }

    async fn run_default(mock: &Mock, batch: &Batch, root: &ExportRoot) -> Result<(), ImportError> {
        run(mock, &"peer", batch, root, &RunOptions::default(), |_| {}).await
    }

    fn started(mock: &Mock) -> usize {
        mock.calls
            .borrow()
            .iter()
            .filter(|c| c.starts_with("start"))
            .count()
    }

    #[tokio::test]
    async fn uploads_everything_in_order() {
        let (_dir, root, batch) = setup();
        let mock = Mock::default();
        let mut events = Vec::new();
        run(&mock, &"peer", &batch, &root, &RunOptions::default(), |p| {
            events.push(p)
        })
        .await
        .unwrap();
        let uploads = mock.uploads.borrow();
        assert_eq!(uploads[0].0, CHAT_FILE_NAME);
        assert_eq!(uploads[0].1, batch.chat_txt.as_bytes());
        assert_eq!(uploads[1].1, b"JPEGDATA");
        assert_eq!(uploads[2].1, b"MORE");
        assert_eq!(
            *mock.calls.borrow(),
            [
                "init peer file0 media2",
                "media#1 00000001-PHOTO-2018-12-27-09-28-30.jpg file1 photo",
                "media#1 00000002-PHOTO-2018-12-27-09-28-40.jpg file2 photo",
                "start#1",
            ]
        );
        assert_eq!(
            events.first(),
            Some(&Progress::ChatFile {
                bytes: batch.chat_txt.len() as u64
            })
        );
        assert_eq!(events.last(), Some(&Progress::Starting));
        assert!(mock.sleeps.borrow().is_empty());
    }

    #[tokio::test]
    async fn waits_while_previous_import_is_processed() {
        let (_dir, root, batch) = setup();
        let mock = Mock::default();
        mock.init_errors.borrow_mut().extend([
            rpc(406, "PREVIOUS_CHAT_IMPORT_ACTIVE_WAIT_MIN", Some(2)),
            rpc(420, "FLOOD_WAIT", Some(100)),
        ]);
        let mut events = Vec::new();
        run(&mock, &"peer", &batch, &root, &RunOptions::default(), |p| {
            events.push(p)
        })
        .await
        .unwrap();
        assert_eq!(
            *mock.sleeps.borrow(),
            [Duration::from_secs(135), Duration::from_secs(105)]
        );
        assert!(events.contains(&Progress::Waiting { seconds: 135 }));
        assert_eq!(started(&mock), 1);
        // The chat file is uploaded afresh for every attempt.
        assert_eq!(
            mock.uploads
                .borrow()
                .iter()
                .filter(|(n, _)| n == CHAT_FILE_NAME)
                .count(),
            3
        );
    }

    #[tokio::test]
    async fn gives_up_after_max_waits() {
        let (_dir, root, batch) = setup();
        let mock = Mock::default();
        for _ in 0..5 {
            mock.init_errors.borrow_mut().push_back(rpc(
                406,
                "PREVIOUS_CHAT_IMPORT_ACTIVE_WAIT_MIN",
                Some(1),
            ));
        }
        let options = RunOptions {
            max_waits: 3,
            ..RunOptions::default()
        };
        let err = run(&mock, &"peer", &batch, &root, &options, |_| {})
            .await
            .unwrap_err();
        assert!(matches!(err, ImportError::Api { .. }));
        assert!(!err.is_retryable());
        assert_eq!(mock.sleeps.borrow().len(), 3);
        assert_eq!(started(&mock), 0);
    }

    #[tokio::test]
    async fn retries_whole_batch_after_transient_failure() {
        let (_dir, root, batch) = setup();
        let mock = Mock::default();
        mock.media_errors.borrow_mut().extend([
            ApiError::Network("connection reset".into()),
            rpc(400, "IMPORT_ID_INVALID", None),
        ]);
        let mut events = Vec::new();
        run(&mock, &"peer", &batch, &root, &RunOptions::default(), |p| {
            events.push(p)
        })
        .await
        .unwrap();
        let retries = events
            .iter()
            .filter(|e| matches!(e, Progress::Retrying { .. }))
            .count();
        assert_eq!(retries, 2);
        // Each attempt is a fresh import; only the last one is started.
        let calls = mock.calls.borrow();
        assert_eq!(calls.iter().filter(|c| c.starts_with("init")).count(), 3);
        assert_eq!(*calls.last().unwrap(), "start#3");
        assert_eq!(started(&mock), 1);
    }

    #[tokio::test]
    async fn stops_after_max_attempts() {
        let (_dir, root, batch) = setup();
        let mock = Mock::default();
        for _ in 0..3 {
            mock.media_errors
                .borrow_mut()
                .push_back(ApiError::Network("down".into()));
        }
        let err = run_default(&mock, &batch, &root).await.unwrap_err();
        assert!(err.is_retryable());
        assert_eq!(started(&mock), 0);
    }

    #[tokio::test]
    async fn uncertain_start_is_never_retried() {
        let (_dir, root, batch) = setup();
        let mock = Mock::default();
        mock.start_results
            .borrow_mut()
            .push_back(Err(ApiError::Network("timeout".into())));
        let err = run_default(&mock, &batch, &root).await.unwrap_err();
        assert!(matches!(err, ImportError::StartUncertain { .. }));
        assert_eq!(started(&mock), 1);
    }

    #[tokio::test]
    async fn falls_back_to_plain_document() {
        let (_dir, root, batch) = setup();
        let mock = Mock::default();
        mock.reject_media.borrow_mut().push(MediaSpec::Photo);
        run_default(&mock, &batch, &root).await.unwrap();
        let calls = mock.calls.borrow();
        assert_eq!(calls.len(), 6);
        assert!(calls[1].ends_with("photo") && calls[2].ends_with("doc"));
    }

    #[tokio::test]
    async fn fails_when_fallback_also_rejected() {
        let (_dir, root, batch) = setup();
        let mock = Mock::default();
        mock.reject_media.borrow_mut().push(MediaSpec::Photo);
        for spec in MediaSpec::candidates(&batch.media[0]).into_iter().skip(1) {
            mock.reject_media.borrow_mut().push(spec);
        }
        let err = run_default(&mock, &batch, &root).await.unwrap_err();
        assert!(matches!(err, ImportError::Api { .. }));
        // Never started: nothing becomes visible.
        assert_eq!(started(&mock), 0);
    }

    #[tokio::test]
    async fn refuses_files_swapped_after_planning() {
        let (dir, root, batch) = setup();
        fs::remove_file(dir.path().join("photos/b.jpg")).unwrap();
        fs::write(dir.path().join("photos/b.jpg"), b"EVIL").unwrap();
        let mock = Mock::default();
        let err = run_default(&mock, &batch, &root).await.unwrap_err();
        assert!(matches!(
            err,
            ImportError::Local(crate::Error::UnsafePath { .. })
        ));
        assert!(!err.is_retryable());
        assert_eq!(started(&mock), 0);
        assert!(!mock.uploads.borrow().iter().any(|(_, d)| d == b"EVIL"));
    }

    #[tokio::test]
    async fn reports_unconfirmed_start() {
        let (_dir, root, batch) = setup();
        let mock = Mock::default();
        mock.start_results.borrow_mut().push_back(Ok(false));
        assert!(matches!(
            run_default(&mock, &batch, &root).await,
            Err(ImportError::NotStarted)
        ));
    }

    #[test]
    fn error_explanations() {
        let e = rpc(406, "PREVIOUS_CHAT_IMPORT_ACTIVE_WAIT_MIN", Some(5));
        assert!(e.to_string().contains("Wait 5 minute"));
        assert!(e.is("PREVIOUS_CHAT_IMPORT_ACTIVE_WAIT_MIN"));
        assert!(ApiError::Network("x".into()).explanation().is_none());
    }
}
