//! OpenCode Go (`opencode-go`) provider support.
//!
//! OpenCode Go is an OpenAI-compatible hosted inference endpoint:
//!
//! * provider id: `opencode-go`
//! * OpenAI-compatible base URL: `https://opencode.ai/inference/go/openai/v1`
//!   (`POST /chat/completions`, i.e. the Authorization bearer is the
//!   `OPENCODE_API_KEY` value, typically `oc_sk_…`).
//! * auth: `Authorization: Bearer $OPENCODE_API_KEY` ([`SecretStore::Environment`]).
//!
//! OpenCode Go exposes protocol-specific endpoints as well:
//!
//! | protocol | base URL |
//! | --- | --- |
//! | `openai-completions` / `openai-responses` | `https://opencode.ai/inference/go/openai/v1` |
//! | `anthropic-messages` | `https://opencode.ai/inference/go/anthropic` |
//! | `google-generative-ai` | `https://opencode.ai/inference/go/google/v1beta` |
//! | TypeSafe System One | `https://opencode.ai/inference/go/systemone/v1` |
//!
//! UMR's canonical `opencode-go` provider targets the OpenAI-compatible
//! `openai-chat-completions` endpoint and keeps the `openai-completions`
//! model list. The static table below is derived offline from:
//!
//! * Pi's built-in provider catalog
//!   (`@earendil-works/pi-ai/dist/providers/data/opencode-go.json`, release
//!   1.10.0) for per-model context/output limits, vision input flags and
//!   pricing; and
//! * the OpenCode console model document synced by the Pi console extension
//!   (`~/.cache/opencode-console/pi-models.json`, `opencode-go` provider
//!   entries keyed by the `chat-completions` API) for model ids added after
//!   the Pi catalog snapshot.
//!
//! No network access happens here and no secret value is ever stored: the
//! provider authentication is always an environment [`SecretRef`] naming
//! `OPENCODE_API_KEY`.

use std::path::Path;

use umr_core::deployment::{Capabilities, Deployment, Limits, Pricing};
use umr_core::model::{MetadataSource, Modality, Model};
use umr_core::protocol::ProtocolId;
use umr_core::provider::{Authentication, Provider};
use umr_core::registry::Registry;
use umr_core::secret::{SecretRef, SecretStore};
use umr_core::tristate::TriState;

use crate::types::{AgentProvider, CredentialExpression, ImportableProvider, ProposedOwnership};

/// Registry/agent provider id.
pub const OPENCODE_GO_PROVIDER_ID: &str = "opencode-go";
/// Human-readable display name.
pub const OPENCODE_GO_DISPLAY_NAME: &str = "OpenCode Go";
/// OpenAI-compatible (and OpenAI Responses) base URL.
pub const OPENCODE_GO_BASE_URL: &str = "https://opencode.ai/inference/go/openai/v1";
/// Anthropic Messages endpoint base URL.
pub const OPENCODE_GO_ANTHROPIC_BASE_URL: &str = "https://opencode.ai/inference/go/anthropic";
/// Google Generative AI endpoint base URL.
pub const OPENCODE_GO_GOOGLE_BASE_URL: &str = "https://opencode.ai/inference/go/google/v1beta";
/// TypeSafe System One endpoint base URL.
pub const OPENCODE_GO_SYSTEMONE_BASE_URL: &str = "https://opencode.ai/inference/go/systemone/v1";
/// Environment variable holding the OpenCode API key (`oc_sk_…`).
pub const OPENCODE_GO_ENV_VAR: &str = "OPENCODE_API_KEY";
/// Protocol name used by Pi's catalog for OpenAI chat completions.
pub const OPENCODE_GO_PI_API: &str = "openai-completions";

