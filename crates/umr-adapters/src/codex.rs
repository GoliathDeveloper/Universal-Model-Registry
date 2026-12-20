//! Read-only Codex coding-agent import adapter (Milestone 8, increment 5).
//!
//! This module implements the *import* half of the [Codex] coding agent (OpenAI's
//! CLI). It parses the agent's `~/.codex/config.toml` (TOML) or `~/.codex/config.json`
//! (plain JSON) into the shared agent-agnostic view and exposes an [`ImportAdapter`]
//! so UMR can propose what to import into the registry.
//!
//! The public surface is deliberately small:
//!
//! * [`parse_codex_config`] — TOML **or** JSON parsing (TOML tried first).
//! * [`CodexAdapter`] — the [`ImportAdapter`] implementation.
//!
//! [Codex]: https://github.com/openai/codex
//!
//! Codex is the only agent that can carry an **inline literal** credential. It is
//! therefore the one case that yields a [`CredentialExpression::Literal`] —
//! everything else is an env var reference. Two literal sources exist:
//!
//! * an inline `api_key.value`, and
//! * an `api_key.keyfile` — a path to a file holding the key. The keyfile is read
//!   *only to classify* whether its entry is a `${VAR}` reference or a literal;
//!   the value is never returned in any field other than the credential
//!   classification itself (it never appears in `env_vars` or the import notes).
//!   A missing/unreadable keyfile is treated as no credential.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{AdapterError, AdapterResult};
use crate::import_adapter::{default_import_notes, import_providers_from_agents, ImportAdapter};
use crate::types::{
    AgentInstallation, AgentKind, AgentProvider, ConfigFormat, CredentialExpression, ImportNotes,
    ImportableProvider, ParsedAgentConfig, ProposedOwnership,
};

/// Parsed `~/.codex/config.toml` / `~/.codex/config.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CodexSettings {
    /// The model type / profile name (`model_type`).
    #[serde(default, alias = "modelType")]
    model_type: Option<String>,
    /// The declared models: a TOML `[models]` table or a JSON list of ids.
    #[serde(default)]
    models: Option<CodexModels>,
    /// Where the API key lives.
    #[serde(default)]
    api_key: Option<CodexApiKey>,
}

/// The API key location, in priority order: `env_key`, then `value`, then `keyfile`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CodexApiKey {
    /// Env var name carrying the key (`api_key.env_key`).
    #[serde(default, alias = "envKey")]
    env_key: Option<String>,
    /// Inline literal key (`api_key.value`).
    #[serde(default)]
    value: Option<String>,
    /// Path to a file holding the key (`api_key.keyfile`).
    #[serde(default)]
    keyfile: Option<String>,
}

/// A single `[models.<id>]` entry (a TOML sub-table). Only the base URL is
/// meaningful for import; other keys are ignored.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CodexModelEntry {
    #[serde(default, alias = "baseUrl")]
    base_url: Option<String>,
}

/// The `models` declaration, which is structurally different per format:
/// a TOML `[models]` table (map of id → entry) or a JSON list of ids.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CodexModels {
    /// A JSON list of model ids (`"models": ["gpt-4o", "gpt-4s"]`).
    List(Vec<String>),
    /// A TOML `[models]` table keyed by model id.
    Table(HashMap<String, CodexModelEntry>),
}

impl CodexModels {
    /// Flatten the declaration into the list of model ids.
    fn model_ids(&self) -> Vec<String> {
        match self {
            CodexModels::List(list) => list.clone(),
            CodexModels::Table(map) => map.keys().cloned().collect(),
        }
    }
}

/// Parse raw Codex config (TOML **or** JSON) into a [`CodexSettings`].
///
/// TOML is tried first (`~/.codex/config.toml`); a TOML parse failure falls back
/// to JSON so the JSON variant (`~/.codex/config.json`) works too. A
/// `ConfigFormat` is returned alongside so the caller can record it.
pub fn parse_codex_config(content: &str) -> AdapterResult<(CodexSettings, ConfigFormat)> {
    if let Ok(settings) = toml::from_str::<CodexSettings>(content) {
        return Ok((settings, ConfigFormat::Toml));
    }
    let settings = serde_json::from_str::<CodexSettings>(content)
        .map_err(|e| AdapterError::Parse(e.to_string()))?;
    Ok((settings, ConfigFormat::Json))
}

