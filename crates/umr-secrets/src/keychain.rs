//! macOS Keychain secret backend, backed by the system `security` CLI.
//!
//! This whole module is compiled only when the crate is built with the
//! `keychain` feature *and* targeted at macOS (`#[cfg(all(feature = "keychain",
//! target_os = "macos"))]`). A default build never references it, so the
//! Cargo feature stays opt-in and cross-platform tests/builds are unaffected.
//!
//! Secrets are stored as *generic password* items:
//!
//! * **service** = the store-local id (the `key`).
//! * **account** = the constant `"umr"`.
//!
//! The pure [`command_args`] helper builds the exact `argv` for each
//! `security` subcommand; the live implementation in [`KeychainSecretStore`]
//! only ever runs the resulting commands and maps every fallible call
//! explicitly (never `unwrap`/`expect` on process output, status, or `Result`).

// This backend is optional and downstream-facing: other crates wire it in
// behind the `keychain` feature, so no code in *this* crate constructs it.
// `#[allow(dead_code)]` keeps `cargo clippy -- -D warnings` green; the public
// API is intentionally exported for use inside other crates.
#[allow(dead_code)]
use crate::SecretStoreBackend;
use umr_core::error::{Error, Result};
use umr_core::secret::SecretStore;

/// Build the `argv` for a single macOS `security` subcommand.
///
/// Pure and side-effect free — this is the only function the unit tests
/// exercise, keeping tests deterministic and free of any keychain I/O.
///
/// Supported `op` values:
/// * `read` -> `["find-generic-password", "-s", service, "-w"]`
/// * `write` -> `["add-generic-password", "-s", service, "-a", account, "-U", "-w", password]`
/// * `delete` -> `["delete-generic-password", "-s", service, "-a", account]`
#[allow(dead_code)]
pub fn command_args(op: &str, service: &str, account: &str, password: Option<&str>) -> Vec<String> {
    match op {
        "read" => vec![
            "find-generic-password".to_string(),
            "-s".to_string(),
            service.to_string(),
            "-w".to_string(),
        ],
        "write" => vec![
            "add-generic-password".to_string(),
            "-s".to_string(),
            service.to_string(),
            "-a".to_string(),
            account.to_string(),
            "-U".to_string(),
            "-w".to_string(),
            password.unwrap_or("").to_string(),
        ],
        "delete" => vec![
            "delete-generic-password".to_string(),
            "-s".to_string(),
            service.to_string(),
            "-a".to_string(),
            account.to_string(),
        ],
        _ => vec![],
    }
}

/// In-memory snapshot of a successfully captured process invocation.
#[allow(dead_code)]
#[derive(Debug, Clone)]
struct Capture {
    /// Trimmed UTF-8 (lossy) stdout; empty when nothing was written.
    stdout: String,
    /// Process exit code (`None` if the process could not be started).
    code: Option<i32>,
}

/// macOS Keychain [`SecretStoreBackend`] implementation.
///
/// Only ever touches the keychain when `store == SecretStore::Keychain`; for
/// any other store it is a no-op (read returns `None`, write/remove return
/// `Ok(())`).
#[allow(dead_code)]
pub struct KeychainSecretStore;

#[allow(dead_code)]
impl KeychainSecretStore {
    /// Execute a single `security` subcommand, capturing stdout and exit code.
    ///
    /// Returns `Err` only if the `security` binary itself could not be
    /// spawned; any captured non-zero exit is reported by the caller.
    #[allow(dead_code)]
    fn run(op: &str, service: &str, account: &str, password: Option<&str>) -> Result<Capture> {
        let argv = command_args(op, service, account, password);
        let captured = std::process::Command::new("security")
            .args(&argv)
            .output()
            .map_err(|e| Error::io(format!("security {op}"), e))?;
        Ok(Capture {
            stdout: String::from_utf8_lossy(&captured.stdout)
                .into_owned()
                .trim()
                .to_string(),
            code: Some(captured.status.code().unwrap_or(-1)),
        })
    }
}

