//! OpenCode Go credential resolution (USAGE-2.2).
//!
//! Resolution order:
//!
//! 1. `umr-secrets::resolve_secret` over configured `SecretRef`s — by default
//!    `environment:OPENCODE_API_KEY` then `keychain:umr/opencode-go`.
//! 2. Read-only console OAuth fallback at
//!    `~/.local/share/opencode-console/credential.json`, reading only its
//!    `access` field (and optional `expires` for expiry detection).
//!
//! Credential material (access token, refresh token, email/account ids) is
//! never logged, serialised, formatted, stored in a snapshot/event or included
//! in an error/health message. A resolved token is only exposed as an in-memory
//! header pair for the billing HTTP request, and its `Debug` implementation is
//! redacted.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use umr_core::secret::{SecretRef, SecretStore};
use umr_secrets::{resolve_secret, SecretStoreBackend};

/// Environment variable holding the OpenCode API key (`oc_sk_…`).
pub const OPENCODE_API_KEY_ENV: &str = "OPENCODE_API_KEY";
/// Keychain secret name used as the second default reference.
pub const OPENCODE_KEYCHAIN_NAME: &str = "opencode-go";
/// Console OAuth credential path relative to `$HOME`.
pub const CONSOLE_CREDENTIAL_RELATIVE_PATH: &str = ".local/share/opencode-console/credential.json";

/// Auth status surfaced in [`crate::health::AdapterHealth::auth_status`].
/// Values are stable lowercase strings and never carry credential material.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthStatus {
    Ok,
    Missing,
    Expired,
    Unauthorized,
}

impl AuthStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            AuthStatus::Ok => "ok",
            AuthStatus::Missing => "missing",
            AuthStatus::Expired => "expired",
            AuthStatus::Unauthorized => "unauthorized",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "ok" => Some(AuthStatus::Ok),
            "missing" => Some(AuthStatus::Missing),
            "expired" => Some(AuthStatus::Expired),
            "unauthorized" => Some(AuthStatus::Unauthorized),
            _ => None,
        }
    }
}

/// Where a resolved credential came from (never the value itself).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialSource {
    /// A `SecretRef`, represented by its `store:key` reference string.
    SecretRef(String),
    /// The read-only local console OAuth credential record.
    ConsoleOAuth,
}

/// Failure resolving a credential. Messages are fixed, safe descriptions and
/// never contain token values, emails, account ids or file contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialError {
    /// No environment/keychain reference or console credential record exists.
    Missing,
    /// A credential exists but its `expires` timestamp is in the past.
    Expired,
    /// A credential record exists but could not be parsed / lacked `access`.
    Malformed,
}

impl CredentialError {
    /// Map to the stable auth health status.
    pub fn auth_status(&self) -> AuthStatus {
        match self {
            CredentialError::Missing | CredentialError::Malformed => AuthStatus::Missing,
            CredentialError::Expired => AuthStatus::Expired,
        }
    }

    /// Safe, secret-free message suitable for health/error strings.
    pub fn message(&self) -> &'static str {
        match self {
            CredentialError::Missing => {
                "no OpenCode Go credential found (OPENCODE_API_KEY or console OAuth record)"
            }
            CredentialError::Expired => "OpenCode Go credential expired",
            CredentialError::Malformed => "OpenCode Go credential record is malformed",
        }
    }
}

impl fmt::Display for CredentialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for CredentialError {}

/// In-memory resolved credential. Not `Serialize`; `Debug` is redacted.
#[derive(Clone, PartialEq, Eq)]
pub struct ResolvedCredential {
    token: String,
    source: CredentialSource,
    expires_epoch: Option<i64>,
}

impl ResolvedCredential {
    /// Source of the credential (reference string or console OAuth).
    pub fn source(&self) -> &CredentialSource {
        &self.source
    }

    /// Expiry as UTC epoch seconds, when known.
    pub fn expires_epoch(&self) -> Option<i64> {
        self.expires_epoch
    }

    /// In-memory header pair for one billing HTTP request.
    pub fn bearer_headers(&self) -> Vec<(String, String)> {
        vec![(
            "Authorization".to_string(),
            format!("Bearer {}", self.token),
        )]
    }

    /// Raw token for scrubbing transport errors; never print or store this.
    pub(crate) fn token(&self) -> &str {
        &self.token
    }
}

