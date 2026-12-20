//! Secret references.
//!
//! The canonical registry must contain *references* to secrets, never the secret
//! value itself (spec §13, §10.3). This module models those references and the
//! stores they can live in.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Where a secret is actually stored.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, schemars::JsonSchema, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SecretStore {
    /// OS keychain / credential manager.
    Keychain,
    /// A process/environment variable reference, e.g. `${OPENROUTER_API_KEY}`.
    Environment,
    /// An explicit, allowlisted external secret helper (opt-in).
    ExternalHelper,
}

impl fmt::Display for SecretStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SecretStore::Keychain => f.write_str("keychain"),
            SecretStore::Environment => f.write_str("environment"),
            SecretStore::ExternalHelper => f.write_str("external_helper"),
        }
    }
}

/// A pointer to a secret held outside the canonical registry.
///
/// Serialises to a compact `store:key` form such as `keychain:umr/openrouter`,
/// which is exactly what appears in the JSONC registry. Its schema is described
/// as a string at the field level (see `secret_ref_field_schema`); the derive
/// here is retained only so the type remains referenceable.
#[derive(Debug, Clone, PartialEq, Eq, schemars::JsonSchema)]
pub struct SecretRef {
    /// The backing store.
    pub store: SecretStore,
    /// The store-local id (path, variable name, or helper handle).
    pub key: String,
}

impl SecretRef {
    /// Build a reference into a given store.
    pub fn new(store: SecretStore, key: impl Into<String>) -> Self {
        SecretRef {
            store,
            key: key.into(),
        }
    }

    /// Construct a `keychain:umr/<name>` reference (default secure location).
    pub fn keychain(name: impl Into<String>) -> Self {
        SecretRef::new(SecretStore::Keychain, format!("umr/{}", name.into()))
    }

    /// Render the compact `store:key` textual form.
    pub fn to_ref_string(&self) -> String {
        format!("{}:{}", self.store, self.key)
    }
}

impl Serialize for SecretRef {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_ref_string())
    }
}

impl<'de> Deserialize<'de> for SecretRef {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        parse_secret_ref(&s).ok_or_else(|| {
            serde::de::Error::custom("invalid secret reference: expected `store:key`")
        })
    }
}

impl fmt::Display for SecretRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_ref_string())
    }
}

/// Parse a compact `store:key` reference such as `keychain:umr/openrouter`.
///
/// Returns `None` if the text has no `store:` prefix or is empty, so callers can
/// treat unknown/legacy plaintext values distinctly from references.
pub fn parse_secret_ref(text: &str) -> Option<SecretRef> {
    let (store, key) = text.split_once(':')?;
    if key.is_empty() {
        return None;
    }
    let store = match store {
        "keychain" => SecretStore::Keychain,
        "environment" => SecretStore::Environment,
        "external_helper" => SecretStore::ExternalHelper,
        _ => return None,
    };
    Some(SecretRef {
        store,
        key: key.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ref_string_roundtrip() {
        let r = SecretRef::keychain("openrouter");
        let s = r.to_ref_string();
        assert_eq!(s, "keychain:umr/openrouter");
        let parsed = parse_secret_ref(&s).expect("should parse");
        assert_eq!(parsed, r);
    }

    #[test]
    fn non_reference_text_is_none() {
        assert_eq!(parse_secret_ref("sk-or-xxxx"), None);
        assert_eq!(parse_secret_ref("keychain"), None);
        assert_eq!(parse_secret_ref(""), None);
    }

    #[test]
    fn serialises_to_compact_form() {
        let r = SecretRef::new(SecretStore::Environment, "OPENROUTER_API_KEY");
        let json = serde_json::to_string(&r).unwrap();
        assert_eq!(json, "\"environment:OPENROUTER_API_KEY\"");
    }
}
