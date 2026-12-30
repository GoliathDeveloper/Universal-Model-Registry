//! Read-only Pi coding-agent detection (Milestone 4, increment 2).
//!
//! This module implements a *read-only* detector for the Pi coding agent
//! (Continuum/Lighteart). It never writes to disk: it only reads candidate
//! configuration files, hashes their contents, and reports which providers they
//! declare together with a best-effort view of each provider's credential
//! status.
//!
//! The public surface is deliberately small:
//!
//! * [`parse_pi_config`] — pure JSON/JSONC parsing.
//! * [`pi_model_status`] — credential status for a single provider.
//! * [`detect_pi`] — locate and inspect Pi on the current machine.
//! * [`detect_pi_in`] — same, against an explicit base directory (used by
//!   tests so they never mutate the process working directory).

use std::collections::{hash_map::DefaultHasher, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

use crate::import_adapter::{
    import_providers_from_agents, opencode_credential_to_expression, ImportAdapter,
};
use crate::types::{
    AgentKind, AgentProvider, ConfigFormat, ImportNotes, ImportableProvider, ParsedAgentConfig,
    ProposedOwnership,
};

use serde::{Deserialize, Serialize};
use serde_json::{Map as JsonMap, Value as JsonValue};

use crate::error::{AdapterError, AdapterResult};
use crate::types::{AgentInstallation, ConfigFile, CredentialStatus, CredentialStatusKind};

/// A single Pi provider/model entry as it appears (or is normalized) in config.
///
/// Field access is intentionally alias-tolerant so that configs using
/// `baseUrl`/`baseURL`/`url`, `apiKey`, `displayName`, etc. all resolve, mirroring
/// [`crate::opencode::OpencodeProvider`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PiModel {
    /// Stable provider/model id (e.g. `anthropic/claude-3-5-sonnet`).
    #[serde(alias = "id")]
    pub id: String,
    /// Human-readable provider name. Accepts `provider`.
    #[serde(alias = "provider")]
    pub provider: Option<String>,
    /// Base URL. Accepts `api_base`, `baseUrl`, `baseURL`, `url`.
    #[serde(
        alias = "api_base",
        alias = "baseUrl",
        alias = "baseURL",
        alias = "url"
    )]
    pub api_base: Option<String>,
    /// Credential. Accepts `api_key`, `apiKey`.
    #[serde(alias = "api_key", alias = "apiKey")]
    pub api_key: Option<String>,
    /// Human-readable display name. Accepts `display_name`, `displayName`.
    #[serde(alias = "display_name", alias = "displayName")]
    pub display_name: Option<String>,
    /// Whether this is the provider's default model. Missing key defaults to
    /// `false` (serde default).
    #[serde(default, alias = "default")]
    pub default: bool,
    /// Unknown/extra model fields (reasoning, input, contextWindow, maxTokens,
    /// cost, …), preserved across round-trips.
    #[serde(flatten, default, skip_serializing_if = "JsonMap::is_empty")]
    pub extra: JsonMap<String, JsonValue>,
}

/// Which on-disk shape a Pi config used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PiFormat {
    /// Legacy `models: [...]` flat list (the default).
    #[default]
    LegacyModels,
    /// Real-world `~/.pi/agent/models.json` `providers: { "<id>": {…} }` map.
    ProvidersMap,
}

/// Preserved metadata for one provider entry in `models.json` providers-map form.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PiProviderMeta {
    /// Provider key in the `providers` map.
    pub id: String,
    /// Provider-level `name`.
    pub name: Option<String>,
    /// Provider-level `baseUrl`.
    pub base_url: Option<String>,
    /// Provider-level `apiKey`.
    pub api_key: Option<String>,
    /// Provider-level `api` (e.g. `openai-completions`).
    pub api: Option<String>,
    /// Unknown provider-level fields, preserved on write.
    pub extra: JsonMap<String, JsonValue>,
}

/// Top-level Pi configuration document.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PiConfig {
    /// Providers/models declared by the config. Missing key yields an empty list.
    pub models: Vec<PiModel>,
    /// Shape this config was parsed from (controls serialization).
    pub format: PiFormat,
    /// Preserved provider-level metadata for map-format configs.
    pub provider_meta: Vec<PiProviderMeta>,
    /// Unknown top-level fields (e.g. `$schema`), preserved on write.
    pub extra: JsonMap<String, JsonValue>,
}

/// Primary (real-world) Pi provider file relative to a base dir.
const MODELS_FILENAME: &str = ".pi/agent/models.json";
/// Legacy Pi config file relative to a base dir.
const CONFIG_FILENAME: &str = ".pi/agent/settings.json";

fn take_pi_string(obj: &mut JsonMap<String, JsonValue>, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(value) = obj.remove(*key) {
            return match value {
                JsonValue::String(s) => Some(s),
                JsonValue::Null => None,
                other => Some(other.to_string()),
            };
        }
    }
    None
}

fn pi_json_type_name(value: &JsonValue) -> &'static str {
    match value {
        JsonValue::Null => "null",
        JsonValue::Bool(_) => "a boolean",
        JsonValue::Number(_) => "a number",
        JsonValue::String(_) => "a string",
        JsonValue::Array(_) => "a sequence",
        JsonValue::Object(_) => "a map",
    }
}

impl<'de> Deserialize<'de> for PiConfig {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        use serde::de::Error;
        let value = JsonValue::deserialize(deserializer)?;
        let mut obj = match value {
            JsonValue::Object(m) => m,
            other => {
                return Err(D::Error::custom(format!(
                    "invalid type: {}, expected a map",
                    pi_json_type_name(&other)
                )))
            }
        };

