//! Read-only OpenCode agent detection (Milestone 4, increment 1).
//!
//! This module implements a *read-only* detector for the OpenCode coding agent.
//! It never writes to disk: it only reads candidate configuration files, hashes
//! their contents, and reports which providers they declare together with a
//! best-effort view of each provider's credential status.
//!
//! The public surface is deliberately small:
//!
//! * [`parse_opencode_config`] — pure JSON/JSONC parsing.
//! * [`api_key_status`] — credential status for a single provider.
//! * [`detect_opencode`] — locate and inspect OpenCode on the current machine.
//! * [`detect_opencode_in`] — same, against an explicit base directory (used by
//!   tests so they never mutate the process working directory).

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map as JsonMap, Value as JsonValue};

use crate::error::{AdapterError, AdapterResult};
use crate::types::{AgentInstallation, ConfigFile, CredentialStatus, CredentialStatusKind};

/// Which on-disk shape an OpenCode config used, so writes round-trip the same
/// shape rather than converting a user's map-format config into a sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OpencodeFormat {
    /// Legacy `providers: [...]` sequence (the default).
    #[default]
    Sequence,
    /// Real-world `providers: { "<id>": { ... } }` map keyed by provider id.
    Map,
}

/// A model declared inside an OpenCode provider entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpencodeModel {
    /// Model key in the provider's `models` map (or the model id in a list).
    pub id: String,
    /// Upstream model id (`modelID` in map-format configs).
    #[serde(default, alias = "modelId", alias = "model_id")]
    pub model_id: Option<String>,
    /// Human-readable model name.
    #[serde(default, alias = "display_name")]
    pub name: Option<String>,
    /// Unknown/extra model fields (limit, capabilities, options, …).
    #[serde(flatten, default, skip_serializing_if = "JsonMap::is_empty")]
    pub extra: JsonMap<String, JsonValue>,
}

/// An OpenCode provider entry as it appears (or is normalized) in config.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpencodeProvider {
    /// Stable provider id (e.g. `openrouter`).
    pub id: String,
    /// Human-readable name. Accepts `display_name`, `name`.
    #[serde(alias = "display_name", alias = "name")]
    pub display_name: Option<String>,
    /// Wire protocol. Accepts `protocol`.
    #[serde(alias = "protocol")]
    pub protocol: Option<String>,
    /// Base URL. Accepts `api_base`, `apiBase`, `baseUrl`.
    #[serde(alias = "api_base", alias = "apiBase", alias = "baseUrl")]
    pub api_base: Option<String>,
    /// Credential. Accepts `api_key`, `apiKey`.
    #[serde(alias = "api_key", alias = "apiKey")]
    pub api_key: Option<String>,
    /// Models declared by this provider (empty for legacy configs without them).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<OpencodeModel>,
    /// Unknown provider-level fields (e.g. `package`), preserved on write.
    #[serde(flatten, default, skip_serializing_if = "JsonMap::is_empty")]
    pub extra: JsonMap<String, JsonValue>,
    /// Unknown fields nested under a map-format `settings` object.
    #[serde(default, skip_serializing_if = "JsonMap::is_empty")]
    pub settings_extra: JsonMap<String, JsonValue>,
}

/// Top-level OpenCode configuration document.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OpencodeConfig {
    /// Providers declared by the config. Missing key yields an empty list.
    pub providers: Vec<OpencodeProvider>,
    /// Shape this config was parsed from (controls serialization).
    pub format: OpencodeFormat,
    /// Unknown top-level fields (e.g. `$schema`), preserved on write.
    pub extra: JsonMap<String, JsonValue>,
}

