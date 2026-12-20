//! Agent domain types (spec §6.6 / §11).

use serde::{Deserialize, Serialize};

/// A supported coding application (OpenCode, Pi, Aider, …).
#[derive(Debug, Clone, PartialEq, Eq, schemars::JsonSchema, Serialize, Deserialize)]
pub struct Agent {
    /// Whether UMR is allowed to sync to this agent.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Profile applied to this agent when syncing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Preferred integration mode (spec §11.1).
    #[serde(default)]
    pub sync_mode: SyncMode,
    /// Optional last-synced baseline hash for drift detection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<String>,
}

fn default_true() -> bool {
    true
}

/// How UMR integrates with a given agent (spec §11.1).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, schemars::JsonSchema, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum SyncMode {
    /// Generate/update the agent's own config file (default).
    #[default]
    Native,
    /// Agent plugin reads UMR directly (where a stable integration exists).
    Direct,
    /// Agent connects to UMR's optional gateway endpoint.
    Gateway,
}

impl Agent {
    /// Build a native-sync agent, disabled by default until the user enables it.
    ///
    /// The agent's registry key is its map key, not a field, so no name here.
    pub fn native() -> Agent {
        Agent {
            enabled: false,
            profile: None,
            sync_mode: SyncMode::Native,
            baseline: None,
        }
    }
}
