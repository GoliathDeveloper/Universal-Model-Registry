//! Provider domain type (spec §6.1).

use crate::protocol::ProtocolId;
use crate::secret::SecretRef;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Kind of provider: hosted, on the LAN, or local to this machine.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, schemars::JsonSchema, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    /// Third-party hosted API (OpenRouter, OpenAI, Anthropic, …).
    #[default]
    Hosted,
    /// Inference server on another machine on the LAN.
    Network,
    /// Inference service on the local machine (llama.cpp, MLX, …).
    Local,
}

/// JSON Schema for a `SecretRef` field: it serialises to a compact
/// `store:key` string, so describe the field as a string, not the backing
/// struct (spec §13). This is required at the field level because schemars does
/// not honour type-level `with`/`schema_with` overrides.
fn secret_ref_field_schema(
    generator: &mut schemars::gen::SchemaGenerator,
) -> schemars::schema::Schema {
    <String>::json_schema(generator)
}

/// Authentication configuration for a provider.
#[derive(Debug, Clone, PartialEq, Eq, Default, schemars::JsonSchema, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Authentication {
    /// No authentication (typical for trusted local/network servers).
    #[default]
    None,
    /// Bearer token stored as an external secret reference.
    Bearer {
        /// Reference into an OS credential store or environment variable.
        #[schemars(schema_with = "secret_ref_field_schema")]
        secret_ref: SecretRef,
    },
    /// Basic auth user stored as an external secret reference.
    Basic {
        #[schemars(schema_with = "secret_ref_field_schema")]
        secret_ref: SecretRef,
    },
    /// Any other protocol-specific auth, stored as opaque config.
    Other(serde_json::Value),
}

/// A registered provider: who/what serves models and how to reach it.
#[derive(Debug, Clone, PartialEq, Eq, schemars::JsonSchema, Serialize, Deserialize)]
pub struct Provider {
    /// Human-readable display name.
    pub name: String,
    /// Whether this is hosted / network / local.
    #[serde(default)]
    pub kind: ProviderKind,
    /// Wire contract used to talk to the provider.
    pub protocol: ProtocolId,
    /// Base URL of the provider endpoint (includes any `/v1` prefix).
    pub base_url: String,
    /// How to authenticate.
    #[serde(default)]
    pub authentication: Authentication,
    /// Whether the provider is currently usable. Defaults to enabled.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Optional extra provider-specific options.
    #[serde(default, skip_serializing_if = "serde_json::Value::is_object")]
    pub options: serde_json::Value,
    /// When the provider was last created (ISO-8601, optional).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
}

fn default_true() -> bool {
    true
}

impl Provider {
    /// Build a minimal hosted provider.
    pub fn hosted(
        name: impl Into<String>,
        protocol: ProtocolId,
        base_url: impl Into<String>,
        authentication: Authentication,
    ) -> Self {
        Provider {
            name: name.into(),
            kind: ProviderKind::Hosted,
            protocol,
            base_url: base_url.into(),
            authentication,
            enabled: true,
            options: serde_json::Value::Null,
            created_at: None,
        }
    }

    /// Basic validation: non-empty name and base_url, known protocol, and a
    /// bearer/basic auth that always carries a secret reference.
    pub fn validate(&self) -> Vec<String> {
        let mut errors = Vec::new();
        if self.name.trim().is_empty() {
            errors.push("provider.name must not be empty".to_string());
        }
        if self.base_url.trim().is_empty() {
            errors.push("provider.base_url must not be empty".to_string());
        } else if !self.base_url.starts_with("http://") && !self.base_url.starts_with("https://") {
            errors.push(format!(
                "provider.base_url must be an absolute URL: {}",
                self.base_url
            ));
        }
        if !self.protocol.is_known() {
            errors.push(format!(
                "provider.protocol '{}' is not a recognised protocol",
                self.protocol
            ));
        }
        if let Authentication::Bearer { .. } | Authentication::Basic { .. } = self.authentication {
            // reference shape is enforced at construction; nothing extra here
        }
        errors
    }
}
