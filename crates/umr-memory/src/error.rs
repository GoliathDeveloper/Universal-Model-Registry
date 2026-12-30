//! Errors for the Stage 1 ArcadeDB HTTP integration.

use thiserror::Error;

/// Stage 1 ArcadeDB integration error. Messages never contain credentials.
#[derive(Debug, Error)]
pub enum MemoryError {
    /// `settings.arcadedb.enabled` is false (no network calls are made).
    #[error("ArcadeDB is disabled in settings.arcadedb")]
    Disabled,
    /// `settings.arcadedb` failed validation.
    #[error("invalid settings.arcadedb: {0}")]
    Config(String),
    /// The configured `password_ref` could not be resolved.
    #[error("ArcadeDB secret resolution failed: {0}")]
    Secret(String),
    /// ArcadeDB could not be reached (connection refused/reset, etc.).
    #[error("ArcadeDB unreachable: {0}")]
    Unreachable(String),
    /// The request timed out.
    #[error("ArcadeDB request timed out: {0}")]
    Timeout(String),
    /// ArcadeDB rejected the configured credentials.
    #[error("ArcadeDB authentication failed")]
    AuthFailed,
    /// The configured database does not exist.
    #[error("ArcadeDB database '{0}' does not exist")]
    DatabaseMissing(String),
    /// ArcadeDB returned a non-success HTTP status.
    #[error("ArcadeDB error (HTTP {status}): {message}")]
    Http {
        /// HTTP status code.
        status: u16,
        /// Redacted/truncated server message.
        message: String,
    },
    /// ArcadeDB returned a malformed response.
    #[error("ArcadeDB protocol error: {0}")]
    Protocol(String),
    /// Local I/O failure.
    #[error("I/O error: {0}")]
    Io(String),
    /// Invalid input or usage.
    #[error("validation error: {0}")]
    Validation(String),
}

impl MemoryError {
    /// Short machine-readable state/code for API/CLI mapping.
    pub fn code(&self) -> &'static str {
        match self {
            MemoryError::Disabled => "disabled",
            MemoryError::Config(_) => "config-error",
            MemoryError::Secret(_) => "secret-error",
            MemoryError::Unreachable(_) => "server-unreachable",
            MemoryError::Timeout(_) => "timeout",
            MemoryError::AuthFailed => "auth-failed",
            MemoryError::DatabaseMissing(_) => "db-missing",
            MemoryError::Http { .. } => "http-error",
            MemoryError::Protocol(_) => "protocol-error",
            MemoryError::Io(_) => "io-error",
            MemoryError::Validation(_) => "validation-error",
        }
    }
}