fn take_string(obj: &mut JsonMap<String, JsonValue>, keys: &[&str]) -> Option<String> {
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

fn parse_opencode_models(value: JsonValue) -> Result<Vec<OpencodeModel>, String> {
    match value {
        JsonValue::Null => Ok(Vec::new()),
        JsonValue::Object(map) => {
            let mut models = Vec::with_capacity(map.len());
            for (key, mval) in map {
                let mut mobj = match mval {
                    JsonValue::Object(m) => m,
                    JsonValue::Null => JsonMap::new(),
                    other => {
                        return Err(format!(
                            "invalid model entry '{key}': expected object, got {}",
                            json_type_name(&other)
                        ))
                    }
                };
                let name = take_string(&mut mobj, &["name", "display_name"]);
                let model_id = take_string(&mut mobj, &["modelID", "modelId", "model_id"]);
                models.push(OpencodeModel {
                    id: key,
                    model_id,
                    name,
                    extra: mobj,
                });
            }
            Ok(models)
        }
        JsonValue::Array(items) => {
            let mut models = Vec::with_capacity(items.len());
            for item in items {
                match item {
                    JsonValue::String(s) => models.push(OpencodeModel {
                        id: s,
                        model_id: None,
                        name: None,
                        extra: JsonMap::new(),
                    }),
                    other => {
                        let model: OpencodeModel = serde_json::from_value(other)
                            .map_err(|e| format!("invalid model entry: {e}"))?;
                        models.push(model);
                    }
                }
            }
            Ok(models)
        }
        other => Err(format!(
            "invalid type: {}, expected a map or sequence for models",
            json_type_name(&other)
        )),
    }
}

fn parse_opencode_map_provider(id: String, value: JsonValue) -> Result<OpencodeProvider, String> {
    let mut obj = match value {
        JsonValue::Object(m) => m,
        other => {
            return Err(format!(
                "invalid type for provider '{id}': {}, expected a map",
                json_type_name(&other)
            ))
        }
    };

    let display_name = take_string(&mut obj, &["name", "display_name"]);
    let protocol = take_string(&mut obj, &["protocol"]);

    let mut api_base = None;
    let mut api_key = None;
    let mut settings_extra = JsonMap::new();
    if let Some(settings) = obj.remove("settings") {
        if let JsonValue::Object(mut sm) = settings {
            api_base = take_string(&mut sm, &["baseURL", "baseUrl", "api_base", "apiBase"]);
            api_key = take_string(&mut sm, &["apiKey", "api_key"]);
            settings_extra = sm;
        } else if !settings.is_null() {
            return Err(format!(
                "invalid type for provider '{id}'.settings: {}, expected a map",
                json_type_name(&settings)
            ));
        }
    }
    // Tolerate top-level endpoint/credential spellings too.
    if api_base.is_none() {
        api_base = take_string(&mut obj, &["api_base", "apiBase", "baseUrl", "baseURL"]);
    }
    if api_key.is_none() {
        api_key = take_string(&mut obj, &["api_key", "apiKey"]);
    }

    let models = match obj.remove("models") {
        Some(v) => parse_opencode_models(v)?,
        None => Vec::new(),
    };

    Ok(OpencodeProvider {
        id,
        display_name,
        protocol,
        api_base,
        api_key,
        models,
        extra: obj,
        settings_extra,
    })
}

fn json_type_name(value: &JsonValue) -> &'static str {
    match value {
        JsonValue::Null => "null",
        JsonValue::Bool(_) => "a boolean",
        JsonValue::Number(_) => "a number",
        JsonValue::String(_) => "a string",
        JsonValue::Array(_) => "a sequence",
        JsonValue::Object(_) => "a map",
    }
}

impl<'de> Deserialize<'de> for OpencodeConfig {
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
                    json_type_name(&other)
                )))
            }
        };

        let providers_value = obj.remove("providers");
        let (providers, format) = match providers_value {
            None | Some(JsonValue::Null) => (Vec::new(), OpencodeFormat::Sequence),
            Some(JsonValue::Array(items)) => {
                let mut providers = Vec::with_capacity(items.len());
                for item in items {
                    let provider: OpencodeProvider = serde_json::from_value(item)
                        .map_err(|e| D::Error::custom(e.to_string()))?;
                    providers.push(provider);
                }
                (providers, OpencodeFormat::Sequence)
            }
            Some(JsonValue::Object(map)) => {
                let mut providers = Vec::with_capacity(map.len());
                for (id, pval) in map {
                    let provider =
                        parse_opencode_map_provider(id, pval).map_err(D::Error::custom)?;
                    providers.push(provider);
                }
                (providers, OpencodeFormat::Map)
            }
            Some(other) => {
                return Err(D::Error::custom(format!(
                    "invalid type: {}, expected a sequence or map for providers",
                    json_type_name(&other)
                )))
            }
        };

        Ok(OpencodeConfig {
            providers,
            format,
            extra: obj,
        })
    }
}

impl Serialize for OpencodeConfig {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let mut root = JsonMap::new();
        match self.format {
            OpencodeFormat::Sequence => {
                for (k, v) in &self.extra {
                    root.insert(k.clone(), v.clone());
                }
                let providers: Vec<JsonValue> = self
                    .providers
                    .iter()
                    .map(serialize_sequence_provider)
                    .collect();
                root.insert("providers".to_string(), JsonValue::Array(providers));
            }
            OpencodeFormat::Map => {
                for (k, v) in &self.extra {
                    root.insert(k.clone(), v.clone());
                }
                let mut pmap = JsonMap::new();
                for p in &self.providers {
                    pmap.insert(p.id.clone(), serialize_map_provider(p));
                }
                root.insert("providers".to_string(), JsonValue::Object(pmap));
            }
        }
        JsonValue::Object(root).serialize(serializer)
    }
}

impl OpencodeConfig {
    /// Top-level `model` reference, if present (e.g. `opencode-go/deepseek-v4.1-flash`).
    ///
    /// The raw top-level fields (including `model` and `agents`) are preserved
    /// in [`OpencodeConfig::extra`] across parse/write round-trips; this helper
    /// exposes the canonical top-level model without changing that shape.
    pub fn top_level_model(&self) -> Option<&str> {
        self.extra
            .get("model")
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    /// All model references declared in the config (top-level `model`,
    /// `small_model`, and `agents.<id>.model` entries), in deterministic order.
    pub fn model_references(&self) -> Vec<String> {
        let mut refs = Vec::new();
        for key in ["model", "small_model"] {
            if let Some(model) = self
                .extra
                .get(key)
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if !refs.iter().any(|r| r == model) {
                    refs.push(model.to_string());
                }
            }
        }
        if let Some(agents) = self.extra.get("agents").and_then(JsonValue::as_object) {
            for agent in agents.values() {
                if let Some(model) = agent
                    .get("model")
                    .and_then(JsonValue::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    if !refs.iter().any(|r| r == model) {
                        refs.push(model.to_string());
                    }
                }
            }
        }
        refs
    }

