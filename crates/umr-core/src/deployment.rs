//! Deployment domain type (spec §7.2).

use crate::model::MetadataSource;
use crate::protocol::ProtocolId;
use crate::tristate::TriState;
use serde::{Deserialize, Serialize};

/// A particular model exposed by a provider.
///
/// This is the "model + provider + settings" triple. The same conceptual model
/// can have several deployments, each with its own limits, prices and ids.
// Eq intentionally omitted: `pricing` holds f64, which is not Eq.
#[derive(Debug, Clone, PartialEq, schemars::JsonSchema, Serialize, Deserialize)]
pub struct Deployment {
    /// Key of the conceptual model this deployment serves.
    pub model: String,
    /// Key of the provider exposing the model.
    pub provider: String,
    /// Provider-specific model id (e.g. `z-ai/glm-5.3-flash:floor`).
    pub model_id: String,
    /// Wire contract. May override the provider's default protocol.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<ProtocolId>,
    /// Optional deployment/endpoint override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_override: Option<String>,
    /// Whether the deployment is currently available.
    #[serde(default = "default_true")]
    pub available: bool,
    /// Soft limits for the deployment.
    #[serde(default)]
    pub limits: Limits,
    /// Capability flags — tri-state so "unknown" is explicit.
    #[serde(default)]
    pub capabilities: Capabilities,
    /// Pricing per million tokens, in a currency.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<Pricing>,
    /// Provider-specific options.
    #[serde(default, skip_serializing_if = "serde_json::Value::is_object")]
    pub options: serde_json::Value,
    /// Provenance of this deployment's metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_source: Option<MetadataSource>,
    /// Timestamp when the metadata was last verified/refreshed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_at: Option<String>,
}

fn default_true() -> bool {
    true
}

/// Context and output token limits. Both are optional and independent.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, schemars::JsonSchema, Serialize, Deserialize,
)]
pub struct Limits {
    /// Full context window, or null when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u32>,
    /// Maximum single output, or null when unknown. **Not** equal to the
    /// context window in general (spec §7.2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
}

/// Tri-state capability flags (spec §7.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, schemars::JsonSchema, Serialize, Deserialize)]
#[serde(default)]
pub struct Capabilities {
    pub streaming: TriState,
    pub tools: TriState,
    pub reasoning: TriState,
    pub vision: TriState,
    pub audio: TriState,
    pub parallel_tools: TriState,
    pub prompt_caching: TriState,
    pub structured_output: TriState,
}

impl Default for Capabilities {
    fn default() -> Self {
        Capabilities {
            streaming: TriState::Unknown,
            tools: TriState::Unknown,
            reasoning: TriState::Unknown,
            vision: TriState::Unknown,
            audio: TriState::Unknown,
            parallel_tools: TriState::Unknown,
            prompt_caching: TriState::Unknown,
            structured_output: TriState::Unknown,
        }
    }
}

/// Input/output pricing per one million tokens.
// Eq intentionally omitted: contains f64 fields.
#[derive(Debug, Clone, PartialEq, Default, schemars::JsonSchema, Serialize, Deserialize)]
pub struct Pricing {
    /// Input cost per million tokens, or null when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_per_million: Option<f64>,
    /// Output cost per million tokens, or null when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_per_million: Option<f64>,
    /// Cache-read cost per million tokens, if applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_per_million: Option<f64>,
    /// Currency code (e.g. `USD`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub currency: Option<String>,
}

impl Deployment {
    /// Build a minimal deployment. Limits/pricing stay unknown until filled in.
    pub fn new(
        model: impl Into<String>,
        provider: impl Into<String>,
        model_id: impl Into<String>,
    ) -> Self {
        Deployment {
            model: model.into(),
            provider: provider.into(),
            model_id: model_id.into(),
            protocol: None,
            endpoint_override: None,
            available: true,
            limits: Limits::default(),
            capabilities: Capabilities::default(),
            pricing: None,
            options: serde_json::Value::Null,
            metadata_source: None,
            verified_at: None,
        }
    }

    /// Total number of known capability flags (for reporting).
    pub fn known_capability_count(&self) -> usize {
        [
            self.capabilities.streaming,
            self.capabilities.tools,
            self.capabilities.reasoning,
            self.capabilities.vision,
            self.capabilities.audio,
            self.capabilities.parallel_tools,
            self.capabilities.prompt_caching,
            self.capabilities.structured_output,
        ]
        .iter()
        .filter(|c| !c.is_unknown())
        .count()
    }
}