/// One OpenAI-compatible model advertised by OpenCode Go.
///
/// Limits are token counts. Pricing values are USD per million tokens, when
/// known (the Pi catalog snapshot supplied pricing; newer console-only models
/// carry `None`).
#[derive(Debug, Clone, PartialEq)]
pub struct OpencodeGoModel {
    /// Provider-specific model id (as passed in `opencode-go/<id>`).
    pub id: &'static str,
    /// Human-readable model name.
    pub name: &'static str,
    /// Context window in tokens, if known.
    pub context_window: Option<u32>,
    /// Maximum output tokens, if known.
    pub max_output_tokens: Option<u32>,
    /// Whether the model supports reasoning.
    pub reasoning: bool,
    /// Whether the model accepts image input.
    pub vision: bool,
    /// Input price per million tokens (USD).
    pub input_cost_per_million: Option<f64>,
    /// Output price per million tokens (USD).
    pub output_cost_per_million: Option<f64>,
    /// Cache-read price per million tokens (USD).
    pub cache_read_cost_per_million: Option<f64>,
}

/// Static OpenAI-compatible OpenCode Go catalog.
///
/// Ordered deterministically (alphabetically by model id) so generated
/// deployments/models are stable across runs.
pub const OPENCODE_GO_MODELS: &[OpencodeGoModel] = &[
    OpencodeGoModel {
        id: "beam-contributor",
        name: "Beam Contributor",
        context_window: Some(1_048_576),
        max_output_tokens: Some(131_072),
        reasoning: true,
        vision: false,
        input_cost_per_million: Some(0.0),
        output_cost_per_million: Some(0.0),
        cache_read_cost_per_million: Some(0.0),
    },
    OpencodeGoModel {
        id: "deepseek-v4-pro",
        name: "DeepSeek V4 Pro",
        context_window: Some(1_000_000),
        max_output_tokens: Some(384_000),
        reasoning: true,
        vision: false,
        input_cost_per_million: Some(0.66),
        output_cost_per_million: Some(1.98),
        cache_read_cost_per_million: Some(0.022),
    },
    OpencodeGoModel {
        id: "deepseek-v4.1-flash",
        name: "DeepSeek V4.1 Flash",
        context_window: Some(1_000_000),
        max_output_tokens: Some(384_000),
        reasoning: true,
        vision: true,
        input_cost_per_million: Some(0.15),
        output_cost_per_million: Some(0.6),
        cache_read_cost_per_million: Some(0.003),
    },
    OpencodeGoModel {
        id: "deepseek-v4.1-flash-fast",
        name: "DeepSeek V4.1 Flash Fast",
        context_window: Some(1_000_000),
        max_output_tokens: Some(384_000),
        reasoning: true,
        vision: false,
        input_cost_per_million: None,
        output_cost_per_million: None,
        cache_read_cost_per_million: None,
    },
    OpencodeGoModel {
        id: "glm-5.3",
        name: "GLM-5.3",
        context_window: Some(1_000_000),
        max_output_tokens: Some(131_072),
        reasoning: true,
        vision: false,
        input_cost_per_million: Some(1.4),
        output_cost_per_million: Some(4.4),
        cache_read_cost_per_million: Some(0.26),
    },
    OpencodeGoModel {
        id: "glm-5.3-fast",
        name: "GLM-5.3 Fast",
        context_window: Some(1_000_000),
        max_output_tokens: Some(131_072),
        reasoning: true,
        vision: false,
        input_cost_per_million: None,
        output_cost_per_million: None,
        cache_read_cost_per_million: None,
    },
    OpencodeGoModel {
        id: "glm-5.3-flash",
        name: "GLM-5.3-Flash",
        context_window: Some(1_000_000),
        max_output_tokens: Some(131_072),
        reasoning: true,
        vision: true,
        input_cost_per_million: Some(0.15),
        output_cost_per_million: Some(0.5),
        cache_read_cost_per_million: Some(0.03),
    },
    OpencodeGoModel {
        id: "glm-5.4",
        name: "GLM-5.4",
        context_window: Some(1_000_000),
        max_output_tokens: Some(131_072),
        reasoning: true,
        vision: true,
        input_cost_per_million: Some(1.4),
        output_cost_per_million: Some(4.4),
        cache_read_cost_per_million: Some(0.26),
    },
    OpencodeGoModel {
        id: "hy4",
        name: "Hy4",
        context_window: Some(1_048_576),
        max_output_tokens: Some(65_536),
        reasoning: true,
        vision: true,
        input_cost_per_million: Some(0.834),
        output_cost_per_million: Some(2.501),
        cache_read_cost_per_million: Some(0.042),
    },
    OpencodeGoModel {
        id: "hy4-flash",
        name: "Hy4 flash",
        context_window: Some(1_048_576),
        max_output_tokens: Some(65_536),
        reasoning: true,
        vision: true,
        input_cost_per_million: Some(0.07),
        output_cost_per_million: Some(0.281),
        cache_read_cost_per_million: Some(0.003),
    },
    OpencodeGoModel {
        id: "iceman-contributor-free",
        name: "Iceman Contributor Free",
        context_window: Some(262_144),
        max_output_tokens: Some(131_072),
        reasoning: true,
        vision: false,
        input_cost_per_million: Some(0.0),
        output_cost_per_million: Some(0.0),
        cache_read_cost_per_million: Some(0.0),
    },
    OpencodeGoModel {
        id: "kimi-k3",
        name: "Kimi K3",
        context_window: Some(1_048_576),
        max_output_tokens: Some(1_048_576),
        reasoning: true,
        vision: true,
        input_cost_per_million: Some(3.0),
        output_cost_per_million: Some(15.0),
        cache_read_cost_per_million: Some(0.3),
    },
    OpencodeGoModel {
        id: "kimi-k3.1-pro",
        name: "Kimi K3.1 Pro",
        context_window: Some(1_048_576),
        max_output_tokens: Some(1_048_576),
        reasoning: true,
        vision: true,
        input_cost_per_million: Some(2.0),
        output_cost_per_million: Some(10.0),
        cache_read_cost_per_million: Some(0.2),
    },
    OpencodeGoModel {
        id: "kimi-k3.1-pro-fast",
        name: "Kimi K3.1 Pro Fast",
        context_window: Some(1_048_576),
        max_output_tokens: Some(1_048_576),
        reasoning: true,
        vision: false,
        input_cost_per_million: None,
        output_cost_per_million: None,
        cache_read_cost_per_million: None,
    },
    OpencodeGoModel {
        id: "longcat-2.5",
        name: "LongCat-2.5",
        context_window: Some(1_000_000),
        max_output_tokens: Some(262_144),
        reasoning: true,
        vision: true,
        input_cost_per_million: Some(0.3),
        output_cost_per_million: Some(1.2),
        cache_read_cost_per_million: Some(0.006),
    },
    OpencodeGoModel {
        id: "mimo-v2.6-flash",
        name: "MiMo-V2.6-Flash",
        context_window: Some(1_048_576),
        max_output_tokens: Some(131_072),
        reasoning: true,
        vision: true,
        input_cost_per_million: Some(0.14),
        output_cost_per_million: Some(0.28),
        cache_read_cost_per_million: Some(0.0028),
    },
    OpencodeGoModel {
        id: "mimo-v2.6-pro",
        name: "MiMo-V2.6-Pro",
        context_window: Some(1_048_576),
        max_output_tokens: Some(131_072),
        reasoning: true,
        vision: true,
        input_cost_per_million: Some(0.435),
        output_cost_per_million: Some(0.87),
        cache_read_cost_per_million: Some(0.003625),
    },
    OpencodeGoModel {
        id: "minimax-m3.1-flash",
        name: "MiniMax M3.1 Flash",
        context_window: Some(1_000_000),
        max_output_tokens: Some(524_288),
        reasoning: true,
        vision: true,
        input_cost_per_million: Some(0.15),
        output_cost_per_million: Some(0.6),
        cache_read_cost_per_million: Some(0.015),
    },
    OpencodeGoModel {
        id: "minimax-m4",
        name: "MiniMax M4",
        context_window: Some(1_000_000),
        max_output_tokens: Some(262_144),
        reasoning: true,
        vision: false,
        input_cost_per_million: None,
        output_cost_per_million: None,
        cache_read_cost_per_million: None,
    },
    OpencodeGoModel {
        id: "step-5",
        name: "Step 5",
        context_window: Some(1_000_000),
        max_output_tokens: Some(65_536),
        reasoning: true,
        vision: true,
        input_cost_per_million: Some(1.0),
        output_cost_per_million: Some(2.7),
        cache_read_cost_per_million: Some(0.1),
    },
];