        let providers_value = obj.remove("providers");
        if let Some(pv) = providers_value {
            match pv {
                JsonValue::Null => {}
                JsonValue::Object(pmap) => {
                    let mut models: Vec<PiModel> = Vec::new();
                    let mut metas: Vec<PiProviderMeta> = Vec::new();
                    for (provider_id, pval) in pmap {
                        let mut pobj = match pval {
                            JsonValue::Object(m) => m,
                            other => {
                                return Err(D::Error::custom(format!(
                                    "invalid type for provider '{provider_id}': {}, expected a map",
                                    pi_json_type_name(&other)
                                )))
                            }
                        };
                        let name = take_pi_string(&mut pobj, &["name", "display_name"]);
                        let base_url = take_pi_string(
                            &mut pobj,
                            &["baseUrl", "baseURL", "api_base", "apiBase", "url"],
                        );
                        let api_key = take_pi_string(&mut pobj, &["apiKey", "api_key"]);
                        let api = take_pi_string(&mut pobj, &["api"]);
                        let models_val = pobj.remove("models");
                        let provider_extra = pobj;

                        if let Some(mv) = models_val {
                            match mv {
                                JsonValue::Null => {}
                                JsonValue::Array(items) => {
                                    for item in items {
                                        match item {
                                            JsonValue::String(s) => push_pi_model(
                                                &mut models,
                                                PiModel {
                                                    id: s,
                                                    provider: Some(provider_id.clone()),
                                                    api_base: base_url.clone(),
                                                    api_key: api_key.clone(),
                                                    display_name: None,
                                                    default: false,
                                                    extra: JsonMap::new(),
                                                },
                                            ),
                                            JsonValue::Object(mut mobj) => {
                                                let id = take_pi_string(
                                                    &mut mobj,
                                                    &["id", "modelID", "model_id"],
                                                )
                                                .ok_or_else(|| {
                                                    D::Error::custom(format!(
                                                        "model in provider '{provider_id}' is missing an id"
                                                    ))
                                                })?;
                                                let display_name = take_pi_string(
                                                    &mut mobj,
                                                    &["name", "display_name", "displayName"],
                                                );
                                                let default = mobj
                                                    .remove("default")
                                                    .and_then(|v| v.as_bool())
                                                    .unwrap_or(false);
                                                let model_base = take_pi_string(
                                                    &mut mobj,
                                                    &[
                                                        "api_base", "baseUrl", "baseURL", "url",
                                                    ],
                                                )
                                                .or_else(|| base_url.clone());
                                                let model_key = take_pi_string(
                                                    &mut mobj,
                                                    &["apiKey", "api_key"],
                                                )
                                                .or_else(|| api_key.clone());
                                                let provider = take_pi_string(
                                                    &mut mobj,
                                                    &["provider"],
                                                )
                                                .or_else(|| Some(provider_id.clone()));
                                                push_pi_model(
                                                    &mut models,
                                                    PiModel {
                                                        id,
                                                        provider,
                                                        api_base: model_base,
                                                        api_key: model_key,
                                                        display_name,
                                                        default,
                                                        extra: mobj,
                                                    },
                                                );
                                            }
                                            other => {
                                                return Err(D::Error::custom(format!(
                                                    "invalid model entry in provider '{provider_id}': expected object, got {}",
                                                    pi_json_type_name(&other)
                                                )))
                                            }
                                        }
                                    }
                                }
                                other => {
                                    return Err(D::Error::custom(format!(
                                        "invalid type for provider '{provider_id}'.models: {}, expected a sequence",
                                        pi_json_type_name(&other)
                                    )))
                                }
                            }
                        }

                        metas.push(PiProviderMeta {
                            id: provider_id,
                            name,
                            base_url,
                            api_key,
                            api,
                            extra: provider_extra,
                        });
                    }
                    let extra = obj;
                    return Ok(PiConfig {
                        models,
                        format: PiFormat::ProvidersMap,
                        provider_meta: metas,
                        extra,
                    });
                }
                other => {
                    return Err(D::Error::custom(format!(
                        "invalid type: {}, expected a map for providers",
                        pi_json_type_name(&other)
                    )))
                }
            }
        }

        let models = match obj.remove("models") {
            None | Some(JsonValue::Null) => Vec::new(),
            Some(JsonValue::Array(items)) => {
                let mut models = Vec::with_capacity(items.len());
                for item in items {
                    let model: PiModel = serde_json::from_value(item)
                        .map_err(|e| D::Error::custom(e.to_string()))?;
                    models.push(model);
                }
                models
            }
            Some(other) => {
                return Err(D::Error::custom(format!(
                    "invalid type: {}, expected a sequence for models",
                    pi_json_type_name(&other)
                )))
            }
        };

        Ok(PiConfig {
            models,
            format: PiFormat::LegacyModels,
            provider_meta: Vec::new(),
            extra: obj,
        })
    }
}

fn push_pi_model(models: &mut Vec<PiModel>, model: PiModel) {
    models.push(model);
}

impl PiConfig {
    /// Group models by their parent provider key (for providers-map writes).
    fn grouped_models(&self) -> Vec<(String, Vec<&PiModel>)> {
        let mut order: Vec<String> = Vec::new();
        let mut groups: std::collections::HashMap<String, Vec<&PiModel>> =
            std::collections::HashMap::new();
        for meta in &self.provider_meta {
            if !groups.contains_key(&meta.id) {
                groups.insert(meta.id.clone(), Vec::new());
                order.push(meta.id.clone());
            }
        }
        for m in &self.models {
            let key = m.provider.clone().unwrap_or_else(|| m.id.clone());
            if !groups.contains_key(&key) {
                groups.insert(key.clone(), Vec::new());
                order.push(key.clone());
            }
            groups.get_mut(&key).expect("group inserted").push(m);
        }
        order
            .into_iter()
            .map(|id| {
                let group = groups.remove(&id).unwrap_or_default();
                (id, group)
            })
            .collect()
    }
}