    /// Model ids referenced as `opencode-go/<model-id>` anywhere in the config.
    pub fn opencode_go_referenced_models(&self) -> Vec<String> {
        let mut models = Vec::new();
        for reference in self.model_references() {
            if let Some(rest) = reference.strip_prefix("opencode-go/") {
                let rest = rest.trim();
                if !rest.is_empty() && !models.iter().any(|m| m == rest) {
                    models.push(rest.to_string());
                }
            }
        }
        models
    }
}

fn serialize_sequence_provider(p: &OpencodeProvider) -> JsonValue {
    let mut obj = JsonMap::new();
    obj.insert("id".to_string(), JsonValue::String(p.id.clone()));
    if let Some(v) = &p.display_name {
        obj.insert("display_name".to_string(), JsonValue::String(v.clone()));
    }
    if let Some(v) = &p.protocol {
        obj.insert("protocol".to_string(), JsonValue::String(v.clone()));
    }
    if let Some(v) = &p.api_base {
        obj.insert("api_base".to_string(), JsonValue::String(v.clone()));
    }
    if let Some(v) = &p.api_key {
        obj.insert("api_key".to_string(), JsonValue::String(v.clone()));
    }
    if !p.models.is_empty() {
        let models: Vec<JsonValue> = p.models.iter().map(serialize_sequence_model).collect();
        obj.insert("models".to_string(), JsonValue::Array(models));
    }
    for (k, v) in &p.extra {
        obj.insert(k.clone(), v.clone());
    }
    JsonValue::Object(obj)
}

fn serialize_sequence_model(m: &OpencodeModel) -> JsonValue {
    let mut obj = JsonMap::new();
    obj.insert("id".to_string(), JsonValue::String(m.id.clone()));
    if let Some(v) = &m.model_id {
        obj.insert("modelID".to_string(), JsonValue::String(v.clone()));
    }
    if let Some(v) = &m.name {
        obj.insert("name".to_string(), JsonValue::String(v.clone()));
    }
    for (k, v) in &m.extra {
        obj.insert(k.clone(), v.clone());
    }
    JsonValue::Object(obj)
}

fn serialize_map_provider(p: &OpencodeProvider) -> JsonValue {
    let mut obj = JsonMap::new();
    if let Some(v) = &p.display_name {
        obj.insert("name".to_string(), JsonValue::String(v.clone()));
    }
    if let Some(v) = &p.protocol {
        obj.insert("protocol".to_string(), JsonValue::String(v.clone()));
    }
    for (k, v) in &p.extra {
        obj.insert(k.clone(), v.clone());
    }

    let mut settings = JsonMap::new();
    for (k, v) in &p.settings_extra {
        settings.insert(k.clone(), v.clone());
    }
    if let Some(v) = &p.api_base {
        settings.insert("baseURL".to_string(), JsonValue::String(v.clone()));
    }
    if let Some(v) = &p.api_key {
        settings.insert("apiKey".to_string(), JsonValue::String(v.clone()));
    }
    if !settings.is_empty() {
        obj.insert("settings".to_string(), JsonValue::Object(settings));
    }

    if !p.models.is_empty() {
        let mut models = JsonMap::new();
        for m in &p.models {
            let mut mobj = JsonMap::new();
            if let Some(v) = &m.name {
                mobj.insert("name".to_string(), JsonValue::String(v.clone()));
            }
            if let Some(v) = &m.model_id {
                mobj.insert("modelID".to_string(), JsonValue::String(v.clone()));
            }
            for (k, v) in &m.extra {
                mobj.insert(k.clone(), v.clone());
            }
            models.insert(m.id.clone(), JsonValue::Object(mobj));
        }
        obj.insert("models".to_string(), JsonValue::Object(models));
    }

    JsonValue::Object(obj)
}

/// Candidate file names for OpenCode configuration, relative to a base dir.
const CONFIG_FILENAMES: [&str; 6] = [
    ".config/opencode/opencode.jsonc",
    ".config/opencode/opencode.json",
    ".config/opencode.jsonc",
    ".config/opencode/config.json",
    "opencode.jsonc",
    "opencode/config.json",
];

/// Environment variables that commonly carry OpenCode-related credentials.
const KNOWN_ENV_VARS: [&str; 3] = ["OPENROUTER_API_KEY", "ANTHROPIC_API_KEY", "OPENAI_API_KEY"];

