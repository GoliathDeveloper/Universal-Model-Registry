//! Secret reference resolution and a pluggable secret store.
//!
//! Security rules (spec §13): never persist secret values in the registry or
//! SQLite, never log secrets, and always redact. This crate models that: the
//! canonical registry stores [`SecretRef`]s only, and secrets are resolved at
//! runtime through the [`SecretStoreBackend`] trait.

use std::collections::BTreeMap;

use umr_core::error::{Error, Result};
use umr_core::secret::{parse_secret_ref, SecretRef, SecretStore};

/// macOS Keychain secret backend (spec §12 / Milestone 3).
///
/// Opt-in via the `keychain` Cargo feature and gated to macOS internally, so
/// the default build and test run never touch a keychain.
pub mod remote_keys;

#[cfg(all(feature = "keychain", target_os = "macos"))]
pub mod keychain;

#[cfg(all(feature = "keychain", target_os = "macos"))]
pub use keychain::KeychainSecretStore;

/// Pure command builders for the Windows/Linux OS credential backends
/// (always compiled so their shapes are unit-testable on any host).
pub mod os_builders;

#[cfg(all(feature = "keychain", target_os = "windows"))]
pub mod windows_credential;

#[cfg(all(feature = "keychain", target_os = "windows"))]
pub use windows_credential::WindowsCredentialStore;

#[cfg(all(feature = "keychain", target_os = "linux"))]
pub mod linux_secret_service;

#[cfg(all(feature = "keychain", target_os = "linux"))]
pub use linux_secret_service::LinuxSecretServiceStore;

/// Platform OS credential-store backend for production binaries.
///
/// * macOS → Keychain (`security` CLI)
/// * Windows → Credential Manager (`PasswordVault` via Windows PowerShell)
/// * Linux → Secret Service (`secret-tool` / libsecret)
/// * other targets, or builds without the `keychain` feature → in-memory store
pub fn platform_secret_backend() -> std::sync::Arc<dyn SecretStoreBackend> {
    #[cfg(all(feature = "keychain", target_os = "macos"))]
    {
        std::sync::Arc::new(KeychainSecretStore)
    }
    #[cfg(all(feature = "keychain", target_os = "windows"))]
    {
        std::sync::Arc::new(WindowsCredentialStore)
    }
    #[cfg(all(feature = "keychain", target_os = "linux"))]
    {
        std::sync::Arc::new(LinuxSecretServiceStore)
    }
    #[cfg(not(all(
        feature = "keychain",
        any(target_os = "macos", target_os = "windows", target_os = "linux")
    )))]
    {
        std::sync::Arc::new(InMemorySecretStore::new())
    }
}

/// Backend that can fetch a raw secret for a reference.
///
/// Implementations wrap OS keychains, environment variables, or an external
/// helper. The default in-memory store is used for tests and demos.
pub trait SecretStoreBackend: Send + Sync {
    /// Fetch the raw secret for `key` (store-local). Returns `None` if absent.
    fn read(&self, store: SecretStore, key: &str) -> Option<String>;
    /// Persist a secret.
    fn write(&self, store: SecretStore, key: &str, value: &str) -> Result<()>;
    /// Remove a secret.
    fn remove(&self, store: SecretStore, key: &str) -> Result<()>;
}

/// Default in-memory secret store. Not persistent; for tests and CLI demos.
#[derive(Debug, Default)]
pub struct InMemorySecretStore {
    entries: std::sync::Mutex<BTreeMap<(SecretStore, String), String>>,
}

impl InMemorySecretStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl SecretStoreBackend for InMemorySecretStore {
    fn read(&self, store: SecretStore, key: &str) -> Option<String> {
        self.entries
            .lock()
            .unwrap()
            .get(&(store, key.to_string()))
            .cloned()
    }

    fn write(&self, store: SecretStore, key: &str, value: &str) -> Result<()> {
        self.entries
            .lock()
            .unwrap()
            .insert((store, key.to_string()), value.to_string());
        Ok(())
    }

