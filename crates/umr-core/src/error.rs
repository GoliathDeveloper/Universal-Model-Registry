//! Shared error types.

use thiserror::Error;

/// Result alias used across the UMR workspace.
pub type Result<T> = std::result::Result<T, Error>;

/// Errors that can surface while loading, validating or transforming the registry.
#[derive(Debug, Error)]
pub enum Error {
    /// A file could not be read from disk.
    #[error("io error for {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },

    /// The registry content was not valid JSON / JSONC.
    #[error("failed to parse JSONC: {0}")]
    Parse(String),

    /// The parsed content was not a valid registry (schema / validation failure).
    #[error("registry validation failed:\n{0}")]
    Validation(String),

    /// The registry referenced a secret or id that does not exist.
    #[error("referential integrity error: {0}")]
    Referential(String),

    /// An operational failure unrelated to registry content: a live health
    /// check, discovery or transport error (spec §12, Milestone 2).
    #[error("operational error: {0}")]
    Operational(String),

    /// The requested id already exists; creation was rejected.
    #[error("duplicate id: {0}")]
    DuplicateId(String),

    /// A provider/model/agent id is missing or malformed.
    #[error("invalid id '{id}': ids must match {pattern}")]
    InvalidId { id: String, pattern: String },

    /// A value was required but the registry stored `unknown` / null.
    #[error("value is unknown: {0}")]
    Unknown(String),
}

impl Error {
    /// Build an [`Error::Io`] with a friendly path.
    pub fn io(path: impl Into<String>, source: std::io::Error) -> Self {
        Error::Io {
            path: path.into(),
            source,
        }
    }

    /// Build an [`Error::Validation`] from a formatted list of messages.
    pub fn validation(messages: impl std::fmt::Display) -> Self {
        Error::Validation(messages.to_string())
    }

    /// Build an [`Error::InvalidId`].
    pub fn invalid_id(id: impl Into<String>, pattern: impl Into<String>) -> Self {
        Error::InvalidId {
            id: id.into(),
            pattern: pattern.into(),
        }
    }

    /// Build an [`Error::Operational`] for runtime/transport failures.
    pub fn operational(message: impl Into<String>) -> Self {
        Error::Operational(message.into())
    }
}
