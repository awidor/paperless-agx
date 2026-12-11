use std::{error::Error, fmt};

/// Why a command failed. It decides the exit code and which advice fits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FailureKind {
    /// The command line asks for something that cannot work, such as `--from` after `--to`.
    Usage,
    /// Nothing answers at the server's address.
    Unreachable,
    /// The server sent nothing for longer than the timeout.
    TimedOut,
    /// The server refused the request with this HTTP status.
    Http(u16),
    /// The answer is not what a Paperless AGX server sends.
    Protocol,
    /// The search agent reported that it could not finish.
    Agent,
    /// The request names a sender or page the archive does not have.
    NotInArchive,
}

/// A failed command: what went wrong and, where agx knows it, what to do next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    kind: FailureKind,
    message: String,
    hint: Option<String>,
}

impl Failure {
    pub(crate) fn new(kind: FailureKind, message: String) -> Self {
        Self {
            kind,
            message,
            hint: None,
        }
    }

    pub(crate) fn with_hint(mut self, hint: &str) -> Self {
        self.hint = Some(hint.to_owned());
        self
    }

    #[must_use]
    pub fn kind(&self) -> FailureKind {
        self.kind
    }

    /// What went wrong, as one line without a trailing period.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// What the caller can do about it, as full sentences.
    #[must_use]
    pub fn hint(&self) -> Option<&str> {
        self.hint.as_deref()
    }

    /// 2 for a command line that cannot work, 1 for everything else.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        match self.kind {
            FailureKind::Usage => 2,
            _ => 1,
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for Failure {}
