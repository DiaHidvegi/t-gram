//! Re-import a chat that was exported from Telegram (Telegram Desktop's
//! "Export chat history", HTML or JSON) back into Telegram.
//!
//! Telegram's [history import API](https://core.telegram.org/api/import) only
//! understands exports from other messengers (WhatsApp, LINE, KakaoTalk). This
//! crate converts a Telegram export into WhatsApp's iOS text format plus a set
//! of media files, then drives the import API with them.
//!
//! The pipeline is:
//!
//! 1. [`export::load`] parses the export directory (untrusted input) into a
//!    [`model::Chat`]. Every file access goes through [`safe_fs::ExportRoot`],
//!    which refuses anything outside the export directory, symlinks, and
//!    non-regular files.
//! 2. [`whatsapp::render`] turns the chat into the text file Telegram's server
//!    parses, neutralising message text that would otherwise be interpreted as
//!    a new message or an attachment, and plans the media uploads.
//! 3. [`import::run`] performs the upload through any [`import::ImportApi`]
//!    implementation; [`telegram`] provides the real one (MTProto via grammers).
//!
//! Steps 1–2 are fully offline.

#![forbid(unsafe_code)]

pub mod error;
pub mod export;
pub mod import;
pub mod limits;
pub mod model;
pub mod pack;
pub mod probe;
pub mod safe_fs;
pub mod sanitize;
pub mod telegram;
pub mod whatsapp;

pub use error::{Error, Result};
