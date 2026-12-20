//! Profile domain type (spec §8).

use serde::{Deserialize, Serialize};

/// A named, agent-independent reusable selection of a deployment + defaults.
// Eq intentionally omitted: `generation` holds f64 fields.
#[derive(Debug, Clone, PartialEq, schemars::JsonSchema, Serialize, Deserialize)]
pub struct Profile {
    /// Human-readable name (`Coding`, `Fast`, `Local`, …).
    pub name: String,
    /// Key of the primary deployment this profile uses.
    pub deployment: String,
    /// Optionally configured fallback deployments, tried in order.
    #[serde(default)]
    pub fallbacks: Vec<String>,
    /// Generation defaults applied when routing through this profile.
    #[serde(default)]
    pub generation: Generation,
    /// Capability the profile requires (e.g. `reasoning`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requirement: Option<String>,
    /// Cost / latency preference: `cheap`, `fast`, `balanced`, `quality`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preference: Option<GenerationPreference>,
    /// Free-form tags and description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Whether a profile prefers cost or latency.
#[derive(Debug, Clone, Copy, PartialEq, Eq, schemars::JsonSchema, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GenerationPreference {
    Cheap,
    Fast,
    Balanced,
    Quality,
}

/// Generation defaults for a profile (spec §7.5).
// Eq intentionally omitted: contains f64 fields.
#[derive(Debug, Clone, PartialEq, Default, schemars::JsonSchema, Serialize, Deserialize)]
pub struct Generation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_k: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stop: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frequency_penalty: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence_penalty: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// Provider-specific extension fields.
    #[serde(default, skip_serializing_if = "serde_json::Value::is_object")]
    pub extensions: serde_json::Value,
}

impl Profile {
    /// Convenience constructor.
    pub fn new(name: impl Into<String>, deployment: impl Into<String>) -> Self {
        Profile {
            name: name.into(),
            deployment: deployment.into(),
            fallbacks: Vec::new(),
            generation: Generation::default(),
            requirement: None,
            preference: None,
            description: None,
        }
    }

    /// Add a fallback deployment (append-only; callers dedupe if needed).
    pub fn with_fallback(mut self, deployment: impl Into<String>) -> Self {
        self.fallbacks.push(deployment.into());
        self
    }
}
