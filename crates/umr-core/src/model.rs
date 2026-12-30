//! Model identity domain type (spec §7.1).

use serde::{Deserialize, Serialize};

/// A conceptual model identity/family, independent of any single deployment.
///
/// A single model may have *many* deployments across providers; each deployment
/// carries its own provider-specific metadata.
#[derive(Debug, Clone, PartialEq, Eq, schemars::JsonSchema, Serialize, Deserialize)]
pub struct Model {
    /// Human-readable display name.
    pub name: String,
    /// Publisher / organisation, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publisher: Option<String>,
    /// Free-form description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Modalities this model family supports.
    #[serde(default)]
    pub modalities: Vec<Modality>,
    /// User-defined aliases/tags (`coding`, `fast`, `local`, …).
    #[serde(default)]
    pub tags: Vec<String>,
    /// Optional local model path (for locally hosted models).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_path: Option<String>,
    /// Optional quantisation format, e.g. `Q4_K_M`, `IQ4_XS`, `MLX 4-bit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quantisation: Option<String>,
    /// Optional tokenizer identifier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokenizer: Option<String>,
    /// Optional architecture metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub architecture: Option<String>,
    /// Provenance of the most important metadata (spec §7.3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<MetadataSource>,
    /// Whether the model is enabled. Disabled models are hidden from the
    /// gateway and skipped when resolving candidates. Defaults to enabled.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

/// Input/output modalities of a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, schemars::JsonSchema, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Modality {
    Text,
    Image,
    Audio,
    Video,
}

/// Where a metadata value came from (spec §7.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, schemars::JsonSchema, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MetadataSource {
    /// Tested or confirmed against authoritative documentation.
    Verified,
    /// Returned by provider discovery / API.
    ProviderReported,
    /// Read from an existing agent configuration.
    Imported,
    /// Explicitly entered or corrected by the user.
    UserConfigured,
}

impl Model {
    /// Convenience constructor for a text model with tags. Tags may be
    /// `&str` or `String` (each is converted with `Into::<String>::into`).
    pub fn new(name: impl Into<String>, tags: impl IntoIterator<Item = impl Into<String>>) -> Self {
        Model {
            name: name.into(),
            publisher: None,
            description: None,
            modalities: vec![Modality::Text],
            tags: tags.into_iter().map(|t| t.into()).collect(),
            local_path: None,
            quantisation: None,
            tokenizer: None,
            architecture: None,
            provenance: None,
            enabled: true,
        }
    }

    /// Does this model carry the given tag/alias?
    pub fn has_tag(&self, tag: &str) -> bool {
        self.tags.iter().any(|t| t.eq_ignore_ascii_case(tag))
    }
}