/// Model ids in the static OpenCode Go OpenAI-compatible catalog.
pub fn opencode_go_model_ids() -> Vec<String> {
    OPENCODE_GO_MODELS
        .iter()
        .map(|m| m.id.to_string())
        .collect()
}

/// Look up a catalog model by id.
pub fn opencode_go_model(model_id: &str) -> Option<&'static OpencodeGoModel> {
    OPENCODE_GO_MODELS.iter().find(|m| m.id == model_id.trim())
}

/// Environment-backed bearer secret reference for OpenCode Go.
pub fn opencode_go_secret_ref() -> SecretRef {
    SecretRef::new(SecretStore::Environment, OPENCODE_GO_ENV_VAR)
}

/// Registry [`Provider`] for OpenCode Go (hosted, OpenAI chat completions,
/// bearer auth via `environment:OPENCODE_API_KEY`).
pub fn opencode_go_provider() -> Provider {
    Provider::hosted(
        OPENCODE_GO_DISPLAY_NAME,
        ProtocolId::openai_chat(),
        OPENCODE_GO_BASE_URL,
        Authentication::Bearer {
            secret_ref: opencode_go_secret_ref(),
        },
    )
}

/// Agent-facing provider view used by Pi/OpenCode import proposals.
///
/// The credential is an environment variable *name*, never a secret value.
pub fn opencode_go_agent_provider() -> AgentProvider {
    AgentProvider {
        id: OPENCODE_GO_PROVIDER_ID.to_string(),
        display_name: OPENCODE_GO_DISPLAY_NAME.to_string(),
        base_url: Some(OPENCODE_GO_BASE_URL.to_string()),
        credential: CredentialExpression::EnvVarName(OPENCODE_GO_ENV_VAR.to_string()),
        models: opencode_go_model_ids(),
    }
}

