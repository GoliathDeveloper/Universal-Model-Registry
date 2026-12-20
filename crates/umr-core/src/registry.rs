//! Registry root type + referential-integrity validation (spec §9).

use crate::agent::Agent;
use crate::deployment::Deployment;
use crate::model::Model;
use crate::profile::Profile;
use crate::provider::Provider;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Default generation parameters applied by the gateway when a chat request
/// omits them. Client-supplied values always take precedence.
// Eq intentionally omitted: contains f64 fields (matching `profile::Generation`).
#[derive(Debug, Clone, PartialEq, Default, schemars::JsonSchema, Serialize, Deserialize)]
pub struct DefaultGeneration {
    /// Sampling temperature (`>= 0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    /// Nucleus sampling (`0.0..=1.0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    /// Top-k sampling (`> 0` when set).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_k: Option<u32>,
    /// Repetition penalty (`> 0` when set; `1.0` is neutral).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repetition_penalty: Option<f64>,
    /// Default maximum tokens to generate (`> 0` when set).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
}

impl DefaultGeneration {
    /// `true` when no default generation parameter is configured.
    pub fn is_empty(&self) -> bool {
        self.temperature.is_none()
            && self.top_p.is_none()
            && self.top_k.is_none()
            && self.repetition_penalty.is_none()
            && self.max_tokens.is_none()
    }
}

/// Usage-telemetry settings (additive, backward compatible).
///
/// `record_usage_history` on [`RegistrySettings`] remains the master recording
/// switch; these fields tune retention and ingest behaviour.
#[derive(Debug, Clone, PartialEq, schemars::JsonSchema, Serialize, Deserialize)]
pub struct UsageSettings {
    /// Retention in days for raw event rows; `None` = keep forever.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention_days: Option<u32>,
    /// Retention for allowance snapshots (default 365 when set).
    #[serde(default = "default_snapshot_retention_days")]
    pub snapshot_retention_days: Option<u32>,
    /// Preserve sanitized raw source metadata JSON (default true).
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub keep_raw_metadata: bool,
    /// Ingest local agent session logs on demand/schedule (default false = opt-in).
    #[serde(default, skip_serializing_if = "is_false")]
    pub import_agent_sessions: bool,
    /// Capture provider-reported actual cost metadata via gateway (default true).
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub capture_provider_cost_metadata: bool,
}

fn default_snapshot_retention_days() -> Option<u32> {
    Some(365)
}

impl Default for UsageSettings {
    fn default() -> Self {
        UsageSettings {
            retention_days: None,
            snapshot_retention_days: default_snapshot_retention_days(),
            keep_raw_metadata: true,
            import_agent_sessions: false,
            capture_provider_cost_metadata: true,
        }
    }
}

impl UsageSettings {
    /// `true` when every field equals its default (used to omit the block when
    /// serialising default settings for backward compatibility).
    pub fn is_default(&self) -> bool {
        *self == UsageSettings::default()
    }
}

/// Allowed values for [`RegistrySettings::log_level`].
pub const LOG_LEVELS: [&str; 5] = ["error", "warn", "info", "debug", "trace"];

/// Top-level runtime settings for the registry.
// Eq intentionally omitted: `default_generation` holds f64 fields.
#[derive(Debug, Clone, PartialEq, schemars::JsonSchema, Serialize, Deserialize)]
pub struct RegistrySettings {
    /// Default profile applied to agents unless overridden.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_profile: Option<String>,
    /// Whether changes are synchronised to agents automatically.
    #[serde(default)]
    pub auto_sync: bool,
    /// Whether to back up agent files before a sync.
    #[serde(default = "default_true")]
    pub backup_before_sync: bool,
    /// Whether background discovery is enabled.
    #[serde(default)]
    pub background_discovery: bool,
    /// Default generation settings applied by the gateway when omitted by a
    /// request.
    #[serde(default, skip_serializing_if = "DefaultGeneration::is_empty")]
    pub default_generation: DefaultGeneration,
    /// Log verbosity: `error`, `warn`, `info`, `debug` or `trace`.
    ///
    /// Loading is lenient: an unknown value is normalised to `"info"`. The
    /// API validates strictly on `PUT /api/v1/settings`.
    #[serde(
        default = "default_log_level",
        skip_serializing_if = "is_default_log_level",
        deserialize_with = "deserialize_log_level"
    )]
    pub log_level: String,
    /// Whether logs are persisted to disk.
    #[serde(default, skip_serializing_if = "is_false")]
    pub save_logs_to_disk: bool,
    /// Whether usage history is recorded (master recording switch).
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub record_usage_history: bool,
    /// Usage-telemetry retention/ingest settings.
    #[serde(default, skip_serializing_if = "UsageSettings::is_default")]
    pub usage: UsageSettings,
}

