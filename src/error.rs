use std::error::Error;
use std::fmt;

/// Category of a [`GithubError`]. Each kind maps to one POSIX errno.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorKind {
    /// The repository, ref, subdirectory, or path does not exist (`ENOENT`).
    NotFound,
    /// A path component is a file (`ENOTDIR`).
    NotADirectory,
    /// The operation needs a file and found a directory (`EISDIR`).
    IsADirectory,
    /// GitHub rejected the credentials, or the mount is read-only (`EACCES`).
    PermissionDenied,
    /// An exclusive create named an existing path (`EEXIST`).
    AlreadyExists,
    /// The path, open mode, or configuration is invalid (`EINVAL`).
    InvalidInput,
    /// The file handle is unknown or not writable (`EBADF`).
    BadHandle,
    /// GitHub's rate limit outlasted the retry budget (`EIO`).
    RateLimited,
    /// A blob body did not hash to its SHA (`EIO`).
    Integrity,
    /// The request failed before GitHub answered (`EIO`).
    Transport,
    /// GitHub answered with an unexpected status or body (`EIO`).
    InvalidResponse,
    /// A tree entry cannot be represented and was skipped. Reported only
    /// through the error hook.
    UnsupportedEntry,
}

/// Error from a GitHub mount, carrying the HTTP detail an errno drops.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GithubError {
    kind: ErrorKind,
    status: Option<u16>,
    message: String,
}

impl GithubError {
    /// Creates an error of `kind` with a human-readable message.
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            status: None,
            message: message.into(),
        }
    }

    pub(crate) fn with_status(mut self, status: u16) -> Self {
        self.status = Some(status);
        self
    }

    /// Returns the error category.
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// Returns the HTTP status GitHub answered with, when there was one.
    pub fn status(&self) -> Option<u16> {
        self.status
    }

    /// Returns the human-readable message.
    pub fn message(&self) -> &str {
        &self.message
    }

    /// Returns the symbolic errno name for this error.
    pub fn errno_name(&self) -> &'static str {
        match self.kind {
            ErrorKind::NotFound => "ENOENT",
            ErrorKind::NotADirectory => "ENOTDIR",
            ErrorKind::IsADirectory => "EISDIR",
            ErrorKind::PermissionDenied => "EACCES",
            ErrorKind::AlreadyExists => "EEXIST",
            ErrorKind::InvalidInput => "EINVAL",
            ErrorKind::BadHandle => "EBADF",
            ErrorKind::RateLimited
            | ErrorKind::Integrity
            | ErrorKind::Transport
            | ErrorKind::InvalidResponse
            | ErrorKind::UnsupportedEntry => "EIO",
        }
    }

    /// Returns the tinysandbox errno for this error.
    #[cfg(feature = "tinysandbox")]
    pub fn errno(&self) -> tinysandbox::vfs::Errno {
        use tinysandbox::vfs::Errno;
        match self.kind {
            ErrorKind::NotFound => Errno::ENOENT,
            ErrorKind::NotADirectory => Errno::ENOTDIR,
            ErrorKind::IsADirectory => Errno::EISDIR,
            ErrorKind::PermissionDenied => Errno::EACCES,
            ErrorKind::AlreadyExists => Errno::EEXIST,
            ErrorKind::InvalidInput => Errno::EINVAL,
            ErrorKind::BadHandle => Errno::EBADF,
            ErrorKind::RateLimited
            | ErrorKind::Integrity
            | ErrorKind::Transport
            | ErrorKind::InvalidResponse
            | ErrorKind::UnsupportedEntry => Errno::EIO,
        }
    }
}

impl fmt::Display for GithubError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.status {
            Some(status) => write!(f, "{} (HTTP {status}): {}", self.errno_name(), self.message),
            None => write!(f, "{}: {}", self.errno_name(), self.message),
        }
    }
}

impl Error for GithubError {}

#[cfg(feature = "tinysandbox")]
impl From<GithubError> for tinysandbox::vfs::VfsError {
    fn from(error: GithubError) -> Self {
        Self::new(error.errno())
    }
}

/// Result type for GitHub mount operations.
pub type GithubResult<T> = Result<T, GithubError>;
