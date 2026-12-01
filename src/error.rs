//! Error type for the offline parts of the pipeline (parsing, rendering,
//! file access). Network errors live in [`crate::import::ApiError`].

use std::io;

/// Result alias using [`Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Errors produced while reading or converting an export.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// A path referenced by the export (or the export directory itself) was
    /// rejected for safety reasons. This usually means the export was
    /// tampered with; the whole operation is aborted.
    #[error("unsafe path rejected ({reason}): {path}")]
    UnsafePath {
        /// The offending path, already sanitised for display.
        path: String,
        /// Why it was rejected.
        reason: &'static str,
    },

    /// A file exceeded a hard size limit.
    #[error("{what} is too large ({size} bytes, limit {limit} bytes)")]
    TooLarge {
        /// What was being read.
        what: String,
        /// Its size.
        size: u64,
        /// The applicable limit.
        limit: u64,
    },

    /// The export directory does not look like a Telegram chat export.
    #[error("not a Telegram chat export: {0}")]
    NotAnExport(String),

    /// The export is structurally invalid.
    #[error("invalid export: {0}")]
    InvalidExport(String),

    /// The export contains nothing that can be imported.
    #[error("nothing to import: {0}")]
    Empty(String),

    /// Invalid user-supplied option.
    #[error("invalid option: {0}")]
    InvalidOption(String),

    /// I/O error with context. The underlying error is the `source`, so
    /// error chains print it once.
    #[error("{context}")]
    Io {
        /// What was being done.
        context: String,
        /// The underlying error.
        #[source]
        source: io::Error,
    },
}

impl Error {
    pub(crate) fn io(context: impl Into<String>, source: io::Error) -> Self {
        Error::Io {
            context: context.into(),
            source,
        }
    }

    pub(crate) fn unsafe_path(path: &str, reason: &'static str) -> Self {
        Error::UnsafePath {
            path: crate::sanitize::for_terminal(path, 200),
            reason,
        }
    }
}