/// Candidate Codex config file names, relative to a base directory.
const CONFIG_FILENAMES: [&str; 2] = [".codex/config.toml", ".codex/config.json"];

/// Environment variables that commonly carry Codex-related credentials.
const KNOWN_ENV_VARS: [&str; 1] = ["OPENAI_API_KEY"];

/// Detect Codex installations on the current machine (uses `$HOME`).
///
/// Reads every candidate config file read-only. Returns a single
/// [`AgentInstallation`] per parseable candidate, or
/// [`AdapterError::NotInstalled`] if none exists/parses.
pub fn detect_codex() -> AdapterResult<Vec<AgentInstallation>> {
    let home = std::env::var("HOME").map_err(|_| AdapterError::NotInstalled)?;
    detect_codex_in(&PathBuf::from(home))
}

/// Read-only Codex detection against an explicit base directory.
///
/// Candidate paths, in order:
///
/// ```text
/// {base}/.codex/config.toml
/// {base}/.codex/config.json
/// ```
///
/// Candidates must be regular files (directories are skipped); a candidate
/// that exists but fails to parse is skipped. Returns `Err(NotInstalled)` when
/// no candidate yields an installation.
pub fn detect_codex_in(base: &Path) -> AdapterResult<Vec<AgentInstallation>> {
    let mut installations = Vec::new();
    for name in CONFIG_FILENAMES {
        let candidate = base.join(name);
        let meta = match std::fs::metadata(&candidate) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(AdapterError::io(
                    candidate.to_string_lossy().into_owned(),
                    e,
                ))
            }
        };
        if !meta.is_file() {
            continue;
        }
        let bytes = std::fs::read(&candidate)
            .map_err(|e| AdapterError::io(candidate.to_string_lossy().into_owned(), e))?;
        let content = String::from_utf8_lossy(&bytes);
        if parse_codex_config(&content).is_err() {
            continue;
        }
        installations.push(AgentInstallation {
            id: "codex".to_string(),
            display_name: AgentKind::Codex.display_name().to_string(),
            config_paths: vec![crate::config_display_path(&candidate)],
            env_vars: KNOWN_ENV_VARS.iter().map(|s| (*s).to_string()).collect(),
        });
    }
    if installations.is_empty() {
        return Err(AdapterError::NotInstalled);
    }
    Ok(installations)
}

/// Classify a keyfile's *contents* purely for credential-status purposes.
///
/// Reads the file at `path` only to decide whether its entry is a `${VAR}`
/// reference (→ [`CredentialExpression::EnvVarName`]) or a literal (→
/// [`CredentialExpression::Literal`]). A missing/unreadable file yields
/// [`CredentialExpression::None`]. The value is never stored in any field other
/// than the classification itself.
fn classify_keyfile(path: &str) -> CredentialExpression {
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(_) => return CredentialExpression::None,
    };
    let trimmed = content.trim();
    if trimmed.len() > 2 && trimmed.starts_with("${") && trimmed.ends_with('}') {
        CredentialExpression::EnvVarName(trimmed[2..trimmed.len() - 1].to_string())
    } else if !trimmed.is_empty() {
        CredentialExpression::Literal(trimmed.to_string())
    } else {
        CredentialExpression::None
    }
}

/// Classify Codex's credential (the only agent that can carry a literal).
///
/// Priority: `api_key.env_key` → [`EnvVarName`], else a non-empty
/// `api_key.value` → [`Literal`], else a non-empty `api_key.keyfile` (read to
/// classify) → [`EnvVarName`] / [`Literal`], else none.
fn codex_credential(api_key: &Option<CodexApiKey>) -> CredentialExpression {
    let Some(key) = api_key else {
        return CredentialExpression::None;
    };
    if let Some(env) = &key.env_key {
        if !env.trim().is_empty() {
            return CredentialExpression::EnvVarName(env.clone());
        }
    }
    if let Some(value) = &key.value {
        if !value.trim().is_empty() {
            return CredentialExpression::Literal(value.clone());
        }
    }
    if let Some(keyfile) = &key.keyfile {
        if !keyfile.trim().is_empty() {
            return classify_keyfile(keyfile);
        }
    }
    CredentialExpression::None
}