impl Serialize for PiConfig {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut root = JsonMap::new();
        match self.format {
            PiFormat::LegacyModels => {
                for (k, v) in &self.extra {
                    root.insert(k.clone(), v.clone());
                }
                let models: Vec<JsonValue> = self
                    .models
                    .iter()
                    .map(|m| {
                        let mut obj = JsonMap::new();
                        obj.insert("id".to_string(), JsonValue::String(m.id.clone()));
                        if let Some(v) = &m.provider {
                            obj.insert("provider".to_string(), JsonValue::String(v.clone()));
                        }
                        if let Some(v) = &m.api_base {
                            obj.insert("api_base".to_string(), JsonValue::String(v.clone()));
                        }
                        if let Some(v) = &m.api_key {
                            obj.insert("api_key".to_string(), JsonValue::String(v.clone()));
                        }
                        if let Some(v) = &m.display_name {
                            obj.insert("display_name".to_string(), JsonValue::String(v.clone()));
                        }
                        obj.insert("default".to_string(), JsonValue::Bool(m.default));
                        for (k, v) in &m.extra {
                            obj.insert(k.clone(), v.clone());
                        }
                        JsonValue::Object(obj)
                    })
                    .collect();
                root.insert("models".to_string(), JsonValue::Array(models));
            }
            PiFormat::ProvidersMap => {
                for (k, v) in &self.extra {
                    root.insert(k.clone(), v.clone());
                }
                let mut pmap = JsonMap::new();
                for (id, group) in self.grouped_models() {
                    let meta = self.provider_meta.iter().find(|m| m.id == id);
                    let mut pobj = JsonMap::new();
                    if let Some(name) = meta.and_then(|m| m.name.clone()) {
                        pobj.insert("name".to_string(), JsonValue::String(name));
                    }
                    let base_url = group
                        .iter()
                        .find_map(|m| m.api_base.clone())
                        .or_else(|| meta.and_then(|m| m.base_url.clone()));
                    if let Some(v) = base_url {
                        pobj.insert("baseUrl".to_string(), JsonValue::String(v));
                    }
                    let api_key = group
                        .iter()
                        .find_map(|m| m.api_key.clone())
                        .or_else(|| meta.and_then(|m| m.api_key.clone()));
                    if let Some(v) = api_key {
                        pobj.insert("apiKey".to_string(), JsonValue::String(v));
                    }
                    if let Some(api) = meta.and_then(|m| m.api.clone()) {
                        pobj.insert("api".to_string(), JsonValue::String(api));
                    }
                    if let Some(meta) = meta {
                        for (k, v) in &meta.extra {
                            pobj.insert(k.clone(), v.clone());
                        }
                    }
                    let mut marr = Vec::with_capacity(group.len());
                    for m in group {
                        let mut mobj = JsonMap::new();
                        mobj.insert("id".to_string(), JsonValue::String(m.id.clone()));
                        if let Some(v) = &m.display_name {
                            mobj.insert("name".to_string(), JsonValue::String(v.clone()));
                        }
                        if m.default {
                            mobj.insert("default".to_string(), JsonValue::Bool(true));
                        }
                        for (k, v) in &m.extra {
                            mobj.insert(k.clone(), v.clone());
                        }
                        marr.push(JsonValue::Object(mobj));
                    }
                    pobj.insert("models".to_string(), JsonValue::Array(marr));
                    pmap.insert(id, JsonValue::Object(pobj));
                }
                root.insert("providers".to_string(), JsonValue::Object(pmap));
            }
        }
        JsonValue::Object(root).serialize(serializer)
    }
}

/// Environment variables that commonly carry Pi-related credentials.
const KNOWN_ENV_VARS: [&str; 3] = ["ANTHROPIC_API_KEY", "OPENAI_API_KEY", "GEMINI_API_KEY"];

/// Parse Pi configuration text into a [`PiConfig`].
///
/// Accepts both strict JSON (`application/json`) and JSONC
/// (`application/jsonc`, the on-disk Pi format which allows trailing commas and
/// line comments). Parsing failures are reported as [`AdapterError::Parse`]; the
/// caller decides whether a missing file is "not installed" rather than a parse
/// error.
pub fn parse_pi_config(content: &str) -> AdapterResult<PiConfig> {
    // `serde_json` does not understand comments/trailing commas. Strip a leading
    // `//` line comment and a trailing comma before a `}`/`]`, then let serde do
    // the real work. We keep the transform minimal and defensive.
    let normalized = normalize_jsonc(content);
    let config: PiConfig =
        serde_json::from_str(&normalized).map_err(|e| AdapterError::Parse(e.to_string()))?;
    Ok(config)
}

/// Credential status for a single Pi provider/model.
///
/// * A non-empty literal `api_key` is [`CredentialStatusKind::Present`].
/// * A value that looks like an environment reference (`${VAR}` / `$VAR`) is
///   [`CredentialStatusKind::EnvironmentRef`].
/// * Otherwise (no key, or an empty key) it is [`CredentialStatusKind::Missing`].
pub fn pi_model_status(model: &PiModel) -> CredentialStatus {
    let status = match &model.api_key {
        Some(raw) if !raw.trim().is_empty() => {
            if raw.starts_with("${") || raw.starts_with('$') {
                CredentialStatusKind::EnvironmentRef
            } else {
                CredentialStatusKind::Present
            }
        }
        _ => CredentialStatusKind::Missing,
    };

    // Use the provider id (falling back to the model id) as the label, matching
    // the OpenCode adapter's choice of label == id.
    let label = model.provider.clone().unwrap_or_else(|| model.id.clone());

    CredentialStatus {
        provider: model.id.clone(),
        label,
        status,
    }
}

/// Detect Pi installations on the current machine.
///
/// Reads `{HOME}/.pi/agent/models.json` (primary) or legacy
/// `{HOME}/.pi/agent/settings.json` read-only. Returns a single
/// [`AgentInstallation`] if a config file was found, or
/// [`AdapterError::NotInstalled`] if none exists.
pub fn detect_pi() -> AdapterResult<Vec<AgentInstallation>> {
    let home = std::env::var("HOME").map_err(|_| AdapterError::NotInstalled)?;
    let base = PathBuf::from(home);
    detect_pi_in(&base)
}