/// Importable-provider view of OpenCode Go.
///
/// Because the provider uses an environment reference (not a literal secret)
/// and has a documented base URL, it is importable and UMR-managed.
pub fn opencode_go_importable_provider() -> (ImportableProvider, ProposedOwnership) {
    (
        ImportableProvider {
            id: OPENCODE_GO_PROVIDER_ID.to_string(),
            display_name: OPENCODE_GO_DISPLAY_NAME.to_string(),
            credential_importable: true,
        },
        ProposedOwnership::UmrManaged,
    )
}

/// Registry [`Model`] definition for one catalog entry.
pub fn opencode_go_model_definition(model: &OpencodeGoModel) -> Model {
    let mut definition = Model::new(model.name, Vec::<String>::new());
    definition.modalities = if model.vision {
        vec![Modality::Text, Modality::Image]
    } else {
        vec![Modality::Text]
    };
    definition.provenance = Some(MetadataSource::ProviderReported);
    definition
}

/// Registry [`Deployment`] definition for one catalog entry.
pub fn opencode_go_deployment(model: &OpencodeGoModel) -> Deployment {
    let mut deployment = Deployment::new(model.id, OPENCODE_GO_PROVIDER_ID, model.id);
    deployment.limits = Limits {
        context_window: model.context_window,
        max_output_tokens: model.max_output_tokens,
    };
    deployment.capabilities = Capabilities {
        streaming: TriState::Unknown,
        tools: TriState::Unknown,
        reasoning: if model.reasoning {
            TriState::Supported
        } else {
            TriState::Unsupported
        },
        vision: if model.vision {
            TriState::Supported
        } else {
            TriState::Unsupported
        },
        audio: TriState::Unsupported,
        parallel_tools: TriState::Unknown,
        prompt_caching: TriState::Unknown,
        structured_output: TriState::Unknown,
    };
    deployment.pricing = Some(Pricing {
        input_per_million: model.input_cost_per_million,
        output_per_million: model.output_cost_per_million,
        cache_read_per_million: model.cache_read_cost_per_million,
        currency: Some("USD".to_string()),
    });
    deployment.metadata_source = Some(MetadataSource::ProviderReported);
    deployment
}