fn default_true() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn default_log_level() -> String {
    "info".to_string()
}

fn is_default_log_level(value: &String) -> bool {
    value == "info"
}

/// Lenient log-level deserialiser: unknown or non-string values fall back to
/// `"info"` so older/hand-edited registries always load.
fn deserialize_log_level<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    let candidate = match value {
        Some(serde_json::Value::String(s)) => s,
        _ => return Ok(default_log_level()),
    };
    if LOG_LEVELS.contains(&candidate.as_str()) {
        Ok(candidate)
    } else {
        Ok(default_log_level())
    }
}

impl Default for RegistrySettings {
    fn default() -> Self {
        RegistrySettings {
            default_profile: None,
            auto_sync: false,
            backup_before_sync: true,
            background_discovery: false,
            default_generation: DefaultGeneration::default(),
            log_level: default_log_level(),
            save_logs_to_disk: false,
            record_usage_history: true,
            usage: UsageSettings::default(),
        }
    }
}

/// The canonical registry: one map per entity, keyed by stable id.
///
/// `BTreeMap` is used so serialisation is deterministic (stable key ordering),
/// which keeps diffs and backups tidy.
// Eq intentionally omitted: `deployments`/`profiles` hold f64 (pricing/generation).
#[derive(Debug, Clone, PartialEq, schemars::JsonSchema, Serialize, Deserialize)]
pub struct Registry {
    /// Registry schema version.
    #[serde(default = "default_version")]
    pub version: u32,
    /// JSON Schema location for editors (spec §9.2).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    /// Runtime settings.
    #[serde(default)]
    pub settings: RegistrySettings,
    /// Providers, keyed by provider id.
    #[serde(default)]
    pub providers: BTreeMap<String, Provider>,
    /// Conceptual models, keyed by model id.
    #[serde(default)]
    pub models: BTreeMap<String, Model>,
    /// Deployments, keyed by deployment id.
    #[serde(default)]
    pub deployments: BTreeMap<String, Deployment>,
    /// Profiles, keyed by profile id.
    #[serde(default)]
    pub profiles: BTreeMap<String, Profile>,
    /// Agents, keyed by agent id.
    #[serde(default)]
    pub agents: BTreeMap<String, Agent>,
}

fn default_version() -> u32 {
    1
}

impl Default for Registry {
    fn default() -> Self {
        Registry {
            version: default_version(),
            schema: None,
            settings: RegistrySettings::default(),
            providers: BTreeMap::new(),
            models: BTreeMap::new(),
            deployments: BTreeMap::new(),
            profiles: BTreeMap::new(),
            agents: BTreeMap::new(),
        }
    }
}

impl Registry {
    /// Create an empty registry with the default settings.
    pub fn new() -> Self {
        Registry::default()
    }

    /// Validate referential integrity across the whole registry.
    ///
    /// Returns a list of human-readable problems; empty means the registry is
    /// internally consistent. This is separate from JSON Schema validation,
    /// which checks shape.
    pub fn validate_references(&self) -> Vec<String> {
        let mut problems = Vec::new();

        // Providers: each carries its own validation.
        for (id, provider) in &self.providers {
            for msg in provider.validate() {
                problems.push(format!("providers.{id}: {msg}"));
            }
        }

        // Deployments must reference a known model and provider.
        for (id, dep) in &self.deployments {
            if !self.models.contains_key(&dep.model) {
                problems.push(format!(
                    "deployments.{id}: references unknown model '{}'",
                    dep.model
                ));
            }
            if !self.providers.contains_key(&dep.provider) {
                problems.push(format!(
                    "deployments.{id}: references unknown provider '{}'",
                    dep.provider
                ));
            }
        }

        // Profiles must reference a known deployment.
        for (id, profile) in &self.profiles {
            if !self.deployments.contains_key(&profile.deployment) {
                problems.push(format!(
                    "profiles.{id}: references unknown deployment '{}'",
                    profile.deployment
                ));
            }
            for fallback in &profile.fallbacks {
                if !self.deployments.contains_key(fallback) {
                    problems.push(format!(
                        "profiles.{id}: fallback references unknown deployment '{}'",
                        fallback
                    ));
                }
            }
        }

        // Agents referencing a profile must have that profile defined.
        for (id, agent) in &self.agents {
            if let Some(profile) = &agent.profile {
                if !self.profiles.contains_key(profile) {
                    problems.push(format!(
                        "agents.{id}: references unknown profile '{}'",
                        profile
                    ));
                }
            }
        }

        // A configured default_profile must exist.
        if let Some(profile) = &self.settings.default_profile {
            if !self.profiles.contains_key(profile) {
                problems.push(format!(
                    "settings.default_profile references unknown profile '{}'",
                    profile
                ));
            }
        }

        problems
    }

