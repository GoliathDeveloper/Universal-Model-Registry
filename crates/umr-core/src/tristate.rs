//! Tri-state capability / support values.
//!
//! Booleans hide uncertainty. When we do not know whether a deployment supports
//! a feature we must not guess — we record `Unknown` (spec §7.4).

use serde::{Deserialize, Serialize};

/// Whether a feature/deployment relationship holds, fails, or is unknown.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, schemars::JsonSchema, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum TriState {
    /// The feature is supported.
    Supported,
    /// The feature is explicitly unsupported.
    Unsupported,
    /// We do not know yet. This is the default: undetermined support must not
    /// masquerade as known support (spec §7.4).
    #[default]
    Unknown,
}

impl TriState {
    /// Whether support is confirmed (`Supported`).
    pub fn is_supported(&self) -> bool {
        matches!(self, TriState::Supported)
    }

    /// Whether we have positive evidence of non-support.
    pub fn is_unsupported(&self) -> bool {
        matches!(self, TriState::Unsupported)
    }

    /// Whether the value is genuinely unknown.
    pub fn is_unknown(&self) -> bool {
        matches!(self, TriState::Unknown)
    }
}

impl From<bool> for TriState {
    /// A plain `true`/`false` cannot distinguish "false" from "unknown", so we
    /// map both to the conservative `Unknown`.
    fn from(_value: bool) -> Self {
        TriState::Unknown
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_unknown() {
        assert!(TriState::default().is_unknown());
    }

    #[test]
    fn bool_never_becomes_verified() {
        // A JSON `true` must not be treated as "verified supported".
        assert!(!TriState::from(true).is_supported());
        assert!(TriState::from(true).is_unknown());
    }

    #[test]
    fn json_roundtrip() {
        let json = r#""supported""#;
        let v: TriState = serde_json::from_str(json).unwrap();
        assert_eq!(v, TriState::Supported);
        assert_eq!(serde_json::to_string(&v).unwrap(), "\"supported\"");
    }
}