/// Lowercase alphanumeric slug for deterministic deployment keys (matches the
/// CLI/API import deployment-key convention: `opencode-go-<slug(model_id)>`).
pub fn opencode_go_slug(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

/// Deterministic registry deployment key for a catalog model.
pub fn opencode_go_deployment_key(model_id: &str) -> String {
    format!("{}-{}", OPENCODE_GO_PROVIDER_ID, opencode_go_slug(model_id))
}

/// All catalog deployments as `(deployment_key, Deployment)` pairs.
pub fn opencode_go_deployments() -> Vec<(String, Deployment)> {
    OPENCODE_GO_MODELS
        .iter()
        .map(|m| (opencode_go_deployment_key(m.id), opencode_go_deployment(m)))
        .collect()
}

/// All catalog models as `(model_key, Model)` pairs.
pub fn opencode_go_models() -> Vec<(String, Model)> {
    OPENCODE_GO_MODELS
        .iter()
        .map(|m| (m.id.to_string(), opencode_go_model_definition(m)))
        .collect()
}

/// Pure registration plan comparing the catalog against an existing registry.
///
/// Mirrors the import-apply conflict rules: identical existing entries are
/// reported in `already_present`, differing existing entries in `conflicts`,
/// and only missing entries appear in the `add_*` lists.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OpencodeGoRegistrationPlan {
    /// Missing provider to add (`None` when absent from `add_*`).
    pub add_provider: Option<(String, Provider)>,
    /// Missing models to add, keyed by model id.
    pub add_models: Vec<(String, Model)>,
    /// Missing deployments to add, keyed by deployment id.
    pub add_deployments: Vec<(String, Deployment)>,
    /// Entries already present with identical definitions.
    pub already_present: Vec<String>,
    /// Conflicting entries that will not be overwritten.
    pub conflicts: Vec<String>,
}

impl OpencodeGoRegistrationPlan {
    /// Whether applying the plan would change the registry.
    pub fn has_additions(&self) -> bool {
        self.add_provider.is_some()
            || !self.add_models.is_empty()
            || !self.add_deployments.is_empty()
    }

    /// Insert the planned additions into `registry`. Existing entries are never
    /// overwritten (the plan only contains missing keys).
    pub fn apply(&self, registry: &mut Registry) {
        if let Some((id, provider)) = &self.add_provider {
            registry.providers.insert(id.clone(), provider.clone());
        }
        for (id, model) in &self.add_models {
            registry
                .models
                .entry(id.clone())
                .or_insert_with(|| model.clone());
        }
        for (id, deployment) in &self.add_deployments {
            registry
                .deployments
                .entry(id.clone())
                .or_insert_with(|| deployment.clone());
        }
    }
}

/// Compute the idempotent OpenCode Go registration plan for `registry`. Pure.
pub fn plan_opencode_go_registration(registry: &Registry) -> OpencodeGoRegistrationPlan {
    let mut plan = OpencodeGoRegistrationPlan::default();

    let provider = opencode_go_provider();
    match registry.providers.get(OPENCODE_GO_PROVIDER_ID) {
        Some(existing) if *existing == provider => {
            plan.already_present
                .push(format!("provider {OPENCODE_GO_PROVIDER_ID}"));
        }
        Some(_) => {
            plan.conflicts.push(format!(
                "provider '{OPENCODE_GO_PROVIDER_ID}' already exists with a different definition; skipped"
            ));
        }
        None => {
            plan.add_provider = Some((OPENCODE_GO_PROVIDER_ID.to_string(), provider));
        }
    }

    for model in OPENCODE_GO_MODELS {
        let definition = opencode_go_model_definition(model);
        let model_key = model.id.to_string();
        match registry.models.get(&model_key) {
            Some(existing) if *existing == definition => {
                plan.already_present.push(format!("model {model_key}"));
            }
            Some(_) => {
                plan.conflicts.push(format!(
                    "model '{model_key}' already exists with a different definition; skipped"
                ));
            }
            None => {
                plan.add_models.push((model_key, definition));
            }
        }

        let deployment_key = opencode_go_deployment_key(model.id);
        let deployment = opencode_go_deployment(model);
        match registry.deployments.get(&deployment_key) {
            Some(existing) if *existing == deployment => {
                plan.already_present
                    .push(format!("deployment {deployment_key}"));
            }
            Some(_) => {
                plan.conflicts.push(format!(
                    "deployment '{deployment_key}' already exists with a different definition; skipped"
                ));
            }
            None => {
                plan.add_deployments.push((deployment_key, deployment));
            }
        }
    }

    plan
}