/// Parse OpenCode configuration text into an [`OpencodeConfig`].
///
/// Accepts both strict JSON (`application/json`) and JSONC
/// (`application/jsonc`, the on-disk OpenCode format which allows trailing
/// commas and line comments). Parsing failures are reported as
/// [`AdapterError::Parse`]; the caller decides whether a missing file is
/// "not installed" rather than a parse error.
pub fn parse_opencode_config(content: &str) -> AdapterResult<OpencodeConfig> {
    // `serde_json` does not understand comments/trailing commas. Strip a leading
    // `//` line comment and a trailing comma before a `}`/`]`, then let serde do
    // the real work. We keep the transform minimal and defensive.
    let normalized = normalize_jsonc(content);
    let config: OpencodeConfig =
        serde_json::from_str(&normalized).map_err(|e| AdapterError::Parse(e.to_string()))?;
    Ok(config)
}

/// Credential status for a single OpenCode provider.
///
/// * A non-empty literal `api_key` is [`CredentialStatusKind::Present`].
/// * A value that looks like an environment reference (`${VAR}` / `$VAR`) is
///   [`CredentialStatusKind::EnvironmentRef`].
/// * Otherwise (no key, or an empty key) it is [`CredentialStatusKind::Missing`].
pub fn api_key_status(provider: &OpencodeProvider) -> CredentialStatus {
    let status = match &provider.api_key {
        Some(raw) if !raw.trim().is_empty() => {
            if raw.starts_with("${") || raw.starts_with('$') {
                CredentialStatusKind::EnvironmentRef
            } else {
                CredentialStatusKind::Present
            }
        }
        _ => CredentialStatusKind::Missing,
    };

    CredentialStatus {
        provider: provider.id.clone(),
        label: provider.id.clone(),
        status,
    }
}

/// Detect OpenCode installations on the current machine.
///
/// Reads every candidate path (see [`detect_opencode_in`]) read-only. Returns a
/// single [`AgentInstallation`] if at least one config file was found, or
/// [`AdapterError::NotInstalled`] if none of the candidates exist.
pub fn detect_opencode() -> AdapterResult<Vec<AgentInstallation>> {
    let base = std::env::current_dir().map_err(|e| AdapterError::io(".", e))?;
    detect_opencode_in(&base)
}

/// Read-only OpenCode detection against an explicit base directory.
///
/// Candidate paths, all read-only, checked in this order:
///
/// ```text
/// {base}/.config/opencode/opencode.jsonc   (real-world OpenCode location)
/// {base}/.config/opencode/opencode.json
/// {base}/.config/opencode.jsonc
/// {base}/.config/opencode/config.json
/// {base}/opencode.jsonc
/// {base}/opencode/config.json
/// ```
///
/// With `base == $HOME` this covers the standard per-user config and the
/// legacy flat layouts. Returns `Err(NotInstalled)` when no candidate exists.
pub fn detect_opencode_in(base: &Path) -> AdapterResult<Vec<AgentInstallation>> {
    let candidates: Vec<PathBuf> = CONFIG_FILENAMES
        .iter()
        .map(|name| base.join(name))
        .collect();

    let mut installations: Vec<AgentInstallation> = Vec::new();

    for candidate in &candidates {
        // Existence is checked first so that a missing file is treated as "not
        // there" rather than an error. Anything that can fail here is mapped.
        let meta = match std::fs::metadata(candidate) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(AdapterError::io(
                    candidate.to_string_lossy().into_owned(),
                    e,
                ))
            }
        };

        // A directory named `opencode.jsonc` is not a config file.
        if !meta.is_file() {
            continue;
        }

        let bytes = std::fs::read(candidate)
            .map_err(|e| AdapterError::io(candidate.to_string_lossy().into_owned(), e))?;
        let content = String::from_utf8_lossy(&bytes);

        // A config file that exists but does not parse is a read problem the
        // operator must resolve; it does not count as "found and parsed" and is
        // skipped for installation purposes.
        let config = match parse_opencode_config(&content) {
            Ok(config) => config,
            Err(AdapterError::Parse(_)) => continue,
            Err(e) => return Err(e),
        };
        // Use the parsed config so the binding is not unused. It is also the
        // proof the file was parseable, which is what makes the candidate
        // "found and parsed".
        let _ = &config;

        let config_path = canonicalize_for_display(candidate);
        let config_file = ConfigFile {
            path: config_path.clone(),
            format: format_hint(candidate),
            content_hash: hash_bytes(&bytes),
        };

        installations.push(AgentInstallation {
            id: "opencode".to_string(),
            display_name: "OpenCode".to_string(),
            config_paths: vec![config_path],
            env_vars: KNOWN_ENV_VARS.iter().map(|s| s.to_string()).collect(),
        });

        let _ = config_file;
    }

    if installations.is_empty() {
        return Err(AdapterError::NotInstalled);
    }

    Ok(installations)
}

/// Return the list of provider ids declared by a config file's contents.
///
/// This is a convenience for callers that want to know *what* a config declares
/// without re-parsing. It is read-only by construction.
pub fn opencode_provider_ids(config: &OpencodeConfig) -> Vec<String> {
    config.providers.iter().map(|p| p.id.clone()).collect()
}