#[allow(dead_code)]
impl SecretStoreBackend for KeychainSecretStore {
    fn read(&self, store: SecretStore, key: &str) -> Option<String> {
        if store != SecretStore::Keychain {
            return None;
        }
        // Only the keychain store is ever queried here.
        let Capture { stdout, code } = Self::run("read", key, "umr", None).ok()?;
        // Success requires a clean exit *and* a non-empty secret value.
        if code == Some(0) && !stdout.is_empty() {
            Some(stdout)
        } else {
            None
        }
    }

    fn write(&self, store: SecretStore, key: &str, value: &str) -> Result<()> {
        if store != SecretStore::Keychain {
            return Ok(());
        }
        let Capture { code, .. } = Self::run("write", key, "umr", Some(value))?;
        match code {
            Some(0) => Ok(()),
            _ => Err(Error::Validation(format!(
                "security write failed (exit {})",
                code.unwrap_or(-1)
            ))),
        }
    }

    fn remove(&self, store: SecretStore, key: &str) -> Result<()> {
        if store != SecretStore::Keychain {
            return Ok(());
        }
        let Capture { code, .. } = Self::run("delete", key, "umr", None)?;
        // 45 is the value `security` uses when the item is already absent.
        match code {
            Some(0) | Some(45) => Ok(()),
            _ => Err(Error::Validation(format!(
                "security delete failed (exit {})",
                code.unwrap_or(-1)
            ))),
        }
    }
}

#[cfg(all(test, feature = "keychain"))]
mod tests {
    use super::*;

    /// Exact argv for a read (no account, no password).
    #[test]
    fn read_builds_find_generic_password() {
        let args = command_args("read", "openrouter", "umr", None);
        assert_eq!(
            args,
            vec![
                "find-generic-password".to_string(),
                "-s".to_string(),
                "openrouter".to_string(),
                "-w".to_string(),
            ]
        );
    }

    /// Write with an explicit password places the value last.
    #[test]
    fn write_includes_account_and_password() {
        let args = command_args("write", "openrouter", "umr", Some("sk-or-secret"));
        assert_eq!(
            args,
            vec![
                "add-generic-password".to_string(),
                "-s".to_string(),
                "openrouter".to_string(),
                "-a".to_string(),
                "umr".to_string(),
                "-U".to_string(),
                "-w".to_string(),
                "sk-or-secret".to_string(),
            ]
        );
    }

    /// Write without a password yields an empty trailing element.
    #[test]
    fn write_without_password_empts_value() {
        let args = command_args("write", "openrouter", "umr", None);
        assert_eq!(
            args,
            vec![
                "add-generic-password".to_string(),
                "-s".to_string(),
                "openrouter".to_string(),
                "-a".to_string(),
                "umr".to_string(),
                "-U".to_string(),
                "-w".to_string(),
                "".to_string(),
            ]
        );
        assert_eq!(args[args.len() - 1], "");
    }

    /// Delete omits the password argument entirely.
    #[test]
    fn delete_omits_password() {
        let args = command_args("delete", "openrouter", "umr", None);
        assert_eq!(
            args,
            vec![
                "delete-generic-password".to_string(),
                "-s".to_string(),
                "openrouter".to_string(),
                "-a".to_string(),
                "umr".to_string(),
            ]
        );
    }

    /// Unknown subcommand produces an empty argv.
    #[test]
    fn unknown_op_is_empty() {
        assert!(command_args("bogus", "svc", "acc", None).is_empty());
    }

    /// For a non-keychain store the backend never touches the keychain.
    #[test]
    fn non_keychain_store_is_noop() {
        let store = KeychainSecretStore;
        // read -> None, write -> Ok without invoking `security`.
        assert!(store
            .read(SecretStore::Environment, "OPENROUTER_API_KEY")
            .is_none());
        assert!(store
            .write(SecretStore::Environment, "OPENROUTER_API_KEY", "x")
            .is_ok());
        assert!(store.remove(SecretStore::ExternalHelper, "h").is_ok());
    }
}