/// Apply a registration plan to `registry` (pure helper; no I/O). Returns the
/// number of providers/models/deployments inserted.
pub fn apply_opencode_go_registration(
    registry: &mut Registry,
    plan: &OpencodeGoRegistrationPlan,
) -> (usize, usize, usize) {
    let counts = (
        usize::from(plan.add_provider.is_some()),
        plan.add_models.len(),
        plan.add_deployments.len(),
    );
    plan.apply(registry);
    counts
}

/// Merge OpenCode Go into an agent provider list.
///
/// * If a provider entry with id `opencode-go` is already present it is
///   normalised in place: missing base URL/credential are filled from the
///   catalog defaults, and referenced/catalog model ids are unioned into its
///   model list.
/// * Otherwise a new catalog provider is appended when `add_if_missing` is
///   true or `referenced_models` is non-empty (OpenCode config referenced
///   `opencode-go/<model>`).
pub fn merge_opencode_go_agent_provider(
    providers: &mut Vec<AgentProvider>,
    referenced_models: &[String],
    add_if_missing: bool,
) {
    if let Some(existing) = providers
        .iter_mut()
        .find(|p| p.id == OPENCODE_GO_PROVIDER_ID)
    {
        if existing.display_name.trim().is_empty() || existing.display_name == existing.id {
            existing.display_name = OPENCODE_GO_DISPLAY_NAME.to_string();
        }
        if existing
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_none()
        {
            existing.base_url = Some(OPENCODE_GO_BASE_URL.to_string());
        }
        if matches!(existing.credential, CredentialExpression::None) {
            existing.credential = CredentialExpression::EnvVarName(OPENCODE_GO_ENV_VAR.to_string());
        }
        let mut models = referenced_models.to_vec();
        for id in &existing.models {
            if !models.iter().any(|m| m == id) {
                models.push(id.clone());
            }
        }
        for id in opencode_go_model_ids() {
            if !models.iter().any(|m| m == &id) {
                models.push(id);
            }
        }
        existing.models = models;
        return;
    }

    if !add_if_missing && referenced_models.is_empty() {
        return;
    }

    let mut models = referenced_models.to_vec();
    for id in opencode_go_model_ids() {
        if !models.iter().any(|m| m == &id) {
            models.push(id);
        }
    }
    providers.push(AgentProvider {
        id: OPENCODE_GO_PROVIDER_ID.to_string(),
        display_name: OPENCODE_GO_DISPLAY_NAME.to_string(),
        base_url: Some(OPENCODE_GO_BASE_URL.to_string()),
        credential: CredentialExpression::EnvVarName(OPENCODE_GO_ENV_VAR.to_string()),
        models,
    });
}

/// Whether a Pi `settings.json` `extensions` entry points at the OpenCode
/// console Pi extension (`.../opencode-console/.../pi-extension.js`).
pub fn pi_settings_declares_opencode_go_extension(content: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(content) else {
        return false;
    };
    let Some(extensions) = value.get("extensions").and_then(|v| v.as_array()) else {
        return false;
    };
    extensions.iter().any(|entry| {
        entry
            .as_str()
            .is_some_and(is_opencode_console_pi_extension_path)
    })
}

fn is_opencode_console_pi_extension_path(path: &str) -> bool {
    let normalized = path.replace('\\', "/").to_ascii_lowercase();
    normalized.ends_with("pi-extension.js") && normalized.contains("opencode-console/")
}