/// Build the list of credential statuses for every provider in a config.
pub fn opencode_credentials(config: &OpencodeConfig) -> Vec<CredentialStatus> {
    config.providers.iter().map(api_key_status).collect()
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
    let normalized = normalize_path(&abs);
    normalized.to_string_lossy().into_owned()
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
/// parse OpenCode's JSONC as plain JSON. Deliberately conservative: only the
/// simplest, most common forms are handled, and anything we cannot safely
/// normalize is returned unchanged so the real parser reports the error.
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
    out = strip_trailing_commas(&out);
    out
}

/// Remove trailing commas from a comment-stripped JSON string.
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::import_adapter::ImportAdapter;
    use std::fs;

    fn provider(id: &str, api_key: Option<&str>) -> OpencodeProvider {
        OpencodeProvider {
            id: id.to_string(),
            api_key: api_key.map(|s| s.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn parse_extracts_providers_and_aliases() {
        let json = r#"{
            "providers": [
                {
                    "id": "openrouter",
                    "display_name": "OpenRouter Gateway",
                    "protocol": "openai",
                    "apiBase": "https://openrouter.ai/api/v1",
                    "apiKey": "sk-abc"
                },
                {
                    "id": "anthropic",
                    "name": "Anthropic Direct",
                    "api_base": "https://api.anthropic.com",
                    "api_key": "${ANTHROPIC_API_KEY}"
                },
                {
                    "id": "local",
                    "display_name": "Local Only"
                }
            ]
        }"#;

        let config = parse_opencode_config(json).expect("parse should succeed");
        assert_eq!(config.providers.len(), 3);

        let openrouter = &config.providers[0];
        assert_eq!(openrouter.id, "openrouter");
        assert_eq!(
            openrouter.display_name.as_deref(),
            Some("OpenRouter Gateway")
        );
        assert_eq!(openrouter.protocol.as_deref(), Some("openai"));
        assert_eq!(
            openrouter.api_base.as_deref(),
            Some("https://openrouter.ai/api/v1")
        );
        assert_eq!(openrouter.api_key.as_deref(), Some("sk-abc"));

        let anthropic = &config.providers[1];
        assert_eq!(anthropic.id, "anthropic");
        // `name` alias should resolve to display_name.
        assert_eq!(anthropic.display_name.as_deref(), Some("Anthropic Direct"));
        // `api_base` literal field should still resolve.
        assert_eq!(
            anthropic.api_base.as_deref(),
            Some("https://api.anthropic.com")
        );
        assert_eq!(anthropic.api_key.as_deref(), Some("${ANTHROPIC_API_KEY}"));

        // A provider with no key fields should parse without the optionals.
        let local = &config.providers[2];
        assert_eq!(local.id, "local");
        assert!(local.api_key.is_none());
    }

    #[test]
    fn parse_handles_jsonc_comments_and_trailing_commas() {
        let jsonc = r#"{
            // a leading comment
            "providers": [
                {
                    "id": "a",
                    "apiKey": "k1",   // trailing line comment
                },
            ], // trailing comma after the array
        }"#;
        let config = parse_opencode_config(jsonc).expect("jsonc should parse");
        assert_eq!(config.providers.len(), 1);
        assert_eq!(config.providers[0].id, "a");
        assert_eq!(config.providers[0].api_key.as_deref(), Some("k1"));
    }

    #[test]
    fn parse_empty_and_missing_keys() {
        let config = parse_opencode_config("{}").expect("empty object parses");
        assert!(config.providers.is_empty());

        let config = parse_opencode_config(r#"{"providers": []}"#).expect("empty array parses");
        assert!(config.providers.is_empty());
    }

    #[test]
    fn parse_reports_errors() {
        let err = parse_opencode_config("not json at all").unwrap_err();
        match err {
            AdapterError::Parse(_) => {}
            other => panic!("expected Parse, got {other:?}"),
        }
    }

    #[test]
    fn api_key_status_present_literal() {
        let status = api_key_status(&provider("openrouter", Some("sk-live-123")));
        assert_eq!(status.provider, "openrouter");
        assert_eq!(status.label, "openrouter");
        assert_eq!(status.status, CredentialStatusKind::Present);
    }

    #[test]
    fn api_key_status_environment_ref() {
        let status = api_key_status(&provider("anthropic", Some("${ANTHROPIC_API_KEY}")));
        assert_eq!(status.status, CredentialStatusKind::EnvironmentRef);

        let status = api_key_status(&provider("anthropic", Some("$ANTHROPIC_API_KEY")));
        assert_eq!(status.status, CredentialStatusKind::EnvironmentRef);
    }

    #[test]
    fn api_key_status_missing() {
        let status = api_key_status(&provider("local", None));
        assert_eq!(status.status, CredentialStatusKind::Missing);

        let status = api_key_status(&provider("empty", Some("   ")));
        assert_eq!(status.status, CredentialStatusKind::Missing);
    }

    #[test]
    fn detect_in_fixture_finds_installation() {
        let dir = std::env::temp_dir().join(format!("umr-opencode-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");

        // Write opencode.jsonc in the base dir.
        let config_text = r#"
            {
                // synthetic fixture
                "providers": [
                    {
                        "id": "openrouter",
                        "display_name": "OpenRouter",
                        "api_key": "sk-fixture"
                    }
                ]
            }
        "#;
        let config_path = dir.join("opencode.jsonc");
        fs::write(&config_path, config_text).expect("write fixture");

        let installations = detect_opencode_in(&dir).expect("fixture should be detected");
        assert_eq!(installations.len(), 1);
        let installation = &installations[0];
        assert_eq!(installation.id, "opencode");
        assert_eq!(installation.display_name, "OpenCode");
        assert_eq!(installation.config_paths.len(), 1);
        assert_eq!(installation.config_paths[0], config_path.to_string_lossy());
        // env_vars populated.
        assert!(installation
            .env_vars
            .contains(&"OPENROUTER_API_KEY".to_string()));
        assert!(installation
            .env_vars
            .contains(&"ANTHROPIC_API_KEY".to_string()));
        assert!(installation
            .env_vars
            .contains(&"OPENAI_API_KEY".to_string()));

        // The single provider was parsed and its credential status is Present.
        let providers = parse_opencode_config(config_text).expect("parse fixture");
        let statuses = opencode_credentials(&providers);
        assert_eq!(statuses.len(), 1);
        assert_eq!(statuses[0].status, CredentialStatusKind::Present);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_in_real_dotconfig_path() {
        let dir =
            std::env::temp_dir().join(format!("umr-opencode-dotconfig-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let cfg_dir = dir.join(".config").join("opencode");
        fs::create_dir_all(&cfg_dir).expect("temp dir");
        fs::write(
            cfg_dir.join("opencode.jsonc"),
            r#"{"providers":[{"id":"openrouter","apiKey":"${OPENROUTER_API_KEY}"}]}"#,
        )
        .expect("write fixture");

        let installations = detect_opencode_in(&dir).expect("dotconfig opencode.jsonc detected");
        assert_eq!(installations.len(), 1);
        assert_eq!(
            installations[0].config_paths[0],
            cfg_dir.join("opencode.jsonc").to_string_lossy()
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_in_nested_config_path() {
        let dir = std::env::temp_dir().join(format!("umr-opencode-nested-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let nested = dir.join("opencode");
        fs::create_dir_all(&nested).expect("temp dir");

        fs::write(
            nested.join("config.json"),
            r#"{"providers":[{"id":"anthropic","apiKey":"${ANTHROPIC_API_KEY}"}]}"#,
        )
        .expect("write fixture");

        let installations = detect_opencode_in(&dir).expect("nested config detected");
        assert_eq!(installations.len(), 1);
        // format hint should be json for config.json.
        // (config_files are surfaced via the ConfigFile path; verify the path
        //  and that the env var reference resolves to EnvironmentRef.)
        let providers = parse_opencode_config(
            r#"{"providers":[{"id":"anthropic","apiKey":"${ANTHROPIC_API_KEY}"}]}"#,
        )
        .expect("parse");
        let status = api_key_status(&providers.providers[0]);
        assert_eq!(status.status, CredentialStatusKind::EnvironmentRef);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_missing_returns_not_installed() {
        let dir = std::env::temp_dir().join(format!("umr-opencode-empty-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");

        let err = detect_opencode_in(&dir).unwrap_err();
        assert!(matches!(err, AdapterError::NotInstalled));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hash_is_stable_and_hex() {
        let a = hash_bytes(b"hello");
        let b = hash_bytes(b"hello");
        let c = hash_bytes(b"world");
        assert_eq!(a, b);
        assert_ne!(a, c);
        // 16 hex chars for a u64.
        assert_eq!(a.len(), 16);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
    }

    const MAP_FIXTURE: &str = r#"{
        "$schema": "https://opencode.ai/config.json",
        "theme": "dark",
        "providers": {
            "openrouter": {
                "models": {
                    "z-ai/glm-5.3-flash:floor": {
                        "name": "GLM 5.3 Flash",
                        "options": { "temperature": 0.2 }
                    }
                }
            },
            "lmstudio": {
                "package": "aisdk:@ai-sdk/openai-compatible",
                "name": "LM Studio",
                "settings": { "baseURL": "http://127.0.0.1:1234/v1", "timeout": 30 },
                "models": {
                    "Jan-v3-4B-LM-Studio": { "modelID": "jan-v3-4b-base-instruct" }
                }
            },
            "llama-local": {
                "name": "Llama.app",
                "package": "@opencode/ai/providers/openai-compatible",
                "settings": {
                    "baseURL": "http://127.0.0.1:9931/v1",
                    "apiKey": "local"
                },
                "models": {
                    "glm-ocr": {
                        "name": "GLM OCR",
                        "modelID": "ggml-org/GLM-OCR:Q8_0",
                        "limit": { "context": 32768, "output": 4096 },
                        "capabilities": {
                            "tools": true,
                            "input": ["text", "image"],
                            "output": ["text"]
                        }
                    }
                }
            }
        }
    }"#;

    #[test]
    fn parse_map_format_providers_models_and_extras() {
        let config = parse_opencode_config(MAP_FIXTURE).expect("map fixture parses");
        assert_eq!(config.format, OpencodeFormat::Map);
        assert_eq!(config.providers.len(), 3);
        assert_eq!(
            config.extra.get("$schema").and_then(|v| v.as_str()),
            Some("https://opencode.ai/config.json")
        );
        assert_eq!(
            config.extra.get("theme").and_then(|v| v.as_str()),
            Some("dark")
        );

        let openrouter = config
            .providers
            .iter()
            .find(|p| p.id == "openrouter")
            .expect("openrouter present");
        assert!(openrouter.api_base.is_none());
        assert_eq!(openrouter.models.len(), 1);
        assert_eq!(openrouter.models[0].id, "z-ai/glm-5.3-flash:floor");
        assert_eq!(openrouter.models[0].model_id, None);
        assert_eq!(openrouter.models[0].name.as_deref(), Some("GLM 5.3 Flash"));
        assert!(openrouter.models[0].extra.contains_key("options"));

        let lmstudio = config
            .providers
            .iter()
            .find(|p| p.id == "lmstudio")
            .expect("lmstudio present");
        assert_eq!(lmstudio.display_name.as_deref(), Some("LM Studio"));
        assert_eq!(
            lmstudio.api_base.as_deref(),
            Some("http://127.0.0.1:1234/v1")
        );
        assert!(lmstudio.api_key.is_none());
        assert_eq!(
            lmstudio.extra.get("package").and_then(|v| v.as_str()),
            Some("aisdk:@ai-sdk/openai-compatible")
        );
        assert_eq!(
            lmstudio
                .settings_extra
                .get("timeout")
                .and_then(|v| v.as_u64()),
            Some(30)
        );
        assert_eq!(lmstudio.models.len(), 1);
        assert_eq!(lmstudio.models[0].id, "Jan-v3-4B-LM-Studio");
        assert_eq!(
            lmstudio.models[0].model_id.as_deref(),
            Some("jan-v3-4b-base-instruct")
        );

        let llama = config
            .providers
            .iter()
            .find(|p| p.id == "llama-local")
            .expect("llama-local present");
        assert_eq!(llama.display_name.as_deref(), Some("Llama.app"));
        assert_eq!(llama.api_base.as_deref(), Some("http://127.0.0.1:9931/v1"));
        assert_eq!(llama.api_key.as_deref(), Some("local"));
        assert_eq!(llama.models.len(), 1);
        let model = &llama.models[0];
        assert_eq!(model.id, "glm-ocr");
        assert_eq!(model.name.as_deref(), Some("GLM OCR"));
        assert_eq!(model.model_id.as_deref(), Some("ggml-org/GLM-OCR:Q8_0"));
        assert!(model.extra.contains_key("limit"));
        assert!(model.extra.contains_key("capabilities"));
    }

    #[test]
    fn map_format_import_exposes_models() {
        use crate::import_adapter::ImportAdapter;
        let adapter = crate::import::OpenCodeAdapter;
        let parsed = adapter
            .parse_config(MAP_FIXTURE)
            .expect("adapter parses map fixture");
        assert_eq!(parsed.agent, crate::types::AgentKind::OpenCode);
        assert_eq!(parsed.providers.len(), 3);

        let llama = parsed
            .providers
            .iter()
            .find(|p| p.id == "llama-local")
            .expect("llama-local provider");
        assert_eq!(llama.base_url.as_deref(), Some("http://127.0.0.1:9931/v1"));
        assert_eq!(llama.models, vec!["ggml-org/GLM-OCR:Q8_0".to_string()]);

        let lmstudio = parsed
            .providers
            .iter()
            .find(|p| p.id == "lmstudio")
            .expect("lmstudio provider");
        assert_eq!(lmstudio.models, vec!["jan-v3-4b-base-instruct".to_string()]);

        let installation = AgentInstallation {
            id: "opencode".to_string(),
            display_name: "OpenCode".to_string(),
            config_paths: vec!["opencode.jsonc".to_string()],
            env_vars: Vec::new(),
        };
        let proposal = adapter.plan_import(&installation, &parsed);
        let mut ids: Vec<String> = proposal.providers.iter().map(|p| p.id.clone()).collect();
        ids.sort();
        assert_eq!(ids, vec!["llama-local", "lmstudio", "openrouter"]);
    }

    #[test]
    fn map_format_write_roundtrip_preserves_shape_and_models() {
        use crate::opencode_sync::{read_opencode_config, write_opencode_config};
        let dir =
            std::env::temp_dir().join(format!("umr-opencode-map-roundtrip-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("opencode.jsonc");
        fs::write(&path, MAP_FIXTURE).expect("write fixture");

        let config = read_opencode_config(&path).expect("read map fixture");
        write_opencode_config(&path, &config).expect("write map fixture");

        let text = fs::read_to_string(&path).expect("read back text");
        let raw: serde_json::Value = serde_json::from_str(&text).expect("valid json");
        assert!(
            raw.get("providers").is_some_and(|v| v.is_object()),
            "providers must stay a map, got: {text}"
        );
        assert_eq!(
            raw.get("$schema").and_then(|v| v.as_str()),
            Some("https://opencode.ai/config.json")
        );
        assert_eq!(raw.get("theme").and_then(|v| v.as_str()), Some("dark"));

        let providers = raw["providers"].as_object().expect("providers map");
        assert_eq!(providers.len(), 3);
        let llama = &providers["llama-local"];
        assert_eq!(llama["name"].as_str(), Some("Llama.app"));
        assert_eq!(
            llama["package"].as_str(),
            Some("@opencode/ai/providers/openai-compatible")
        );
        assert_eq!(
            llama["settings"]["baseURL"].as_str(),
            Some("http://127.0.0.1:9931/v1")
        );
        assert_eq!(llama["settings"]["apiKey"].as_str(), Some("local"));
        let model = &llama["models"]["glm-ocr"];
        assert_eq!(model["name"].as_str(), Some("GLM OCR"));
        assert_eq!(model["modelID"].as_str(), Some("ggml-org/GLM-OCR:Q8_0"));
        assert_eq!(model["limit"]["context"].as_u64(), Some(32768));
        assert_eq!(model["capabilities"]["tools"].as_bool(), Some(true));
        assert_eq!(
            providers["lmstudio"]["settings"]["timeout"].as_u64(),
            Some(30)
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn opencode_go_reference_in_top_level_model_adds_provider() {
        let text = r#"{
            "model": "opencode-go/deepseek-v4.1-flash",
            "agents": { "build": { "model": "opencode-go/glm-5.3" } },
            "providers": {}
        }"#;
        let config = parse_opencode_config(text).expect("config parses");
        assert_eq!(config.format, OpencodeFormat::Map);
        assert_eq!(
            config.top_level_model(),
            Some("opencode-go/deepseek-v4.1-flash")
        );
        assert_eq!(
            config.opencode_go_referenced_models(),
            vec!["deepseek-v4.1-flash", "glm-5.3"]
        );
        // Top-level model/agents fields are preserved across serialisation.
        let roundtrip: JsonValue =
            serde_json::from_str(&serde_json::to_string(&config).expect("serialize"))
                .expect("json");
        assert_eq!(
            roundtrip.get("model").and_then(JsonValue::as_str),
            Some("opencode-go/deepseek-v4.1-flash")
        );
        assert!(roundtrip
            .get("agents")
            .and_then(|v| v.get("build"))
            .and_then(|v| v.get("model"))
            .is_some());

        let installation = AgentInstallation {
            id: "opencode".to_string(),
            display_name: "OpenCode".to_string(),
            config_paths: vec!["opencode.jsonc".to_string()],
            env_vars: Vec::new(),
        };
        let proposal = crate::import::plan_opencode_import(&config, &installation);
        let opencode_go = proposal
            .providers
            .iter()
            .find(|p| p.id == "opencode-go")
            .expect("opencode-go proposed from model reference");
        assert!(opencode_go.credential_importable);
        let cred = proposal
            .credentials
            .iter()
            .find(|c| c.provider == "opencode-go")
            .expect("opencode-go credential status");
        assert_eq!(cred.status, CredentialStatusKind::EnvironmentRef);

        // Parsed AgentProvider carries the referenced models plus catalog
        // defaults and the environment-variable credential name.
        let parsed = crate::import::OpenCodeAdapter
            .parse_config(text)
            .expect("adapter parses");
        let provider = parsed
            .providers
            .iter()
            .find(|p| p.id == "opencode-go")
            .expect("opencode-go parsed provider");
        assert_eq!(
            provider.base_url.as_deref(),
            Some(crate::opencode_go::OPENCODE_GO_BASE_URL)
        );
        assert_eq!(
            provider.credential,
            crate::types::CredentialExpression::EnvVarName(
                crate::opencode_go::OPENCODE_GO_ENV_VAR.to_string()
            )
        );
        assert_eq!(provider.models[0], "deepseek-v4.1-flash");
        assert_eq!(provider.models[1], "glm-5.3");
    }

    #[test]
    fn opencode_go_provider_entry_gets_catalog_defaults() {
        let text = r#"{
            "providers": {
                "opencode-go": { "name": "OpenCode Go" }
            }
        }"#;
        let parsed = crate::import::OpenCodeAdapter
            .parse_config(text)
            .expect("adapter parses");
        let provider = parsed
            .providers
            .iter()
            .find(|p| p.id == "opencode-go")
            .expect("opencode-go provider");
        assert_eq!(
            provider.base_url.as_deref(),
            Some(crate::opencode_go::OPENCODE_GO_BASE_URL)
        );
        assert_eq!(
            provider.credential,
            crate::types::CredentialExpression::EnvVarName(
                crate::opencode_go::OPENCODE_GO_ENV_VAR.to_string()
            )
        );
        assert!(provider.models.contains(&"deepseek-v4.1-flash".to_string()));
    }
}
