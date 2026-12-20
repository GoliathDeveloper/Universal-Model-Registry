//! Adapter error types.

use thiserror::Error;

/// Errors returned by adapter operations.
#[derive(Debug, Error)]
pub enum AdapterError {
    /// The agent is not installed on this machine.
    #[error("agent not found")]
    NotInstalled,

    /// A configuration file could not be read.
    #[error("io error for {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },

    /// The configuration could not be parsed.
    #[error("failed to parse configuration: {0}")]
    Parse(String),

    /// The requested capability is not supported by this adapter.
    #[error("capability not supported: {0}")]
    UnsupportedCapability(String),

    /// A sync plan contains conflicts that must be resolved first.
    #[error("unresolved conflicts:\n{0}")]
    Conflicts(String),

    /// The sync could not be applied.
    #[error("sync failed: {0}")]
    SyncFailed(String),

    /// A rollback could not be performed.
    #[error("rollback failed: {0}")]
    RollbackFailed(String),
}

impl AdapterError {
    /// Build an [`AdapterError::Io`].
    pub fn io(path: impl Into<String>, source: std::io::Error) -> Self {
        AdapterError::Io {
            path: path.into(),
            source,
        }
    }
}

/// Convenient result alias.
pub type AdapterResult<T> = std::result::Result<T, AdapterError>;