/// Detect whether the OpenCode Go Pi extension / console setup is present under
/// an explicit home directory. Read-only.
///
/// Markers (either is sufficient):
///
/// * `{home}/.pi/agent/settings.json` has an `extensions` entry ending in
///   `pi-extension.js` under an `opencode-console` directory; or
/// * `{home}/.local/share/opencode-console/pi.json` exists.
///
/// Never reads credential values.
pub fn detect_opencode_go_in(home: &Path) -> bool {
    let console_marker = home
        .join(".local")
        .join("share")
        .join("opencode-console")
        .join("pi.json");
    if console_marker.is_file() {
        return true;
    }
    let settings = home.join(".pi").join("agent").join("settings.json");
    match std::fs::read_to_string(settings) {
        Ok(content) => pi_settings_declares_opencode_go_extension(&content),
        Err(_) => false,
    }
}

/// Determine whether an OpenCode config references `opencode-go` models or
/// declares a provider entry with that id.
pub fn opencode_config_mentions_opencode_go(config: &crate::opencode::OpencodeConfig) -> bool {
    config
        .providers
        .iter()
        .any(|p| p.id == OPENCODE_GO_PROVIDER_ID)
        || !config.opencode_go_referenced_models().is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::CredentialStatusKind;

    #[test]
    fn catalog_defaults_match_researched_endpoint_and_auth() {
        let provider = opencode_go_provider();
        assert_eq!(provider.name, "OpenCode Go");
        assert_eq!(provider.protocol, ProtocolId::openai_chat());
        assert_eq!(
            provider.base_url,
            "https://opencode.ai/inference/go/openai/v1"
        );
        match provider.authentication {
            Authentication::Bearer { ref secret_ref } => {
                assert_eq!(secret_ref.store, SecretStore::Environment);
                assert_eq!(secret_ref.key, "OPENCODE_API_KEY");
                assert_eq!(secret_ref.to_ref_string(), "environment:OPENCODE_API_KEY");
            }
            other => panic!("expected bearer auth, got {other:?}"),
        }
        assert_eq!(
            OPENCODE_GO_ANTHROPIC_BASE_URL,
            "https://opencode.ai/inference/go/anthropic"
        );
        assert_eq!(
            OPENCODE_GO_GOOGLE_BASE_URL,
            "https://opencode.ai/inference/go/google/v1beta"
        );
        assert_eq!(provider.validate(), Vec::<String>::new());
    }

    #[test]
    fn catalog_contains_key_models_with_limits_and_capabilities() {
        let ids = opencode_go_model_ids();
        assert!(ids.contains(&"deepseek-v4.1-flash".to_string()));
        assert!(ids.contains(&"glm-5.3".to_string()));
        assert!(ids.contains(&"kimi-k3.1-pro".to_string()));
        assert!(ids.contains(&"step-5".to_string()));
        assert_eq!(ids.len(), OPENCODE_GO_MODELS.len());

        let ds = opencode_go_model("deepseek-v4.1-flash").expect("catalog model");
        assert_eq!(ds.context_window, Some(1_000_000));
        assert_eq!(ds.max_output_tokens, Some(384_000));
        assert!(ds.reasoning);
        assert!(ds.vision);

        let deployment = opencode_go_deployment(ds);
        assert_eq!(deployment.model, "deepseek-v4.1-flash");
        assert_eq!(deployment.provider, "opencode-go");
        assert_eq!(deployment.model_id, "deepseek-v4.1-flash");
        assert_eq!(deployment.limits.context_window, Some(1_000_000));
        assert_eq!(deployment.capabilities.reasoning, TriState::Supported);
        assert_eq!(deployment.capabilities.vision, TriState::Supported);
        assert_eq!(
            deployment
                .pricing
                .as_ref()
                .and_then(|p| p.currency.as_deref()),
            Some("USD")
        );
    }

    #[test]
    fn agent_provider_uses_env_var_name_not_literal() {
        let provider = opencode_go_agent_provider();
        assert_eq!(provider.id, "opencode-go");
        assert_eq!(
            provider.base_url.as_deref(),
            Some("https://opencode.ai/inference/go/openai/v1")
        );
        assert_eq!(
            provider.credential,
            CredentialExpression::EnvVarName("OPENCODE_API_KEY".to_string())
        );
        assert_eq!(
            crate::import_adapter::classify_credential_expr(&provider.credential),
            CredentialStatusKind::EnvironmentRef
        );
        let (importable, ownership) = opencode_go_importable_provider();
        assert!(importable.credential_importable);
        assert_eq!(ownership, ProposedOwnership::UmrManaged);
    }

    #[test]
    fn registration_plan_is_idempotent_and_detects_conflicts() {
        let mut registry = Registry::new();
        let plan = plan_opencode_go_registration(&registry);
        assert!(plan.has_additions());
        assert_eq!(plan.conflicts, Vec::<String>::new());
        assert_eq!(plan.add_models.len(), OPENCODE_GO_MODELS.len());
        assert_eq!(plan.add_deployments.len(), OPENCODE_GO_MODELS.len());

        let counts = apply_opencode_go_registration(&mut registry, &plan);
        assert_eq!(
            counts,
            (1, OPENCODE_GO_MODELS.len(), OPENCODE_GO_MODELS.len())
        );
        assert!(registry.is_valid());

        let second = plan_opencode_go_registration(&registry);
        assert!(!second.has_additions());
        assert!(second.conflicts.is_empty());

        // A conflicting provider definition is reported, not overwritten.
        let mut conflicting = registry.clone();
        conflicting.providers.insert(
            "opencode-go".to_string(),
            Provider::hosted(
                "Different",
                ProtocolId::openai_chat(),
                "https://example.invalid/v1",
                Authentication::None,
            ),
        );
        let plan = plan_opencode_go_registration(&conflicting);
        assert!(plan.add_provider.is_none());
        assert!(plan
            .conflicts
            .iter()
            .any(|c| c.contains("provider 'opencode-go'")));
    }

    #[test]
    fn pi_extension_path_marker_and_console_marker_detection() {
        assert!(pi_settings_declares_opencode_go_extension(
            r#"{"extensions":["/home/x/.local/share/opencode-console/cli/pi-extension.js"]}"#
        ));
        assert!(!pi_settings_declares_opencode_go_extension(
            r#"{"extensions":["/home/x/other/pi-extension.js"]}"#
        ));
        assert!(!pi_settings_declares_opencode_go_extension("not json"));

        let root = std::env::temp_dir().join(format!(
            "umr-opencode-go-detect-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".pi").join("agent")).unwrap();
        let settings = root.join(".pi").join("agent").join("settings.json");
        std::fs::write(&settings, r#"{"extensions":[]}"#).unwrap();
        assert!(!detect_opencode_go_in(&root));

        std::fs::write(
            &settings,
            r#"{"extensions":["/opt/opencode-console/cli/pi-extension.js"]}"#,
        )
        .unwrap();
        assert!(detect_opencode_go_in(&root));

        // Remove the extension marker, add the console pi.json marker.
        std::fs::write(&settings, r#"{"extensions":[]}"#).unwrap();
        assert!(!detect_opencode_go_in(&root));
        let console = root.join(".local").join("share").join("opencode-console");
        std::fs::create_dir_all(&console).unwrap();
        std::fs::write(console.join("pi.json"), r#"{"paths":{}}"#).unwrap();
        assert!(detect_opencode_go_in(&root));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn merge_prefers_referenced_models_and_fills_defaults() {
        let mut providers = Vec::new();
        merge_opencode_go_agent_provider(&mut providers, &["some-new-model".to_string()], false);
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0].id, "opencode-go");
        assert_eq!(providers[0].models[0], "some-new-model");
        assert!(providers[0]
            .models
            .contains(&"deepseek-v4.1-flash".to_string()));

        // No reference and not forced -> omitted.
        let mut empty = Vec::new();
        merge_opencode_go_agent_provider(&mut empty, &[], false);
        assert!(empty.is_empty());
    }
}