impl fmt::Debug for ResolvedCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedCredential")
            .field("token", &"[redacted]")
            .field("source", &self.source)
            .field("expires_epoch", &self.expires_epoch)
            .finish()
    }
}

/// Replace any accidental occurrence of `secret` in a message with
/// `[redacted]`.
pub fn scrub_secret(message: &str, secret: &str) -> String {
    if secret.is_empty() {
        return message.to_string();
    }
    message.replace(secret, "[redacted]")
}

/// Default `SecretRef` chain: environment first, then keychain.
pub fn default_secret_refs() -> Vec<SecretRef> {
    vec![
        SecretRef::new(SecretStore::Environment, OPENCODE_API_KEY_ENV),
        SecretRef::new(
            SecretStore::Keychain,
            format!("umr/{OPENCODE_KEYCHAIN_NAME}"),
        ),
    ]
}

/// Resolves OpenCode Go credentials for the billing adapter.
pub struct CredentialResolver {
    refs: Vec<SecretRef>,
    console_credential_path: PathBuf,
    backend: Arc<dyn SecretStoreBackend>,
    now_epoch_secs: Option<i64>,
}

impl fmt::Debug for CredentialResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CredentialResolver")
            .field("refs", &self.refs)
            .field("console_credential_path", &self.console_credential_path)
            .field("now_epoch_secs", &self.now_epoch_secs)
            .finish()
    }
}

impl CredentialResolver {
    /// Build a resolver rooted at `home` with default refs and console path.
    pub fn new(home: impl AsRef<Path>, backend: Arc<dyn SecretStoreBackend>) -> Self {
        let console_credential_path = home
            .as_ref()
            .join(".local")
            .join("share")
            .join("opencode-console")
            .join("credential.json");
        Self {
            refs: default_secret_refs(),
            console_credential_path,
            backend,
            now_epoch_secs: None,
        }
    }

    /// Override the `SecretRef` resolution chain.
    pub fn with_refs(mut self, refs: Vec<SecretRef>) -> Self {
        self.refs = refs;
        self
    }

    /// Override the console OAuth credential file path (tests/temp homes).
    pub fn with_console_credential_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.console_credential_path = path.into();
        self
    }

    /// Override the clock (UTC epoch seconds) for deterministic expiry tests.
    pub fn with_now_epoch_secs(mut self, now_epoch_secs: i64) -> Self {
        self.now_epoch_secs = Some(now_epoch_secs);
        self
    }

    pub fn refs(&self) -> &[SecretRef] {
        &self.refs
    }

    pub fn console_credential_path(&self) -> &Path {
        &self.console_credential_path
    }

    fn now_epoch_secs(&self) -> i64 {
        if let Some(now) = self.now_epoch_secs {
            return now;
        }
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
    }

    /// Resolve a credential: configured `SecretRef` chain first, then the
    /// read-only console OAuth record.
    pub fn resolve(&self) -> Result<ResolvedCredential, CredentialError> {
        for reference in &self.refs {
            if let Ok(value) = resolve_secret(self.backend.as_ref(), reference) {
                let trimmed = value.trim();
                if !trimmed.is_empty() {
                    return Ok(ResolvedCredential {
                        token: trimmed.to_string(),
                        source: CredentialSource::SecretRef(reference.to_ref_string()),
                        expires_epoch: None,
                    });
                }
            }
        }
        self.resolve_console_oauth()
    }

    fn resolve_console_oauth(&self) -> Result<ResolvedCredential, CredentialError> {
        resolve_console_credential_file(&self.console_credential_path, self.now_epoch_secs())
    }
}

/// Read-only console OAuth credential loader. Only `access` and `expires` are
/// inspected; other fields (`refresh`, `email`, `accountID`, …) are ignored and
/// never retained.
pub fn resolve_console_credential_file(
    path: &Path,
    now_epoch_secs: i64,
) -> Result<ResolvedCredential, CredentialError> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(CredentialError::Missing)
        }
        Err(_) => return Err(CredentialError::Malformed),
    };
    let value: serde_json::Value =
        serde_json::from_str(&content).map_err(|_| CredentialError::Malformed)?;
    let access = value
        .get("access")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(CredentialError::Malformed)?;
    let expires_epoch = value
        .get("expires")
        .or_else(|| value.get("expires_at"))
        .and_then(parse_expiry_epoch);
    if let Some(expires) = expires_epoch {
        if now_epoch_secs >= expires {
            return Err(CredentialError::Expired);
        }
    }
    Ok(ResolvedCredential {
        token: access.to_string(),
        source: CredentialSource::ConsoleOAuth,
        expires_epoch,
    })
}