    /// Convenience: a registry is valid if it has no reference problems.
    pub fn is_valid(&self) -> bool {
        self.validate_references().is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Registry {
        let mut r = Registry::new();
        r.providers.insert(
            "openrouter".into(),
            Provider::hosted(
                "OpenRouter",
                crate::protocol::ProtocolId::openai_chat(),
                "https://openrouter.ai/api/v1",
                crate::provider::Authentication::Bearer {
                    secret_ref: crate::secret::SecretRef::keychain("openrouter"),
                },
            ),
        );
        r.models.insert(
            "glm-53-flash".into(),
            Model::new("GLM-5.3-Flash", ["coding", "reasoning"]),
        );
        r.deployments.insert("glm-flash-openrouter".into(), {
            let mut d = Deployment::new("glm-53-flash", "openrouter", "z-ai/glm-5.3-flash:floor");
            d.limits = crate::deployment::Limits {
                context_window: Some(200_000),
                max_output_tokens: Some(32_000),
            };
            d
        });
        r.profiles.insert(
            "coding".into(),
            Profile::new("Coding", "glm-flash-openrouter"),
        );
        r.agents.insert("opencode".into(), {
            let mut a = Agent::native();
            a.enabled = true;
            a
        });
        r
    }

    #[test]
    fn valid_registry_has_no_problems() {
        assert!(sample().is_valid());
    }

    #[test]
    fn missing_provider_is_flagged() {
        let mut r = sample();
        r.deployments
            .get_mut("glm-flash-openrouter")
            .unwrap()
            .provider = "nope".into();
        let problems = r.validate_references();
        assert!(problems.iter().any(|p| p.contains("unknown provider")));
    }

    #[test]
    fn old_settings_json_loads_with_new_defaults() {
        let settings: RegistrySettings = serde_json::from_value(serde_json::json!({
            "auto_sync": true
        }))
        .expect("old settings load");
        assert!(settings.auto_sync);
        assert!(settings.backup_before_sync);
        assert!(!settings.background_discovery);
        assert!(settings.default_generation.is_empty());
        assert_eq!(settings.log_level, "info");
        assert!(!settings.save_logs_to_disk);
        assert!(settings.record_usage_history);
        assert_eq!(settings.usage, UsageSettings::default());
        assert_eq!(settings.usage.retention_days, None);
        assert_eq!(settings.usage.snapshot_retention_days, Some(365));
        assert!(settings.usage.keep_raw_metadata);
        assert!(!settings.usage.import_agent_sessions);
        assert!(settings.usage.capture_provider_cost_metadata);
    }

    #[test]
    fn unknown_log_level_is_normalised_to_info_on_load() {
        let settings: RegistrySettings = serde_json::from_value(serde_json::json!({
            "log_level": "verbose"
        }))
        .expect("load");
        assert_eq!(settings.log_level, "info");
        let settings: RegistrySettings = serde_json::from_value(serde_json::json!({
            "log_level": "debug"
        }))
        .expect("load");
        assert_eq!(settings.log_level, "debug");
    }

    #[test]
    fn default_settings_serialize_without_new_default_fields() {
        let value = serde_json::to_value(RegistrySettings::default()).unwrap();
        assert!(value.get("default_generation").is_none());
        assert!(value.get("log_level").is_none());
        assert!(value.get("save_logs_to_disk").is_none());
        assert!(value.get("record_usage_history").is_none());
        assert!(value.get("usage").is_none());
    }

    #[test]
    fn custom_usage_settings_roundtrip() {
        let settings = RegistrySettings {
            usage: UsageSettings {
                retention_days: Some(30),
                snapshot_retention_days: None,
                keep_raw_metadata: false,
                import_agent_sessions: true,
                capture_provider_cost_metadata: false,
            },
            ..RegistrySettings::default()
        };
        let value = serde_json::to_value(&settings).unwrap();
        assert_eq!(value["usage"]["retention_days"], 30);
        assert!(value["usage"]["snapshot_retention_days"].is_null());
        let back: RegistrySettings = serde_json::from_value(value).unwrap();
        assert_eq!(back, settings);
    }

    #[test]
    fn missing_profile_reference_is_flagged() {
        let mut r = sample();
        r.agents.get_mut("opencode").unwrap().profile = Some("ghost".into());
        let problems = r.validate_references();
        assert!(problems.iter().any(|p| p.contains("unknown profile")));
    }
}
