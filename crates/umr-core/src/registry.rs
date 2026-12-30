//! Registry root type + referential-integrity validation (spec §9).

use crate::agent::Agent;
use crate::deployment::Deployment;
use crate::model::Model;
use crate::profile::Profile;
use crate::provider::Provider;
use crate::secret::{parse_secret_ref, SecretRef, SecretStore};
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

/// Allowed `settings.arcadedb.database` names for Stage 1 (explicit allow-list).
pub const ALLOWED_ARCADEDB_DATABASES: [&str; 1] = ["umr_experience"];

/// Reserved database names that must never be used by UMR's ArcadeDB client.
pub const RESERVED_ARCADEDB_DATABASES: [&str; 1] = ["frontier_memory"];

/// Per-operation HTTP timeouts for the optional ArcadeDB Stage 1 integration.
#[derive(Debug, Clone, PartialEq, Eq, schemars::JsonSchema, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ArcadedbTimeouts {
    /// Health/status/connect timeout in milliseconds (`500..=5000`).
    pub health_ms: u32,
    /// Stage 1b query timeout in milliseconds (`100..=1000`), the fail-open budget.
    pub query_ms: u32,
    /// Import/migration batch timeout in milliseconds (`10000..=120000`).
    pub batch_ms: u32,
}

impl Default for ArcadedbTimeouts {
    fn default() -> Self {
        Self {
            health_ms: 2000,
            query_ms: 250,
            batch_ms: 30000,
        }
    }
}

impl ArcadedbTimeouts {
    /// Validate timeout ranges; returns human-readable problems.
    pub fn validate(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if !(500..=5000).contains(&self.health_ms) {
            problems.push("timeouts.health_ms must be between 500 and 5000".to_string());
        }
        if !(100..=1000).contains(&self.query_ms) {
            problems.push("timeouts.query_ms must be between 100 and 1000".to_string());
        }
        if !(10000..=120000).contains(&self.batch_ms) {
            problems.push("timeouts.batch_ms must be between 10000 and 120000".to_string());
        }
        problems
    }
}

/// Optional ArcadeDB Stage 1 integration settings (`settings.arcadedb`).
#[derive(Debug, Clone, PartialEq, Eq, schemars::JsonSchema, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ArcadedbSettings {
    /// Master switch (disabled by default: zero network calls when false).
    pub enabled: bool,
    /// Loopback-only ArcadeDB HTTP base URL.
    pub base_url: String,
    /// Database name (allow-listed; reserved eval databases rejected).
    pub database: String,
    /// HTTP Basic auth username.
    pub username: String,
    /// Secret reference for the HTTP Basic auth password (keychain/env only).
    #[schemars(schema_with = "arcadedb_secret_ref_schema")]
    pub password_ref: SecretRef,
    /// Per-operation timeouts.
    pub timeouts: ArcadedbTimeouts,
    /// Blocking HTTP client connection pool size.
    pub max_connections: u32,
}

fn arcadedb_secret_ref_schema(
    generator: &mut schemars::gen::SchemaGenerator,
) -> schemars::schema::Schema {
    <String as schemars::JsonSchema>::json_schema(generator)
}

impl Default for ArcadedbSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            base_url: "http://127.0.0.1:2480".to_string(),
            database: "umr_experience".to_string(),
            username: "root".to_string(),
            password_ref: SecretRef::keychain("arcadedb"),
            timeouts: ArcadedbTimeouts::default(),
            max_connections: 4,
        }
    }
}

impl ArcadedbSettings {
    /// `true` when every field equals its default (omit block when serialising).
    pub fn is_default(&self) -> bool {
        *self == ArcadedbSettings::default()
    }

    /// Validate settings; returns human-readable problems (empty = valid).
    pub fn validate(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if let Err(err) = validate_loopback_base_url(&self.base_url) {
            problems.push(err);
        }
        if let Err(err) = validate_arcadedb_database(&self.database) {
            problems.push(err);
        }
        if self.username.trim().is_empty() {
            problems.push("username must not be empty".to_string());
        }
        if self.password_ref.store == SecretStore::ExternalHelper {
            problems.push(
                "password_ref must use keychain: or environment: (external_helper unsupported)"
                    .to_string(),
            );
        }
        if self.password_ref.key.trim().is_empty() {
            problems.push("password_ref key must not be empty".to_string());
        }
        if parse_secret_ref(&self.password_ref.to_ref_string()).is_none() {
            problems.push("password_ref must be a valid SecretRef".to_string());
        }
        problems.extend(self.timeouts.validate());
        if !(1..=16).contains(&self.max_connections) {
            problems.push("max_connections must be between 1 and 16".to_string());
        }
        problems
    }
}

