use std::io;
use std::path::PathBuf;

use crate::ObjectId;

pub type Result<T, E = Error> = std::result::Result<T, E>;

/// Errors produced by the engine. [`Error::kind`] gives a stable,
/// machine-readable classification.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("{op} {}: {source}", path.display())]
    Io {
        op: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("invalid manifest: {0}")]
    InvalidManifest(String),
    #[error("invalid path {path:?}: {reason}")]
    InvalidPath { path: String, reason: String },
    #[error("object {0} is not available")]
    MissingObject(ObjectId),
    #[error("object {id} failed verification: {reason}")]
    CorruptObject { id: ObjectId, reason: String },
    /// Content failed verification where no single object is named, as
    /// when a peer reports that what it received did not verify.
    #[error("integrity check failed: {0}")]
    Integrity(String),
    #[error("snapshot not found: {0}")]
    SnapshotNotFound(String),
    #[error("resource limit exceeded: {0}")]
    LimitExceeded(String),
    #[error("unsupported: {0}")]
    Unsupported(String),
    #[error("signature verification failed: {0}")]
    Signature(String),
    /// A transport or peer refused access: an SSH login or host key, an HTTP
    /// 401 or 403, or an authentication error reported by the peer.
    #[error("authentication failed: {0}")]
    Authentication(String),
    #[error("invalid snapshot bundle: {0}")]
    InvalidBundle(String),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("transport failure: {0}")]
    Transport(String),
    #[error("{0}")]
    Conflict(String),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("operation cancelled")]
    Cancelled,
    /// A server-side activation hook failed, timed out or could not start.
    #[error("{0}")]
    Hook(String),
}

/// Coarse error classes for exit codes, bindings and retry decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    Io,
    InvalidInput,
    NotFound,
    Integrity,
    Limit,
    Unsupported,
    Authentication,
    Protocol,
    Transport,
    Conflict,
    Cancelled,
    Hook,
}

impl ErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ErrorKind::Io => "io",
            ErrorKind::InvalidInput => "invalid_input",
            ErrorKind::NotFound => "not_found",
            ErrorKind::Integrity => "integrity",
            ErrorKind::Limit => "limit",
            ErrorKind::Unsupported => "unsupported",
            ErrorKind::Authentication => "authentication",
            ErrorKind::Protocol => "protocol",
            ErrorKind::Transport => "transport",
            ErrorKind::Conflict => "conflict",
            ErrorKind::Cancelled => "cancelled",
            ErrorKind::Hook => "hook",
        }
    }
}

impl Error {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Error::Io { source, .. } if source.kind() == io::ErrorKind::NotFound => ErrorKind::NotFound,
            Error::Io { .. } => ErrorKind::Io,
            Error::InvalidManifest(_)
            | Error::InvalidPath { .. }
            | Error::InvalidBundle(_)
            | Error::InvalidArgument(_) => ErrorKind::InvalidInput,
            Error::MissingObject(_) | Error::SnapshotNotFound(_) => ErrorKind::NotFound,
            Error::CorruptObject { .. } | Error::Integrity(_) => ErrorKind::Integrity,
            Error::LimitExceeded(_) => ErrorKind::Limit,
            Error::Unsupported(_) => ErrorKind::Unsupported,
            Error::Signature(_) | Error::Authentication(_) => ErrorKind::Authentication,
            Error::Protocol(_) => ErrorKind::Protocol,
            Error::Transport(_) => ErrorKind::Transport,
            Error::Conflict(_) => ErrorKind::Conflict,
            Error::Cancelled => ErrorKind::Cancelled,
            Error::Hook(_) => ErrorKind::Hook,
        }
    }

    /// Whether retrying the same operation may succeed without user action.
    pub fn is_transient(&self) -> bool {
        match self {
            Error::Transport(_) => true,
            Error::Io { source, .. } => matches!(
                source.kind(),
                io::ErrorKind::Interrupted
                    | io::ErrorKind::TimedOut
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::UnexpectedEof
            ),
            _ => false,
        }
    }

    pub(crate) fn io(op: &'static str, path: impl Into<PathBuf>) -> impl FnOnce(io::Error) -> Error {
        let path = path.into();
        move |source| Error::Io { op, path, source }
    }
}
