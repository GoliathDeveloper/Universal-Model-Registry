//! Windows Credential Manager secret backend.
//!
//! Compiled only when the crate is built with the `keychain` feature *and*
//! targeted at Windows (`#[cfg(all(feature = "keychain", target_os = "windows"))]`).
//!
//! Uses the WinRT `Windows.Security.Credentials.PasswordVault` API through
//! Windows PowerShell (`powershell -NoProfile -NonInteractive -Command ...`).
//! This avoids new dependencies and avoids putting the secret on the command
//! line: all parameters travel via environment variables (see
//! [`crate::os_builders`]).
//!
//! Secrets are stored as generic credentials:
//!
//! * **resource (service)** = the store-local id (the `key`).
//! * **user name (account)** = the constant `"umr"`.

use std::process::{Command, Stdio};

use crate::os_builders::{windows_powershell_args, windows_powershell_env};
use crate::SecretStoreBackend;
use umr_core::error::{Error, Result};
use umr_core::secret::SecretStore;

/// Windows Credential Manager [`SecretStoreBackend`] implementation.
///
/// Only ever touches the credential vault when `store == SecretStore::Keychain`;
/// for any other store it is a no-op (read returns `None`, write/remove return
/// `Ok(())`).
pub struct WindowsCredentialStore;

impl WindowsCredentialStore {
    fn run(
        op: &str,
        service: &str,
        account: &str,
        password: Option<&str>,
    ) -> Result<std::process::Output> {
        let args = windows_powershell_args(op).ok_or_else(|| {
            Error::Validation(format!("unsupported credential-store operation `{op}`"))
        })?;
        let env = windows_powershell_env(service, account, password);
        Command::new("powershell")
            .args(&args)
            .envs(env)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| Error::io(format!("powershell credential {op}"), e))
    }
}

impl SecretStoreBackend for WindowsCredentialStore {
    fn read(&self, store: SecretStore, key: &str) -> Option<String> {
        if store != SecretStore::Keychain {
            return None;
        }
        let output = Self::run("read", key, "umr", None).ok()?;
        if !output.status.success() {
            return None;
        }
        let value = String::from_utf8_lossy(&output.stdout)
            .trim_end_matches(['\r', '\n'])
            .to_string();
        if value.is_empty() {
            None
        } else {
            Some(value)
        }
    }

    fn write(&self, store: SecretStore, key: &str, value: &str) -> Result<()> {
        if store != SecretStore::Keychain {
            return Ok(());
        }
        let output = Self::run("write", key, "umr", Some(value))?;
        if output.status.success() {
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(Error::Validation(format!(
                "Windows credential write failed (exit {}): {}",
                output.status.code().unwrap_or(-1),
                stderr.trim()
            )))
        }
    }

    fn remove(&self, store: SecretStore, key: &str) -> Result<()> {
        if store != SecretStore::Keychain {
            return Ok(());
        }
        let output = Self::run("delete", key, "umr", None)?;
        if output.status.success() {
            return Ok(());
        }
        // A missing credential is treated as already removed; PowerShell
        // surfaces that as a non-zero exit with an exception message.
        let stderr = String::from_utf8_lossy(&output.stderr).to_lowercase();
        if stderr.contains("not found") || stderr.contains("element not found") {
            Ok(())
        } else {
            Err(Error::Validation(format!(
                "Windows credential delete failed (exit {}): {}",
                output.status.code().unwrap_or(-1),
                stderr.trim()
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Non-Keychain stores are a no-op and never spawn PowerShell.
    #[test]
    fn non_keychain_store_is_noop() {
        let store = WindowsCredentialStore;
        assert!(store
            .read(SecretStore::Environment, "OPENROUTER_API_KEY")
            .is_none());
        assert!(store
            .write(SecretStore::Environment, "OPENROUTER_API_KEY", "x")
            .is_ok());
        assert!(store.remove(SecretStore::ExternalHelper, "h").is_ok());
    }
}