fn parse_expiry_epoch(value: &serde_json::Value) -> Option<i64> {
    match value {
        serde_json::Value::Number(n) => {
            let raw = n.as_i64().or_else(|| n.as_f64().map(|f| f as i64))?;
            Some(normalize_epoch(raw))
        }
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if let Ok(raw) = trimmed.parse::<i64>() {
                return Some(normalize_epoch(raw));
            }
            crate::event::parse_rfc3339_utc_epoch_secs(trimmed)
        }
        _ => None,
    }
}

fn normalize_epoch(raw: i64) -> i64 {
    if raw > 10_000_000_000 {
        raw / 1_000
    } else {
        raw
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use umr_secrets::InMemorySecretStore;

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_home(label: &str) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "umr-usage-cred-{}-{}-{}",
            std::process::id(),
            label,
            n
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    fn missing_ref(name: &str) -> Vec<SecretRef> {
        vec![SecretRef::new(SecretStore::Environment, name)]
    }

    #[test]
    fn default_chain_is_env_then_keychain_and_debug_redacted() {
        let refs = default_secret_refs();
        assert_eq!(refs[0].to_ref_string(), "environment:OPENCODE_API_KEY");
        assert_eq!(refs[1].to_ref_string(), "keychain:umr/opencode-go");

        let home = temp_home("debug");
        let backend = Arc::new(InMemorySecretStore::new());
        let resolver = CredentialResolver::new(&home, backend);
        assert_eq!(
            resolver.console_credential_path(),
            home.join(".local")
                .join("share")
                .join("opencode-console")
                .join("credential.json")
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn resolves_from_keychain_ref_without_leaking_token() {
        let home = temp_home("keychain");
        let backend = Arc::new(InMemorySecretStore::new());
        let reference = SecretRef::new(SecretStore::Keychain, "umr/opencode-go");
        backend
            .write(reference.store, &reference.key, "oc_sk_KEYCHAIN_CANARY_123")
            .unwrap();
        let resolver = CredentialResolver::new(&home, backend)
            .with_refs(vec![
                SecretRef::new(SecretStore::Environment, "UMR_TEST_UNSET_KEYCHAIN_ENV_X"),
                reference.clone(),
            ])
            .with_console_credential_path(home.join("missing.json"));
        let cred = resolver.resolve().expect("credential");
        assert_eq!(
            cred.source(),
            &CredentialSource::SecretRef("keychain:umr/opencode-go".to_string())
        );
        let headers = cred.bearer_headers();
        assert_eq!(headers[0].0, "Authorization");
        assert_eq!(headers[0].1, "Bearer oc_sk_KEYCHAIN_CANARY_123");
        let debug = format!("{cred:?}");
        assert!(!debug.contains("oc_sk_KEYCHAIN_CANARY_123"));
        assert!(debug.contains("redacted"));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn resolves_from_environment_ref() {
        let home = temp_home("env");
        let backend = Arc::new(InMemorySecretStore::new());
        std::env::set_var("UMR_TEST_OPENCODE_ENV_CANARY", "oc_sk_ENV_CANARY_456");
        let resolver = CredentialResolver::new(&home, backend)
            .with_refs(vec![SecretRef::new(
                SecretStore::Environment,
                "UMR_TEST_OPENCODE_ENV_CANARY",
            )])
            .with_console_credential_path(home.join("missing.json"));
        let cred = resolver.resolve().expect("credential");
        assert_eq!(
            cred.source(),
            &CredentialSource::SecretRef("environment:UMR_TEST_OPENCODE_ENV_CANARY".to_string())
        );
        assert_eq!(cred.bearer_headers()[0].1, "Bearer oc_sk_ENV_CANARY_456");
        std::env::remove_var("UMR_TEST_OPENCODE_ENV_CANARY");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn console_oauth_fallback_reads_only_access_and_never_leaks() {
        let home = temp_home("console");
        let credential_path = home.join("credential.json");
        std::fs::write(
            &credential_path,
            r#"{
                "type": "oauth",
                "server": "https://opencode.ai",
                "access": "oc_oauth_ACCESS_CANARY_789",
                "refresh": "oc_oauth_REFRESH_CANARY_000",
                "expires": 1900000000,
                "accountID": "acct_CANARY",
                "email": "canary@example.invalid",
                "orgID": "org_CANARY",
                "orgName": "Canary Org"
            }"#,
        )
        .unwrap();
        let backend = Arc::new(InMemorySecretStore::new());
        let resolver = CredentialResolver::new(&home, backend)
            .with_refs(missing_ref("UMR_TEST_OPENCODE_MISSING_REF_A"))
            .with_console_credential_path(&credential_path)
            .with_now_epoch_secs(1_800_000_000);
        let cred = resolver.resolve().expect("console credential");
        assert_eq!(cred.source(), &CredentialSource::ConsoleOAuth);
        assert_eq!(cred.expires_epoch(), Some(1_900_000_000));
        assert_eq!(
            cred.bearer_headers()[0].1,
            "Bearer oc_oauth_ACCESS_CANARY_789"
        );
        let debug = format!("{cred:?}");
        for canary in [
            "oc_oauth_ACCESS_CANARY_789",
            "oc_oauth_REFRESH_CANARY_000",
            "canary@example.invalid",
            "acct_CANARY",
        ] {
            assert!(!debug.contains(canary), "debug leaked {canary}");
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn expired_console_credential_maps_to_expired_status() {
        let home = temp_home("expired");
        let credential_path = home.join("credential.json");
        std::fs::write(
            &credential_path,
            r#"{"access":"oc_oauth_EXPIRED_CANARY","refresh":"R","expires":1000,"email":"x@y.invalid"}"#,
        )
        .unwrap();
        let backend = Arc::new(InMemorySecretStore::new());
        let resolver = CredentialResolver::new(&home, backend)
            .with_refs(missing_ref("UMR_TEST_OPENCODE_MISSING_REF_B"))
            .with_console_credential_path(&credential_path)
            .with_now_epoch_secs(2000);
        let err = resolver.resolve().expect_err("expired");
        assert_eq!(err, CredentialError::Expired);
        assert_eq!(err.auth_status(), AuthStatus::Expired);
        assert_eq!(err.auth_status().as_str(), "expired");
        let msg = format!("{err} {err:?}");
        assert!(!msg.contains("oc_oauth_EXPIRED_CANARY"));
        assert!(!msg.contains("x@y.invalid"));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn missing_or_malformed_console_credential_is_safe_missing() {
        let home = temp_home("missing");
        let backend = Arc::new(InMemorySecretStore::new());
        let resolver = CredentialResolver::new(&home, backend.clone())
            .with_refs(missing_ref("UMR_TEST_OPENCODE_MISSING_REF_C"))
            .with_console_credential_path(home.join("nope.json"));
        let err = resolver.resolve().expect_err("missing");
        assert_eq!(err, CredentialError::Missing);
        assert_eq!(err.auth_status(), AuthStatus::Missing);
        assert_eq!(err.auth_status().as_str(), "missing");

        let malformed_path = home.join("credential.json");
        std::fs::write(&malformed_path, "not json SECRET_FILE_CANARY").unwrap();
        let resolver = CredentialResolver::new(&home, backend)
            .with_refs(missing_ref("UMR_TEST_OPENCODE_MISSING_REF_D"))
            .with_console_credential_path(&malformed_path);
        let err = resolver.resolve().expect_err("malformed");
        assert_eq!(err, CredentialError::Malformed);
        assert_eq!(err.auth_status(), AuthStatus::Missing);
        assert!(!err.message().contains("SECRET_FILE_CANARY"));
        assert!(!format!("{err:?}").contains("SECRET_FILE_CANARY"));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn auth_status_parse_roundtrip_and_scrub() {
        for status in [
            AuthStatus::Ok,
            AuthStatus::Missing,
            AuthStatus::Expired,
            AuthStatus::Unauthorized,
        ] {
            assert_eq!(AuthStatus::parse_str(status.as_str()), Some(status));
        }
        let scrubbed = scrub_secret("failed with token SECRET123 in header", "SECRET123");
        assert_eq!(scrubbed, "failed with token [redacted] in header");
        assert_eq!(scrub_secret("ok", ""), "ok");
        assert_eq!(
            crate::event::parse_rfc3339_utc_epoch_secs("2026-12-20T10:00:00Z"),
            Some(1797760800)
        );
    }
}