/// Translate a parsed [`CodexSettings`] into the shared [`ParsedAgentConfig`].
///
/// Each model id in `models` becomes one provider (Codex usually has no base
/// URL, so `base_url` is left `None` and the protocol resolves downstream to
/// `openai-chat-completions`). Credential comes from `api_key` (the only agent
/// that can yield a literal, via `value` or `keyfile`).
fn codex_to_agent_config(settings: CodexSettings) -> ParsedAgentConfig {
    let model_ids = settings
        .models
        .as_ref()
        .map(CodexModels::model_ids)
        .unwrap_or_default();
    let credential = codex_credential(&settings.api_key);

    let providers: Vec<AgentProvider> = model_ids
        .into_iter()
        .map(|id| AgentProvider {
            id: id.clone(),
            display_name: id.clone(),
            base_url: None,
            credential: credential.clone(),
            models: vec![id],
        })
        .collect();

    let env_vars = settings
        .api_key
        .as_ref()
        .and_then(|k| k.env_key.clone())
        .filter(|v| !v.trim().is_empty())
        .into_iter()
        .collect();

    ParsedAgentConfig {
        agent: AgentKind::Codex,
        config_path: String::new(),
        format: ConfigFormat::Toml,
        providers,
        env_vars,
    }
}

/// The [`Codex`] import adapter (Milestone 8, increment 5).
///
/// [Codex]: https://github.com/openai/codex
pub struct CodexAdapter;

impl ImportAdapter for CodexAdapter {
    fn agent(&self) -> AgentKind {
        AgentKind::Codex
    }

    fn parse_config(&self, contents: &str) -> AdapterResult<ParsedAgentConfig> {
        let (settings, format) = parse_codex_config(contents)?;
        let mut config = codex_to_agent_config(settings);
        config.format = format;
        Ok(config)
    }

    fn import_providers(
        &self,
        config: &ParsedAgentConfig,
    ) -> Vec<(ImportableProvider, ProposedOwnership)> {
        import_providers_from_agents(&config.providers)
    }

    fn import_notes(&self, config: &ParsedAgentConfig) -> ImportNotes {
        default_import_notes(&config.providers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{AgentInstallation, CredentialStatusKind, Ownership};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    /// Monotonic counter so parallel tests never collide on a temp path even
    /// when `SystemTime::now()` resolves to the same nanosecond.
    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn installation() -> AgentInstallation {
        AgentInstallation {
            id: "codex".to_string(),
            display_name: "Codex".to_string(),
            config_paths: vec![".codex/config.toml".to_string()],
            env_vars: vec!["OPENAI_API_KEY".to_string()],
        }
    }

    fn provider_ids(proposal: &crate::types::ImportProposal) -> Vec<String> {
        proposal.providers.iter().map(|p| p.id.clone()).collect()
    }

    /// Write a throwaway keyfile fixture under the temp dir and return its path.
    fn temp_keyfile(contents: &str) -> std::path::PathBuf {
        let nonce = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let mut path = std::env::temp_dir();
        path.push(format!(
            "codex-keyfile-test-{}-{}-{}",
            std::process::id(),
            nanos,
            nonce
        ));
        std::fs::write(&path, contents).expect("write keyfile fixture");
        path
    }

    #[test]
    fn parses_toml_config() {
        let toml = r#"
model_type = "chat"
[api_key]
env_key = "OPENAI_API_KEY"
[models]
"gpt-4o" = {}
"gpt-4o-mini" = {}
"#;
        let adapter = CodexAdapter;
        let config = adapter.parse_config(toml).expect("parse");

        assert_eq!(config.agent, AgentKind::Codex);
        assert_eq!(config.format, ConfigFormat::Toml);
        let mut ids: Vec<String> = config.providers.iter().map(|p| p.id.clone()).collect();
        ids.sort();
        assert_eq!(ids, vec!["gpt-4o".to_string(), "gpt-4o-mini".to_string()]);
        for p in &config.providers {
            assert_eq!(p.base_url, None);
            assert_eq!(p.models, vec![p.id.clone()]);
        }
        assert_eq!(
            config.providers[0].credential,
            CredentialExpression::EnvVarName("OPENAI_API_KEY".to_string())
        );
    }

    #[test]
    fn parses_json_config() {
        let json = r#"{
            "model_type": "chat",
            "api_key": { "value": "sk-codex-inline" },
            "models": ["gpt-4o", "gpt-4o-mini"]
        }"#;
        let adapter = CodexAdapter;
        let config = adapter.parse_config(json).expect("parse");

        assert_eq!(config.agent, AgentKind::Codex);
        assert_eq!(config.format, ConfigFormat::Json);
        assert_eq!(config.providers.len(), 2);
        assert_eq!(
            config.providers[0].credential,
            CredentialExpression::Literal("sk-codex-inline".to_string())
        );
    }

    #[test]
    fn credential_is_env_var_name_not_literal_value() {
        // Value-blind: only the variable *name* is observed.
        let json = r#"{
            "api_key": { "env_key": "OPENAI_API_KEY", "value": "sk-SECRET" },
            "models": ["gpt-4o"]
        }"#;
        let adapter = CodexAdapter;
        let config = adapter.parse_config(json).expect("parse");
        // env_key wins over the inline value.
        assert_eq!(
            config.providers[0].credential,
            CredentialExpression::EnvVarName("OPENAI_API_KEY".to_string())
        );
    }

