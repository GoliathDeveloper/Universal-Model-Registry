//! Linux Secret Service (freedesktop) secret backend.
//!
//! Compiled only when the crate is built with the `keychain` feature *and*
//! targeted at Linux (`#[cfg(all(feature = "keychain", target_os = "linux"))]`).
//!
//! Uses `secret-tool` from libsecret (shipped by the `libsecret-tools` /
//! `libsecret` packages on most distributions), with no new Rust dependencies.
//!
//! Items are stored with attributes `service=<key> account=umr` and label
//! `umr`; the write path pipes the secret over stdin so it never appears in
//! the process argument list.

use std::io::Write;
use std::process::{Command, Stdio};

use crate::os_builders::linux_secret_tool_args;
use crate::SecretStoreBackend;
use umr_core::error::{Error, Result};
use umr_core::secret::SecretStore;

/// Linux Secret Service [`SecretStoreBackend`] implementation.
///
/// Only ever touches the Secret Service when `store == SecretStore::Keychain`;
/// for any other store it is a no-op (read returns `None`, write/remove return
/// `Ok(())`).
pub struct LinuxSecretServiceStore;

impl LinuxSecretServiceStore {
    fn args(op: &str, key: &str) -> Result<Vec<String>> {
        linux_secret_tool_args(op, key, "umr").ok_or_else(|| {
            Error::Validation(format!("unsupported credential-store operation `{op}`"))
        })
    }
}

impl SecretStoreBackend for LinuxSecretServiceStore {
    fn read(&self, store: SecretStore, key: &str) -> Option<String> {
        if store != SecretStore::Keychain {
            return None;
        }
        let args = Self::args("read", key).ok()?;
        let output = Command::new("secret-tool")
            .args(&args)
            .stdin(Stdio::null())
            .output()
            .ok()?;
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
        let args = Self::args("write", key)?;
        let mut child = Command::new("secret-tool")
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| Error::io("secret-tool store", e))?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(value.as_bytes())
                .map_err(|e| Error::io("secret-tool store stdin", e))?;
        }
        let output = child
            .wait_with_output()
            .map_err(|e| Error::io("secret-tool store wait", e))?;
        if output.status.success() {
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(Error::Validation(format!(
                "secret-tool store failed (exit {}): {}",
                output.status.code().unwrap_or(-1),
                stderr.trim()
            )))
        }
    }

    fn remove(&self, store: SecretStore, key: &str) -> Result<()> {
        if store != SecretStore::Keychain {
            return Ok(());
        }
        let args = Self::args("delete", key)?;
        let output = Command::new("secret-tool")
            .args(&args)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| Error::io("secret-tool clear", e))?;
        if output.status.success() {
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Err(Error::Validation(format!(
                "secret-tool clear failed (exit {}): {}",
                output.status.code().unwrap_or(-1),
                stderr.trim()
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Non-Keychain stores are a no-op and never spawn secret-tool.
    #[test]
    fn non_keychain_store_is_noop() {
        let store = LinuxSecretServiceStore;
        assert!(store
            .read(SecretStore::Environment, "OPENROUTER_API_KEY")
            .is_none());
        assert!(store
            .write(SecretStore::Environment, "OPENROUTER_API_KEY", "x")
            .is_ok());
        assert!(store.remove(SecretStore::ExternalHelper, "h").is_ok());
    }
}