/// Read-only Pi detection against an explicit base directory.
///
/// Candidate paths, in order, read-only:
///
/// ```text
/// {base}/.pi/agent/models.json      (providers-map format, primary)
/// {base}/.pi/agent/settings.json    (legacy `models` fallback)
/// ```
///
/// When `models.json` exists it is used; otherwise `settings.json` is used only
/// if it parses to a legacy models config. Returns `Err(NotInstalled)` when no
/// suitable candidate exists.
pub fn detect_pi_in(base: &Path) -> AdapterResult<Vec<AgentInstallation>> {
    let models_candidate = base.join(MODELS_FILENAME);
    let legacy_candidate = base.join(CONFIG_FILENAME);

    let (candidate, bytes, content) = match read_file_if_present(&models_candidate)? {
        Some((bytes, content)) => (models_candidate, bytes, content),
        None => match read_file_if_present(&legacy_candidate)? {
            Some((bytes, content)) => {
                // Only fall back to settings.json when it carries a legacy
                // `models` section; a defaults-only settings.json is not a Pi
                // provider configuration.
                if !legacy_settings_has_models(&content) {
                    return Err(AdapterError::NotInstalled);
                }
                (legacy_candidate, bytes, content)
            }
            None => return Err(AdapterError::NotInstalled),
        },
    };

    // A config file that exists but does not parse is a read problem the operator
    // must resolve; it does not count as "found and parsed" and is skipped for
    // installation purposes.
    let config = match parse_pi_config(&content) {
        Ok(config) => config,
        Err(AdapterError::Parse(_)) => return Err(AdapterError::NotInstalled),
        Err(e) => return Err(e),
    };

    let config_path = canonicalize_for_display(&candidate);
    let config_file = ConfigFile {
        path: config_path.clone(),
        format: format_hint(&candidate),
        content_hash: hash_bytes(&bytes),
    };
    let _ = &config_file;
    let _ = &config;

    let installation = AgentInstallation {
        id: "pi".to_string(),
        display_name: "Pi".to_string(),
        config_paths: vec![config_path],
        env_vars: KNOWN_ENV_VARS.iter().map(|s| s.to_string()).collect(),
    };

    Ok(vec![installation])
}

/// Read `path` if it exists and is a regular file; `Ok(None)` when absent or a
/// directory. IO errors other than NotFound are surfaced.
fn read_file_if_present(path: &Path) -> AdapterResult<Option<(Vec<u8>, String)>> {
    let meta = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(AdapterError::io(path.to_string_lossy().into_owned(), e)),
    };
    if !meta.is_file() {
        return Ok(None);
    }
    let bytes = std::fs::read(path)
        .map_err(|e| AdapterError::io(path.to_string_lossy().into_owned(), e))?;
    let content = String::from_utf8_lossy(&bytes).into_owned();
    Ok(Some((bytes, content)))
}

/// Whether a legacy `settings.json` text carries a top-level `models` key.
fn legacy_settings_has_models(content: &str) -> bool {
    let normalized = normalize_jsonc(content);
    match serde_json::from_str::<JsonValue>(&normalized) {
        Ok(JsonValue::Object(obj)) => obj.contains_key("models"),
        _ => false,
    }
}

/// Return the list of provider ids declared by a config's contents.
///
/// This is a convenience for callers that want to know *what* a config declares
/// without re-parsing. It is read-only by construction.
pub fn pi_provider_ids(config: &PiConfig) -> Vec<String> {
    config
        .models
        .iter()
        .map(|m| m.provider.clone().unwrap_or_else(|| m.id.clone()))
        .collect()
}

/// Build the list of credential statuses for every provider in a config.
pub fn pi_credentials(config: &PiConfig) -> Vec<CredentialStatus> {
    config.models.iter().map(pi_model_status).collect()
}

/// Best-effort absolute/canonical path for display.
///
/// We never require the path to exist (tests use temp dirs that may be removed),
/// so we only absolutize rather than canonicalize.
fn canonicalize_for_display(path: &Path) -> String {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    // Normalize `.`/`..` segments without touching the filesystem.
    normalize_path(&abs).to_string_lossy().into_owned()
}

/// Deterministic content hash for drift detection.
///
/// Uses [`DefaultHasher`] (no extra dependency). The output is hex-encoded for
/// stable, human-readable storage.
fn hash_bytes(bytes: &[u8]) -> String {
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// Format hint derived from a file's extension.
fn format_hint(path: &Path) -> String {
    match path.extension().and_then(|e| e.to_str()) {
        Some("jsonc") => "jsonc".to_string(),
        _ => "json".to_string(),
    }
}

/// Strip leading `//` line comments and trailing commas so `serde_json` can
/// parse Pi's JSONC as plain JSON. Deliberately conservative: only the simplest,
/// most common forms are handled, and anything we cannot safely normalize is
/// returned unchanged so the real parser reports the error.
fn normalize_jsonc(input: &str) -> String {
    let mut out = String::with_capacity(input.len());

    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        // Skip a `//` line comment.
        if c == '/' {
            if chars.peek() == Some(&'/') {
                for n in chars.by_ref() {
                    if n == '\n' {
                        break;
                    }
                }
                continue;
            }
            // A single `/` is not a comment; keep it.
            out.push(c);
            continue;
        }
        // A `/* */` block comment.
        if c == '/' && chars.peek() == Some(&'*') {
            chars.next();
            while let Some(n) = chars.next() {
                if n == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    break;
                }
            }
            continue;
        }
        // Preserve string contents verbatim (comments/trailing commas inside a
        // string literal are not comments).
        if c == '"' {
            out.push(c);
            while let Some(n) = chars.next() {
                out.push(n);
                if n == '\\' {
                    if let Some(esc) = chars.next() {
                        out.push(esc);
                    }
                    continue;
                }
                if n == '"' {
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }

    // Drop trailing commas: any comma whose next non-whitespace character is a
    // closing `}` or `]` is removed. We re-scan the comment-stripped output so
    // the lookahead naturally handles whitespace/newlines between the comma and
    // the closing bracket.
    strip_trailing_commas(&out)
}

/// Remove trailing commas from a JSON string.
///
/// Look past whitespace; drop the comma if a closing bracket follows.
fn strip_trailing_commas(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c != ',' {
            out.push(c);
            continue;
        }
        // Look past whitespace; drop the comma if a closing bracket follows.
        let mut peek = chars.clone();
        while let Some(&w) = peek.peek() {
            if w.is_whitespace() {
                peek.next();
                continue;
            }
            break;
        }
        match peek.next() {
            Some('}') | Some(']') => continue,
            _ => out.push(','),
        }
    }
    out
}

/// Normalize a path buffer's `.`/`..` segments without touching the filesystem.
fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        use std::path::Component;
        match comp {
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp);
                }
            }
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// The Pi [`ImportAdapter`] (spec §11.4). Parses `~/.pi/agent/settings.json`.
///
/// Pi declares a flat list of models; we group them into one importable
/// provider per provider id (the model's `provider`, or the `provider/` prefix
/// of its id) so the registry sees the same provider→models shape as OpenCode.
pub struct PiAdapter;