    fn remove(&self, store: SecretStore, key: &str) -> Result<()> {
        self.entries
            .lock()
            .unwrap()
            .remove(&(store, key.to_string()));
        Ok(())
    }
}

/// Resolve a [`SecretRef`] to a raw secret using the given backend.
///
/// `environment:` references are read straight from the process environment and
/// never touch a [`SecretStoreBackend`]; everything else (keychain,
/// external-helper) is resolved through `backend`.
pub fn resolve_secret(backend: &dyn SecretStoreBackend, r: &SecretRef) -> Result<String> {
    match r.store {
        SecretStore::Environment => std::env::var(r.key.as_str())
            .map_err(|_| Error::Referential(format!("environment variable '{}' not set", r.key))),
        _ => match backend.read(r.store, &r.key) {
            Some(v) => Ok(v),
            None => Err(Error::Referential(format!(
                "secret '{}' not found in '{}'",
                r.key, r.store
            ))),
        },
    }
}

/// Redact a secret for safe display/logs.
///
/// Shows at most the first and last two characters, masking the middle with
/// `•`. Very short secrets are fully masked.
pub fn redact(secret: &str) -> String {
    let len = secret.len();
    if len <= 4 {
        return "••••".to_string();
    }
    let head = &secret[..2];
    let tail = &secret[len - 2..];
    let middle = "•".repeat(len.saturating_sub(4).min(12));
    format!("{head}{middle}{tail}")
}

/// Parse a compact reference. Exposed for callers validating user input.
pub fn is_secret_reference(text: &str) -> bool {
    parse_secret_ref(text).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_read_remove_roundtrip() {
        let store = InMemorySecretStore::new();
        let r = SecretRef::keychain("openrouter");
        store.write(r.store, &r.key, "sk-or-12345abcde").unwrap();
        let got = resolve_secret(&store, &r).unwrap();
        assert_eq!(got, "sk-or-12345abcde");
        store.remove(r.store, &r.key).unwrap();
        assert!(resolve_secret(&store, &r).is_err());
    }

    #[test]
    fn resolve_unknown_secret_fails() {
        let store = InMemorySecretStore::new();
        let r = SecretRef::keychain("missing");
        assert!(resolve_secret(&store, &r).is_err());
    }

    #[test]
    fn redact_masks_middle() {
        let r = redact("sk-or-01ABCDEF23456789");
        assert!(r.starts_with("sk"));
        assert!(r.ends_with("89"));
        assert!(r.contains('•'));
        assert!(!r.contains("ABCDEF"));
    }

    #[test]
    fn short_secret_fully_masked() {
        assert_eq!(redact("abcd"), "••••");
    }

    #[test]
    fn environment_reference_reads_from_process_env() {
        std::env::set_var("UMR_SECRET_TEST_VAR", "env-secret-value");
        let r = SecretRef::new(SecretStore::Environment, "UMR_SECRET_TEST_VAR");
        let store = InMemorySecretStore::new();
        assert_eq!(resolve_secret(&store, &r).unwrap(), "env-secret-value");
        std::env::remove_var("UMR_SECRET_TEST_VAR");
    }

    #[test]
    fn environment_reference_missing_fails() {
        std::env::remove_var("UMR_SECRET_TEST_MISSING");
        let r = SecretRef::new(SecretStore::Environment, "UMR_SECRET_TEST_MISSING");
        let store = InMemorySecretStore::new();
        assert!(resolve_secret(&store, &r).is_err());
    }

    #[test]
    fn redact_empty_is_fully_masked() {
        assert_eq!(redact(""), "••••");
    }

    #[test]
    fn reference_is_distinguishable_from_plaintext() {
        assert!(is_secret_reference("keychain:umr/openrouter"));
        assert!(!is_secret_reference("sk-or-01ABCDEF23456789"));
    }
}