    #[test]
    fn inline_value_is_a_literal_credential() {
        // A non-empty inline value is a literal credential (present, needs
        // confirmation) rather than an environment reference.
        let json = r#"{
            "api_key": { "value": "sk-codex-inline" },
            "models": ["gpt-4o"]
        }"#;
        let adapter = CodexAdapter;
        let config = adapter.parse_config(json).expect("parse");
        assert_eq!(
            config.providers[0].credential,
            CredentialExpression::Literal("sk-codex-inline".to_string())
        );
    }

    #[test]
    fn keyfile_is_read_only_to_classify_value_never_exposed() {
        // The keyfile *content* (the secret) is distinct from its *path*.
        let key_secret = "sk-codex-keyfile-secret";
        let key_path = temp_keyfile(key_secret);
        let key_path_str = key_path.to_string_lossy().to_string();

        // JSON variant so no TOML/table handling is involved.
        let json =
            format!(r#"{{ "api_key": {{ "keyfile": "{key_path_str}" }}, "models": ["gpt-4o"] }}"#);
        let adapter = CodexAdapter;
        let config = adapter.parse_config(&json).expect("parse");
        let notes = adapter.import_notes(&config);

        // A literal keyfile entry classifies as a present literal (the value is
        // read *only* to classify; it is not persisted in env_vars / notes).
        assert_eq!(
            config.providers[0].credential,
            CredentialExpression::Literal(key_secret.to_string())
        );

        // The secret value is never exposed outside the credential classification:
        // it is absent from the env-var names and from the import notes.
        assert!(
            !config.env_vars.iter().any(|v| v == key_secret),
            "secret leaked into env_vars"
        );
        assert!(
            !notes.unsupported.iter().any(|n| n.contains(key_secret)),
            "secret leaked into notes"
        );

        let _ = std::fs::remove_file(&key_path);
    }

    #[test]
    fn keyfile_env_ref_is_classified_as_environment_var_name() {
        // A keyfile whose entry is a ${VAR} reference classifies as EnvVarName,
        // with the variable *name* (not a secret value) retained.
        let key_path = temp_keyfile("${OPENAI_API_KEY}");
        let key_str = key_path.to_string_lossy().to_string();
        let json =
            format!(r#"{{ "api_key": {{ "keyfile": "{key_str}" }}, "models": ["gpt-4o"] }}"#);
        let adapter = CodexAdapter;
        let config = adapter.parse_config(&json).expect("parse");
        assert_eq!(
            config.providers[0].credential,
            CredentialExpression::EnvVarName("OPENAI_API_KEY".to_string())
        );
        let _ = std::fs::remove_file(&key_path);
    }

    #[test]
    fn import_providers_and_plan_match() {
        let json = r#"{
            "api_key": { "env_key": "OPENAI_API_KEY" },
            "models": ["gpt-4o"]
        }"#;
        let adapter = CodexAdapter;
        let config = adapter.parse_config(json).expect("parse");

        let providers = adapter.import_providers(&config);
        assert_eq!(providers.len(), 1);
        let (provider, ownership) = &providers[0];
        assert_eq!(provider.id, "gpt-4o");
        assert!(provider.credential_importable);
        assert_eq!(*ownership, ProposedOwnership::UmrManaged);

        let proposal = adapter.plan_import(&installation(), &config);
        assert_eq!(provider_ids(&proposal), vec!["gpt-4o".to_string()]);
        assert_eq!(proposal.credentials.len(), 1);
        assert_eq!(
            proposal.credentials[0].status,
            CredentialStatusKind::EnvironmentRef
        );
    }

    #[test]
    fn empty_config_yields_no_providers() {
        let adapter = CodexAdapter;
        let config = adapter.parse_config(r#"{}"#).expect("parse");
        assert!(config.providers.is_empty());
        assert!(adapter.import_providers(&config).is_empty());
    }

    #[test]
    fn notes_flag_provider_without_endpoint_or_credential() {
        let json = r#"{"models":["gpt-orphan"]}"#;
        let adapter = CodexAdapter;
        let config = adapter.parse_config(json).expect("parse");
        let notes = adapter.import_notes(&config);
        assert!(notes
            .unsupported
            .iter()
            .any(|n| n.contains("gpt-orphan") && n.contains("cannot become")));
    }

    #[test]
    fn ownership_type_is_present_for_reference() {
        // Sanity that the ownership vocabulary used above exists.
        assert_ne!(ProposedOwnership::UmrManaged, ProposedOwnership::Unknown);
        let _ = Ownership::UmrManaged;
    }

    fn detect_fixture(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("umr-codex-detect-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn detect_in_fixture_finds_installation() {
        let dir = detect_fixture("found");
        std::fs::create_dir_all(dir.join(".codex")).expect("config dir");
        let config_path = dir.join(".codex/config.toml");
        std::fs::write(
            &config_path,
            "model_type = \"openai\"\n[models]\n\"gpt-4o\" = {}\n[api_key]\nenv_key = \"OPENAI_API_KEY\"\n",
        )
        .expect("write fixture");

        let installations = detect_codex_in(&dir).expect("fixture detected");
        assert_eq!(installations.len(), 1);
        let installation = &installations[0];
        assert_eq!(installation.id, "codex");
        assert_eq!(installation.display_name, "Codex");
        assert_eq!(installation.config_paths.len(), 1);
        assert!(installation.config_paths[0].ends_with(".codex/config.toml"));
        assert!(installation
            .env_vars
            .contains(&"OPENAI_API_KEY".to_string()));
        // `_in(base)` never consults $HOME: the reported path lives under base.
        assert!(installation.config_paths[0].starts_with(&dir.to_string_lossy().to_string()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_in_accepts_json_candidate() {
        let dir = detect_fixture("json");
        std::fs::create_dir_all(dir.join(".codex")).expect("config dir");
        std::fs::write(
            dir.join(".codex/config.json"),
            r#"{"models":["gpt-4o"],"api_key":{"env_key":"OPENAI_API_KEY"}}"#,
        )
        .expect("write fixture");
        let installations = detect_codex_in(&dir).expect("json detected");
        assert_eq!(installations.len(), 1);
        assert!(installations[0].config_paths[0].ends_with(".codex/config.json"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_missing_returns_not_installed() {
        let dir = detect_fixture("missing");
        assert!(matches!(
            detect_codex_in(&dir),
            Err(AdapterError::NotInstalled)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_in_ignores_directory_with_config_name() {
        let dir = detect_fixture("dir");
        std::fs::create_dir_all(dir.join(".codex/config.toml")).expect("dir");
        assert!(matches!(
            detect_codex_in(&dir),
            Err(AdapterError::NotInstalled)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_in_skips_malformed_config() {
        let dir = detect_fixture("malformed");
        std::fs::create_dir_all(dir.join(".codex")).expect("config dir");
        std::fs::write(dir.join(".codex/config.toml"), "not a config at all").expect("write");
        assert!(matches!(
            detect_codex_in(&dir),
            Err(AdapterError::NotInstalled)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