impl PiAdapter {
    /// Map a Pi model to its provider id.
    fn model_provider(m: &PiModel) -> String {
        m.provider
            .clone()
            .unwrap_or_else(|| m.id.split('/').next().unwrap_or(&m.id).to_string())
    }
}

impl ImportAdapter for PiAdapter {
    fn agent(&self) -> AgentKind {
        AgentKind::Pi
    }

    fn parse_config(&self, contents: &str) -> AdapterResult<ParsedAgentConfig> {
        let config = parse_pi_config(contents)?;
        Ok(pi_config_to_agent_config(&config))
    }

    fn import_providers(
        &self,
        config: &ParsedAgentConfig,
    ) -> Vec<(ImportableProvider, ProposedOwnership)> {
        import_providers_from_agents(&config.providers)
    }

    fn import_notes(&self, config: &ParsedAgentConfig) -> ImportNotes {
        let mut notes = ImportNotes::default();
        let mut seen = HashSet::new();
        for p in &config.providers {
            if !seen.insert(p.id.clone()) {
                notes.unsupported.push(format!(
                    "duplicate provider '{}' in one config; importing first occurrence",
                    p.id
                ));
                continue;
            }
            let has_endpoint = p.base_url.as_deref().is_some_and(|s| !s.trim().is_empty());
            if !has_endpoint && !crate::import_adapter::credential_is_importable(&p.credential) {
                notes.unsupported.push(format!(
                    "provider '{}' cannot become a Provider: no endpoint and no credential",
                    p.id
                ));
            }
        }
        notes.unsupported.sort();
        notes
    }
}

/// Parse Pi config text and, when the OpenCode Go console extension/setup is
/// detected, append the `opencode-go` provider from the catalog.
///
/// Pure over `(content, opencode_go_detected)`; filesystem detection lives in
/// [`crate::opencode_go::detect_opencode_go_in`].
pub fn parse_pi_with_opencode_go(
    content: &str,
    opencode_go_detected: bool,
) -> AdapterResult<ParsedAgentConfig> {
    let config = parse_pi_config(content)?;
    let mut parsed = pi_config_to_agent_config(&config);
    if opencode_go_detected {
        crate::opencode_go::merge_opencode_go_agent_provider(&mut parsed.providers, &[], true);
    }
    Ok(parsed)
}

/// Plan a Pi import from raw config text, optionally including `opencode-go`
/// when the console extension/setup is detected. Pure.
pub fn plan_pi_import_with_opencode_go(
    content: &str,
    installation: &AgentInstallation,
    opencode_go_detected: bool,
) -> AdapterResult<crate::types::ImportProposal> {
    let parsed = parse_pi_with_opencode_go(content, opencode_go_detected)?;
    Ok(PiAdapter.plan_import(installation, &parsed))
}