/// Validate and normalise a loopback-only ArcadeDB base URL.
///
/// Accepts only `http://` or `https://`, host `127.0.0.1`, `localhost` or
/// `[::1]`, an optional port, and an empty or `/` path. Rejects userinfo,
/// query strings, fragments and any non-root path.
pub fn validate_loopback_base_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("base_url must not be empty".to_string());
    }
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .ok_or_else(|| "base_url must start with http:// or https://".to_string())?;
    if rest.contains('@') {
        return Err("base_url must not contain userinfo".to_string());
    }
    if rest.contains('?') || rest.contains('#') {
        return Err("base_url must not contain query strings or fragments".to_string());
    }
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if !path.is_empty() && path != "/" {
        return Err("base_url must not contain a path (only optional trailing /)".to_string());
    }
    if authority.is_empty() {
        return Err("base_url host must not be empty".to_string());
    }
    let (host, port) = if let Some(suffix) = authority.strip_prefix("[::1]") {
        if suffix.is_empty() {
            ("[::1]", None)
        } else if let Some(port) = suffix.strip_prefix(':') {
            ("[::1]", Some(port))
        } else {
            return Err("base_url host must be 127.0.0.1, localhost or [::1]".to_string());
        }
    } else if authority.contains('[') || authority.contains(']') {
        return Err("base_url host must be 127.0.0.1, localhost or [::1]".to_string());
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        if host.is_empty() || port.is_empty() {
            return Err("base_url port must be 1..=65535".to_string());
        }
        (host, Some(port))
    } else {
        (authority, None)
    };
    let valid_host =
        host == "127.0.0.1" || host.eq_ignore_ascii_case("localhost") || host == "[::1]";
    if !valid_host {
        return Err("base_url host must be loopback (127.0.0.1, localhost or [::1])".to_string());
    }
    if let Some(port) = port {
        if port.parse::<u16>().map(|p| p == 0).unwrap_or(true) {
            return Err("base_url port must be 1..=65535".to_string());
        }
    }
    Ok(trimmed.trim_end_matches('/').to_string())
}

/// Validate a Stage 1 ArcadeDB database name against the allow-list.
pub fn validate_arcadedb_database(db: &str) -> Result<(), String> {
    if db.is_empty() || db.len() > 64 {
        return Err("database must be 1..=64 characters".to_string());
    }
    let mut chars = db.chars();
    let first = chars.next().unwrap_or('_');
    if !(first.is_ascii_alphabetic() || first == '_')
        || !chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err("database must match ^[A-Za-z_][A-Za-z0-9_]{0,63}$".to_string());
    }
    if RESERVED_ARCADEDB_DATABASES.contains(&db) {
        return Err(format!(
            "database '{db}' is reserved and may not be used by UMR"
        ));
    }
    if !ALLOWED_ARCADEDB_DATABASES.contains(&db) {
        return Err(format!(
            "database '{db}' is not allow-listed for UMR (allowed: {})",
            ALLOWED_ARCADEDB_DATABASES.join(", ")
        ));
    }
    Ok(())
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
    /// Optional ArcadeDB Stage 1 integration settings (disabled by default).
    #[serde(default, skip_serializing_if = "ArcadedbSettings::is_default")]
    pub arcadedb: ArcadedbSettings,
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
            arcadedb: ArcadedbSettings::default(),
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

        // Optional ArcadeDB Stage 1 settings: validate URL/DB/timeouts/secret ref.
        for msg in self.settings.arcadedb.validate() {
            problems.push(format!("settings.arcadedb: {msg}"));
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
    fn arcadedb_settings_default_omits_block_and_validates() {
        let settings = RegistrySettings::default();
        assert!(!settings.arcadedb.enabled);
        assert!(settings.arcadedb.validate().is_empty());
        assert_eq!(settings.arcadedb.database, "umr_experience");
        assert_eq!(settings.arcadedb.timeouts.query_ms, 250);
        let value = serde_json::to_value(&settings).unwrap();
        assert!(value.get("arcadedb").is_none());
    }

    #[test]
    fn arcadedb_settings_validation_rules() {
        let mut s = ArcadedbSettings {
            enabled: true,
            ..ArcadedbSettings::default()
        };
        assert!(s.validate().is_empty());

        s.base_url = "http://192.168.1.10:2480".to_string();
        assert!(s.validate().iter().any(|p| p.contains("loopback")));
        s.base_url = "http://127.0.0.1:2480/path".to_string();
        assert!(s.validate().iter().any(|p| p.contains("path")));
        s.base_url = "http://user:pass@127.0.0.1:2480".to_string();
        assert!(s.validate().iter().any(|p| p.contains("userinfo")));
        s.base_url = "http://[::1]:2480/".to_string();
        assert!(s.validate().is_empty());

        s.database = "frontier_memory".to_string();
        assert!(s.validate().iter().any(|p| p.contains("reserved")));
        s.database = "other_db".to_string();
        assert!(s.validate().iter().any(|p| p.contains("allow-listed")));
        s.database = "umr_experience".to_string();

        s.password_ref = SecretRef::new(SecretStore::ExternalHelper, "x");
        assert!(s.validate().iter().any(|p| p.contains("external_helper")));
        s.password_ref = SecretRef::keychain("arcadedb");

        s.timeouts.query_ms = 5;
        assert!(s.validate().iter().any(|p| p.contains("query_ms")));
        s.timeouts = ArcadedbTimeouts::default();
        s.max_connections = 0;
        assert!(s.validate().iter().any(|p| p.contains("max_connections")));
    }

    #[test]
    fn arcadedb_settings_unknown_fields_rejected() {
        let err = serde_json::from_value::<ArcadedbSettings>(serde_json::json!({
            "enabled": true,
            "password": "secret"
        }));
        assert!(err.is_err());
    }

    #[test]
    fn missing_profile_reference_is_flagged() {
        let mut r = sample();
        r.agents.get_mut("opencode").unwrap().profile = Some("ghost".into());
        let problems = r.validate_references();
        assert!(problems.iter().any(|p| p.contains("unknown profile")));
    }
}