/// Group Pi models into providers and translate them into [`AgentProvider`]s.
fn pi_config_to_agent_config(config: &PiConfig) -> ParsedAgentConfig {
    let mut order: Vec<String> = Vec::new();
    let mut groups: std::collections::HashMap<String, Vec<&PiModel>> =
        std::collections::HashMap::new();
    for m in &config.models {
        let provider = PiAdapter::model_provider(m);
        groups.entry(provider.clone()).or_default().push(m);
        if !order.contains(&provider) {
            order.push(provider);
        }
    }
    let mut providers: Vec<AgentProvider> = order
        .into_iter()
        .map(|provider| {
            let models = &groups[&provider];
            let first = models[0];
            AgentProvider {
                id: provider,
                display_name: first
                    .display_name
                    .clone()
                    .unwrap_or_else(|| first.id.clone()),
                base_url: first.api_base.clone(),
                credential: opencode_credential_to_expression(first.api_key.as_deref()),
                models: models.iter().map(|m| m.id.clone()).collect(),
            }
        })
        .collect();
    crate::import_adapter::fill_known_provider_defaults(&mut providers);
    ParsedAgentConfig {
        agent: AgentKind::Pi,
        config_path: String::new(),
        format: ConfigFormat::Jsonc,
        providers,
        env_vars: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn model(id: &str, api_key: Option<&str>) -> PiModel {
        PiModel {
            id: id.to_string(),
            api_key: api_key.map(|s| s.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn parse_extracts_models_and_aliases() {
        let json = r#"{
            "models": [
                {
                    "id": "anthropic/claude-3-5-sonnet",
                    "provider": "anthropic",
                    "baseUrl": "https://api.anthropic.com",
                    "apiKey": "sk-abc",
                    "default": false,
                    "displayName": "Claude 3.5 Sonnet"
                },
                {
                    "id": "google/gemini",
                    "provider": "google",
                    "baseURL": "https://google.googleapis.com",
                    "apiKey": "${GEMINI_API_KEY}"
                },
                {
                    "id": "local/model"
                }
            ]
        }"#;

        let config = parse_pi_config(json).expect("parse should succeed");
        assert_eq!(config.models.len(), 3);

        let claude = &config.models[0];
        assert_eq!(claude.id, "anthropic/claude-3-5-sonnet");
        assert_eq!(claude.provider.as_deref(), Some("anthropic"));
        assert_eq!(
            claude.api_base.as_deref(),
            Some("https://api.anthropic.com")
        );
        assert_eq!(claude.api_key.as_deref(), Some("sk-abc"));
        assert_eq!(claude.display_name.as_deref(), Some("Claude 3.5 Sonnet"));
        assert!(!claude.default);

        let gemini = &config.models[1];
        assert_eq!(
            gemini.api_base.as_deref(),
            Some("https://google.googleapis.com")
        );
        assert_eq!(gemini.api_key.as_deref(), Some("${GEMINI_API_KEY}"));

        // A model with only an id should parse without the optionals.
        let local = &config.models[2];
        assert_eq!(local.id, "local/model");
        assert!(local.api_key.is_none());
    }

    #[test]
    fn parse_handles_jsonc_comments_and_trailing_commas() {
        let jsonc = r#"{
            // a leading comment
            "models": [
                {
                    "id": "anthropic/claude",
                    "apiKey": "k1",   // trailing line comment
                },
            ], // trailing comma after the array
        }"#;
        let config = parse_pi_config(jsonc).expect("jsonc should parse");
        assert_eq!(config.models.len(), 1);
        assert_eq!(config.models[0].id, "anthropic/claude");
        assert_eq!(config.models[0].api_key.as_deref(), Some("k1"));
    }

    #[test]
    fn parse_empty_and_missing_models() {
        let config = parse_pi_config("{}").expect("empty object parses");
        assert!(config.models.is_empty());

        let config = parse_pi_config(r#"{"models": []}"#).expect("empty array parses");
        assert!(config.models.is_empty());
    }

    #[test]
    fn parse_reports_errors() {
        let err = parse_pi_config("not json at all").unwrap_err();
        match err {
            AdapterError::Parse(_) => {}
            other => panic!("expected Parse, got {other:?}"),
        }
    }

    #[test]
    fn pi_model_status_present_literal() {
        let status = pi_model_status(&model("anthropic/x", Some("sk-live-123")));
        assert_eq!(status.provider, "anthropic/x");
        assert_eq!(status.status, CredentialStatusKind::Present);
    }

    #[test]
    fn pi_model_status_environment_ref() {
        let status = pi_model_status(&model("anthropic/x", Some("${ANTHROPIC_API_KEY}")));
        assert_eq!(status.status, CredentialStatusKind::EnvironmentRef);

        let status = pi_model_status(&model("anthropic/x", Some("$ANTHROPIC_API_KEY")));
        assert_eq!(status.status, CredentialStatusKind::EnvironmentRef);
    }

    #[test]
    fn pi_model_status_missing() {
        let status = pi_model_status(&model("local/x", None));
        assert_eq!(status.status, CredentialStatusKind::Missing);

        let status = pi_model_status(&model("empty", Some("   ")));
        assert_eq!(status.status, CredentialStatusKind::Missing);
    }

    #[test]
    fn detect_in_fixture_finds_installation() {
        let dir = std::env::temp_dir().join(format!("umr-pi-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");

        // Write .pi/agent/settings.json in the base dir.
        let config_text = r#"
            {
                // synthetic fixture
                "models": [
                    {
                        "id": "anthropic/claude-3-5-sonnet",
                        "provider": "anthropic",
                        "apiKey": "sk-fixture"
                    },
                    {
                        "id": "google/gemini",
                        "provider": "google",
                        "apiKey": "${GEMINI_API_KEY}"
                    }
                ]
            }
        "#;
        let config_path = dir.join(".pi").join("agent").join("settings.json");
        fs::create_dir_all(config_path.parent().expect("parent dir")).expect("temp dir");
        fs::write(&config_path, config_text).expect("write fixture");

        let installations = detect_pi_in(&dir).expect("fixture should be detected");
        assert_eq!(installations.len(), 1);
        let installation = &installations[0];
        assert_eq!(installation.id, "pi");
        assert_eq!(installation.display_name, "Pi");
        assert_eq!(installation.config_paths.len(), 1);
        assert_eq!(installation.config_paths[0], config_path.to_string_lossy());
        // env_vars populated.
        assert!(installation
            .env_vars
            .contains(&"ANTHROPIC_API_KEY".to_string()));
        assert!(installation
            .env_vars
            .contains(&"GEMINI_API_KEY".to_string()));

        // The two providers were parsed; one Present, one EnvironmentRef.
        let providers = parse_pi_config(config_text).expect("parse fixture");
        let statuses = pi_credentials(&providers);
        assert_eq!(statuses.len(), 2);
        assert_eq!(statuses[0].status, CredentialStatusKind::Present);
        assert_eq!(statuses[1].status, CredentialStatusKind::EnvironmentRef);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_missing_returns_not_installed() {
        let dir = std::env::temp_dir().join(format!("umr-pi-empty-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");

        let err = detect_pi_in(&dir).unwrap_err();
        assert!(matches!(err, AdapterError::NotInstalled));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn provider_ids_and_credentials_helpers() {
        let config = parse_pi_config(
            r#"{"models":[
                {"id":"a/x","provider":"a"},
                {"id":"b/y","provider":"b"}
            ]}"#,
        )
        .expect("parse");
        assert_eq!(
            pi_provider_ids(&config),
            vec!["a".to_string(), "b".to_string()]
        );
        assert_eq!(pi_credentials(&config).len(), 2);
    }

    #[test]
    fn pi_adapter_groups_models_into_single_provider() {
        let installation = AgentInstallation {
            id: "pi".to_string(),
            display_name: "Pi".to_string(),
            config_paths: vec![".pi/agent/settings.json".to_string()],
            env_vars: vec!["ANTHROPIC_API_KEY".to_string()],
        };
        let adapter = PiAdapter;
        let json = r#"{"models":[
            {"id":"anthropic/claude-3-5-sonnet","provider":"anthropic","api_base":"https://api.anthropic.com","api_key":"sk-live"},
            {"id":"anthropic/claude-haiku","provider":"anthropic","api_key":"${ANTHROPIC_API_KEY}"}
        ]}"#;
        let config = adapter.parse_config(json).expect("parse");
        assert_eq!(config.agent, AgentKind::Pi);
        // Both models share provider "anthropic" -> one importable provider.
        assert_eq!(config.providers.len(), 1);
        let provider = &config.providers[0];
        assert_eq!(provider.id, "anthropic");
        assert_eq!(provider.models.len(), 2);
        assert!(crate::import_adapter::credential_is_importable(
            &provider.credential
        ));

        let proposal = adapter.plan_import(&installation, &config);
        let ids: Vec<String> = proposal.providers.iter().map(|p| p.id.clone()).collect();
        assert_eq!(ids, vec!["anthropic".to_string()]);
    }

    const PI_MAP_FIXTURE: &str = r#"{
        "$schema": "https://example.invalid/models.schema.json",
        "providers": {
            "llama-local": {
                "name": "Llama.app",
                "baseUrl": "http://127.0.0.1:9931/v1",
                "apiKey": "local",
                "api": "openai-completions",
                "models": [
                    {
                        "id": "openmlx/model-a",
                        "name": "Model A",
                        "reasoning": false,
                        "input": ["text"],
                        "contextWindow": 131072,
                        "maxTokens": 8192,
                        "cost": { "input": 0, "output": 0 }
                    },
                    {
                        "id": "openmlx/model-b"
                    }
                ]
            },
            "openrouter": {
                "models": [
                    { "id": "z-ai/glm-5.3-flash:floor", "name": "GLM" }
                ]
            }
        }
    }"#;

    #[test]
    fn parse_providers_map_fixture() {
        let config = parse_pi_config(PI_MAP_FIXTURE).expect("providers-map parses");
        assert_eq!(config.format, PiFormat::ProvidersMap);
        assert_eq!(config.models.len(), 3);
        assert_eq!(
            config.extra.get("$schema").and_then(|v| v.as_str()),
            Some("https://example.invalid/models.schema.json")
        );

        let model_a = config
            .models
            .iter()
            .find(|m| m.id == "openmlx/model-a")
            .expect("model-a present");
        assert_eq!(model_a.provider.as_deref(), Some("llama-local"));
        assert_eq!(
            model_a.api_base.as_deref(),
            Some("http://127.0.0.1:9931/v1")
        );
        assert_eq!(model_a.api_key.as_deref(), Some("local"));
        assert_eq!(model_a.display_name.as_deref(), Some("Model A"));
        assert_eq!(
            model_a.extra.get("contextWindow").and_then(|v| v.as_u64()),
            Some(131072)
        );
        assert!(model_a.extra.contains_key("cost"));

        let model_b = config
            .models
            .iter()
            .find(|m| m.id == "openmlx/model-b")
            .expect("model-b present");
        assert_eq!(model_b.provider.as_deref(), Some("llama-local"));
        assert_eq!(model_b.api_key.as_deref(), Some("local"));

        let openrouter = config
            .models
            .iter()
            .find(|m| m.id == "z-ai/glm-5.3-flash:floor")
            .expect("openrouter model present");
        assert_eq!(openrouter.provider.as_deref(), Some("openrouter"));
        assert!(openrouter.api_base.is_none());
        assert!(openrouter.api_key.is_none());
    }

    #[test]
    fn providers_map_import_lists_providers_and_models() {
        let adapter = PiAdapter;
        let parsed = adapter
            .parse_config(PI_MAP_FIXTURE)
            .expect("adapter parses map fixture");
        assert_eq!(parsed.agent, AgentKind::Pi);
        assert_eq!(parsed.providers.len(), 2);

        let llama = parsed
            .providers
            .iter()
            .find(|p| p.id == "llama-local")
            .expect("llama-local provider");
        assert_eq!(llama.base_url.as_deref(), Some("http://127.0.0.1:9931/v1"));
        assert_eq!(
            llama.models,
            vec!["openmlx/model-a".to_string(), "openmlx/model-b".to_string()]
        );

        let installation = AgentInstallation {
            id: "pi".to_string(),
            display_name: "Pi".to_string(),
            config_paths: vec![".pi/agent/models.json".to_string()],
            env_vars: Vec::new(),
        };
        let proposal = adapter.plan_import(&installation, &parsed);
        let mut ids: Vec<String> = proposal.providers.iter().map(|p| p.id.clone()).collect();
        ids.sort();
        assert_eq!(ids, vec!["llama-local", "openrouter"]);
    }

    #[test]
    fn providers_map_openrouter_gets_builtin_defaults() {
        let parsed = PiAdapter
            .parse_config(PI_MAP_FIXTURE)
            .expect("adapter parses map fixture");
        let openrouter = parsed
            .providers
            .iter()
            .find(|p| p.id == "openrouter")
            .expect("openrouter provider");
        assert_eq!(
            openrouter.base_url.as_deref(),
            Some("https://openrouter.ai/api/v1")
        );
        assert_eq!(
            openrouter.credential,
            crate::types::CredentialExpression::EnvRef("OPENROUTER_API_KEY".to_string())
        );
        let notes = PiAdapter.import_notes(&parsed);
        assert!(
            notes.unsupported.is_empty(),
            "openrouter must not be unsupported: {:?}",
            notes.unsupported
        );
    }

    #[test]
    fn detect_prefers_models_json_and_falls_back_to_legacy_settings() {
        let dir = std::env::temp_dir().join(format!("umr-pi-models-json-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let agent_dir = dir.join(".pi").join("agent");
        fs::create_dir_all(&agent_dir).expect("temp dir");

        // Settings-only with defaults (no legacy `models`) is not a provider config.
        let legacy_path = agent_dir.join("settings.json");
        fs::write(
            &legacy_path,
            r#"{"defaultProvider":"openrouter","defaultModel":"x"}"#,
        )
        .expect("write settings");
        assert!(matches!(
            detect_pi_in(&dir),
            Err(AdapterError::NotInstalled)
        ));

        // models.json is primary even when settings.json exists.
        let models_path = agent_dir.join("models.json");
        fs::write(&models_path, PI_MAP_FIXTURE).expect("write models.json");
        let installations = detect_pi_in(&dir).expect("models.json detected");
        assert_eq!(installations.len(), 1);
        assert_eq!(
            installations[0].config_paths[0],
            models_path.to_string_lossy()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn providers_map_write_roundtrip_preserves_shape_and_models() {
        use crate::pi_sync::{read_pi_config, write_pi_config};
        let dir = std::env::temp_dir().join(format!("umr-pi-map-roundtrip-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let agent_dir = dir.join(".pi").join("agent");
        fs::create_dir_all(&agent_dir).expect("temp dir");
        let path = agent_dir.join("models.json");
        fs::write(&path, PI_MAP_FIXTURE).expect("write fixture");

        let config = read_pi_config(&path).expect("read map fixture");
        write_pi_config(&path, &config).expect("write map fixture");

        let text = fs::read_to_string(&path).expect("read back");
        let raw: serde_json::Value = serde_json::from_str(&text).expect("valid json");
        assert!(
            raw.get("providers").is_some_and(|v| v.is_object()),
            "providers must stay a map, got: {text}"
        );
        assert!(raw.get("models").is_none(), "no flat top-level models");
        assert_eq!(
            raw.get("$schema").and_then(|v| v.as_str()),
            Some("https://example.invalid/models.schema.json")
        );

        let llama = &raw["providers"]["llama-local"];
        assert_eq!(llama["name"].as_str(), Some("Llama.app"));
        assert_eq!(llama["baseUrl"].as_str(), Some("http://127.0.0.1:9931/v1"));
        assert_eq!(llama["apiKey"].as_str(), Some("local"));
        assert_eq!(llama["api"].as_str(), Some("openai-completions"));
        let models = llama["models"].as_array().expect("models array");
        assert_eq!(models.len(), 2);
        let model_a = models
            .iter()
            .find(|m| m["id"] == "openmlx/model-a")
            .expect("model-a preserved");
        assert_eq!(model_a["name"].as_str(), Some("Model A"));
        assert_eq!(model_a["contextWindow"].as_u64(), Some(131072));
        assert_eq!(model_a["maxTokens"].as_u64(), Some(8192));
        assert_eq!(model_a["cost"]["input"].as_u64(), Some(0));

        let openrouter = &raw["providers"]["openrouter"];
        assert_eq!(
            openrouter["models"][0]["id"].as_str(),
            Some("z-ai/glm-5.3-flash:floor")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn pi_proposal_includes_opencode_go_only_when_console_marker_present() {
        let home = std::env::temp_dir().join(format!(
            "umr-pi-opencode-go-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        let _ = fs::remove_dir_all(&home);
        let settings_dir = home.join(".pi").join("agent");
        fs::create_dir_all(&settings_dir).expect("temp dir");
        let settings_path = settings_dir.join("settings.json");
        let config_text = r#"{"models":[{"id":"anthropic/claude","provider":"anthropic","api_base":"https://api.anthropic.com","api_key":"${ANTHROPIC_API_KEY}"}]}"#;
        fs::write(&settings_path, config_text).expect("write settings fixture");

        let installation = AgentInstallation {
            id: "pi".to_string(),
            display_name: "Pi".to_string(),
            config_paths: vec![settings_path.to_string_lossy().into_owned()],
            env_vars: Vec::new(),
        };

        // No console marker yet: opencode-go is omitted.
        let detected = crate::opencode_go::detect_opencode_go_in(&home);
        assert!(!detected);
        let proposal =
            plan_pi_import_with_opencode_go(config_text, &installation, detected).expect("pi plan");
        assert!(proposal.providers.iter().all(|p| p.id != "opencode-go"));

        // Console pi.json marker: opencode-go is included with catalog models
        // and an environment-var credential reference.
        let console = home.join(".local").join("share").join("opencode-console");
        fs::create_dir_all(&console).expect("console dir");
        fs::write(console.join("pi.json"), r#"{"paths":{}}"#).expect("write marker");
        let detected = crate::opencode_go::detect_opencode_go_in(&home);
        assert!(detected);
        let proposal =
            plan_pi_import_with_opencode_go(config_text, &installation, detected).expect("pi plan");
        let opencode_go = proposal
            .providers
            .iter()
            .find(|p| p.id == "opencode-go")
            .expect("opencode-go provider proposed");
        assert!(opencode_go.credential_importable);
        let cred = proposal
            .credentials
            .iter()
            .find(|c| c.provider == "opencode-go")
            .expect("opencode-go credential status");
        assert_eq!(cred.status, CredentialStatusKind::EnvironmentRef);
        assert!(!serde_json::to_string(&proposal)
            .expect("json")
            .contains("oc_sk_"));

        let parsed = parse_pi_with_opencode_go(config_text, true).expect("parsed");
        let provider = parsed
            .providers
            .iter()
            .find(|p| p.id == "opencode-go")
            .expect("opencode-go parsed provider");
        assert_eq!(
            provider.base_url.as_deref(),
            Some("https://opencode.ai/inference/go/openai/v1")
        );
        assert_eq!(
            provider.credential,
            crate::types::CredentialExpression::EnvVarName("OPENCODE_API_KEY".into())
        );
        assert!(provider.models.contains(&"deepseek-v4.1-flash".to_string()));

        let _ = fs::remove_dir_all(&home);
    }
}
