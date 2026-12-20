//! Read-only Aider coding-agent import adapter (Milestone 8, increment 4).
//!
//! This module implements the *import* half of the [Aider] coding agent. It
//! never writes to disk: it parses the agent's `~/.aider.conf.json` (plain
//! JSON) or `~/.aider.conf.yml` (YAML) into the shared agent-agnostic view and
//! exposes an [`ImportAdapter`] so UMR can propose what to import into the
//! registry.
//!
//! The public surface is deliberately small:
//!
//! * [`parse_aider_config`] — JSON **or** YAML parsing (JSON tried first).
//! * [`AiderAdapter`] — the [`ImportAdapter`] implementation.
//!
//! [Aider]: https://aider.chat/docs/config/aider-conf.html
//!
//! Credential handling is **value-blind** (spec §13): an `api_key_env` entry
//! contributes its *variable name* (`EnvVarName("ANTHROPIC_API_KEY")`), never
//! the literal value. An inline `api_key` is a literal credential (its value is
//! observed for the purpose of a credential-status *presence* check only — the
//! same as Gemini's inline `apiKey`). Each provider's own `base_url`
//! contributes the base URL *value* (that is not a secret).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{AdapterError, AdapterResult};
use crate::import_adapter::{default_import_notes, import_providers_from_agents, ImportAdapter};
use crate::types::{
    AgentInstallation, AgentKind, AgentProvider, ConfigFormat, CredentialExpression, ImportNotes,
    ImportableProvider, ParsedAgentConfig, ProposedOwnership,
};

/// Parsed `~/.aider.conf.json` / `~/.aider.conf.yml`.
///
/// Providers live in the `model_provider_base_urls` map, keyed by provider
/// name; `model` / `models` give the default model ids applied to each.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AiderSettings {
    /// Single default model id (`model`).
    #[serde(default, alias = "modelSetting")]
    model: Option<String>,
    /// Default model ids (`models`).
    #[serde(default, alias = "modelList")]
    models: Option<Vec<String>>,
    /// Per-provider configuration map keyed by provider name.
    #[serde(default, alias = "modelProviderBaseUrls")]
    model_provider_base_urls: HashMap<String, AiderProvider>,
}

/// One provider's configuration inside `model_provider_base_urls`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AiderProvider {
    /// Env var name carrying this provider's API key (`api_key_env`).
    #[serde(default, alias = "apiKeyEnv")]
    api_key_env: Option<String>,
    /// Provider base URL (OpenAI-compatible endpoint).
    #[serde(default, alias = "baseUrl")]
    base_url: Option<String>,
    /// Optional inline literal API key (`api_key`).
    #[serde(default, alias = "apiKey")]
    api_key: Option<String>,
}

/// Parse raw Aider config (JSON **or** YAML) into an [`AiderSettings`].
///
/// JSON is tried first (Aider's `.conf.json` is plain JSON); a JSON parse
/// failure falls back to YAML so the YAML variant (`~/.aider.conf.yml`) works
/// too. A `ConfigFormat` is returned alongside so the caller can record it.
pub fn parse_aider_config(content: &str) -> AdapterResult<(AiderSettings, ConfigFormat)> {
    if let Ok(settings) = serde_json::from_str::<AiderSettings>(content) {
        return Ok((settings, ConfigFormat::Json));
    }
    let settings = serde_yaml::from_str::<AiderSettings>(content)
        .map_err(|e| AdapterError::Parse(e.to_string()))?;
    Ok((settings, ConfigFormat::Yaml))
}

/// Candidate Aider config file names, relative to a base directory.
const CONFIG_FILENAMES: [&str; 3] = [".aider.conf.json", ".aider.conf.yml", ".aider.conf.yaml"];

/// Environment variables that commonly carry Aider-related credentials.
const KNOWN_ENV_VARS: [&str; 3] = ["ANTHROPIC_API_KEY", "OPENAI_API_KEY", "OPENROUTER_API_KEY"];

/// Detect Aider installations on the current machine (uses `$HOME`).
///
/// Reads every candidate config file read-only. Returns a single
/// [`AgentInstallation`] per parseable candidate, or
/// [`AdapterError::NotInstalled`] if none exists/parses.
pub fn detect_aider() -> AdapterResult<Vec<AgentInstallation>> {
    let home = std::env::var("HOME").map_err(|_| AdapterError::NotInstalled)?;
    detect_aider_in(&PathBuf::from(home))
}

/// Read-only Aider detection against an explicit base directory.
///
/// Candidate paths, in order:
///
/// ```text
/// {base}/.aider.conf.json
/// {base}/.aider.conf.yml
/// {base}/.aider.conf.yaml
/// ```
///
/// Candidates are checked with `fs::metadata` (must be a regular file;
/// directories are skipped). A candidate that exists but fails to parse is
/// skipped. Returns `Err(NotInstalled)` when no candidate yields an
/// installation.
pub fn detect_aider_in(base: &Path) -> AdapterResult<Vec<AgentInstallation>> {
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
        if parse_aider_config(&content).is_err() {
            continue;
        }
        installations.push(AgentInstallation {
            id: "aider".to_string(),
            display_name: AgentKind::Aider.display_name().to_string(),
            config_paths: vec![crate::config_display_path(&candidate)],
            env_vars: KNOWN_ENV_VARS.iter().map(|s| (*s).to_string()).collect(),
        });
    }
    if installations.is_empty() {
        return Err(AdapterError::NotInstalled);
    }
    Ok(installations)
}

/// Classify a single Aider provider's credential.
///
/// Priority: an explicit non-empty `api_key_env` is an env-var reference
/// (value-blind), otherwise a non-empty inline `api_key` is a literal
/// credential, otherwise there is no credential.
fn aider_credential(provider: &AiderProvider) -> CredentialExpression {
    if let Some(env) = provider.api_key_env.as_deref().filter(|s| !s.is_empty()) {
        CredentialExpression::EnvVarName(env.to_string())
    } else if let Some(key) = provider.api_key.as_deref().filter(|s| !s.is_empty()) {
        CredentialExpression::Literal(key.to_string())
    } else {
        CredentialExpression::None
    }
}

/// Translate a parsed [`AiderSettings`] into the shared [`ParsedAgentConfig`].
///
/// Each entry of `model_provider_base_urls` becomes one provider (Aider keys
/// providers by name, each with its own `api_key_env` / `base_url`). The default
/// model ids come from `models` when present, else the single `model`.
fn aider_to_agent_config(settings: AiderSettings) -> ParsedAgentConfig {
    let default_models: Vec<String> = match &settings.models {
        Some(v) if !v.is_empty() => v.clone(),
        Some(_) => Vec::new(),
        None => match &settings.model {
            Some(m) => vec![m.clone()],
            None => Vec::new(),
        },
    };

    // Collect the env var names up front (borrows), before the map is consumed.
    let mut env_vars: Vec<String> = settings
        .model_provider_base_urls
        .values()
        .filter_map(|p| p.api_key_env.clone())
        .collect();
    env_vars.sort();

    let providers: Vec<AgentProvider> = settings
        .model_provider_base_urls
        .into_iter()
        .map(|(name, provider)| {
            let credential = aider_credential(&provider);
            AgentProvider {
                id: name.clone(),
                display_name: name,
                base_url: provider.base_url,
                credential,
                models: default_models.clone(),
            }
        })
        .collect();

    ParsedAgentConfig {
        agent: AgentKind::Aider,
        config_path: String::new(),
        format: ConfigFormat::Json,
        providers,
        env_vars,
    }
}

/// The [`Aider`] import adapter (Milestone 8, increment 4).
///
/// [Aider]: https://aider.chat/docs/config/aider-conf.html
pub struct AiderAdapter;

impl ImportAdapter for AiderAdapter {
    fn agent(&self) -> AgentKind {
        AgentKind::Aider
    }

    fn parse_config(&self, contents: &str) -> AdapterResult<ParsedAgentConfig> {
        let (settings, format) = parse_aider_config(contents)?;
        let mut config = aider_to_agent_config(settings);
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

    fn installation() -> AgentInstallation {
        AgentInstallation {
            id: "aider".to_string(),
            display_name: "Aider".to_string(),
            config_paths: vec![".aider.conf.json".to_string()],
            env_vars: vec!["ANTHROPIC_API_KEY".to_string()],
        }
    }

    fn provider_ids(proposal: &crate::types::ImportProposal) -> Vec<String> {
        proposal.providers.iter().map(|p| p.id.clone()).collect()
    }

    #[test]
    fn parses_json_config_and_providers() {
        let json = r#"{
            "model": "anthropic/claude-3-5-sonnet",
            "model_provider_base_urls": {
                "anthropic": {
                    "api_key_env": "ANTHROPIC_API_KEY",
                    "base_url": "https://api.anthropic.com"
                }
            }
        }"#;
        let adapter = AiderAdapter;
        let config = adapter.parse_config(json).expect("parse");

        assert_eq!(config.agent, AgentKind::Aider);
        assert_eq!(config.format, ConfigFormat::Json);
        assert_eq!(config.providers.len(), 1);

        let provider = &config.providers[0];
        assert_eq!(provider.id, "anthropic");
        assert_eq!(provider.display_name, "anthropic");
        assert_eq!(
            provider.base_url.as_deref(),
            Some("https://api.anthropic.com")
        );
        assert_eq!(
            provider.models,
            vec!["anthropic/claude-3-5-sonnet".to_string()]
        );
        assert_eq!(
            provider.credential,
            CredentialExpression::EnvVarName("ANTHROPIC_API_KEY".to_string())
        );
    }

    #[test]
    fn parses_yaml_config() {
        let yaml = r#"
model: openai/gpt-4o
model_provider_base_urls:
  openrouter:
    api_key_env: OPENROUTER_API_KEY
    base_url: https://openrouter.example.com/api/v1
"#;
        let adapter = AiderAdapter;
        let config = adapter.parse_config(yaml).expect("parse");

        assert_eq!(config.agent, AgentKind::Aider);
        assert_eq!(config.format, ConfigFormat::Yaml);
        assert_eq!(config.providers.len(), 1);

        let provider = &config.providers[0];
        assert_eq!(provider.id, "openrouter");
        assert_eq!(
            provider.base_url.as_deref(),
            Some("https://openrouter.example.com/api/v1")
        );
        assert_eq!(provider.models, vec!["openai/gpt-4o".to_string()]);
    }

    #[test]
    fn credential_is_env_var_name_not_literal_value() {
        // Value-blind: the secret *value* is never observed — only the variable
        // name. See spec §13.
        let json = r#"{
            "model_provider_base_urls": {
                "anthropic": {
                    "api_key_env": "ANTHROPIC_API_KEY",
                    "api_key": "sk-ant-SECRET"
                }
            }
        }"#;
        let adapter = AiderAdapter;
        let config = adapter.parse_config(json).expect("parse");
        // api_key_env wins over the inline api_key.
        assert_eq!(
            config.providers[0].credential,
            CredentialExpression::EnvVarName("ANTHROPIC_API_KEY".to_string())
        );
    }

    #[test]
    fn inline_api_key_is_a_literal_credential() {
        // No api_key_env, so a non-empty inline api_key is a literal credential
        // (observed for presence only).
        let json = r#"{
            "model_provider_base_urls": {
                "openai": { "api_key": "sk-openai-inline" }
            }
        }"#;
        let adapter = AiderAdapter;
        let config = adapter.parse_config(json).expect("parse");
        assert_eq!(
            config.providers[0].credential,
            CredentialExpression::Literal("sk-openai-inline".to_string())
        );
    }

    #[test]
    fn one_provider_per_map_entry() {
        let json = r#"{
            "models": ["model/a", "model/b"],
            "model_provider_base_urls": {
                "anthropic": { "api_key_env": "ANTHROPIC_API_KEY" },
                "openrouter": { "api_key_env": "OPENROUTER_API_KEY" }
            }
        }"#;
        let adapter = AiderAdapter;
        let config = adapter.parse_config(json).expect("parse");

        assert_eq!(config.providers.len(), 2);
        let mut ids: Vec<String> = config.providers.iter().map(|p| p.id.clone()).collect();
        ids.sort();
        // Provider order in the map is not significant; assert the set.
        assert_eq!(ids, vec!["anthropic".to_string(), "openrouter".to_string()]);
        // The default model ids apply to every provider.
        for p in &config.providers {
            assert_eq!(p.models, vec!["model/a".to_string(), "model/b".to_string()]);
        }
    }

    #[test]
    fn import_providers_and_plan_match() {
        let json = r#"{
            "model": "anthropic/x",
            "model_provider_base_urls": {
                "anthropic": { "api_key_env": "ANTHROPIC_API_KEY", "base_url": "https://api.anthropic.com" }
            }
        }"#;
        let adapter = AiderAdapter;
        let config = adapter.parse_config(json).expect("parse");

        let providers = adapter.import_providers(&config);
        assert_eq!(providers.len(), 1);
        let (provider, ownership) = &providers[0];
        assert_eq!(provider.id, "anthropic");
        assert!(provider.credential_importable);
        assert_eq!(*ownership, ProposedOwnership::UmrManaged);

        let proposal = adapter.plan_import(&installation(), &config);
        assert_eq!(provider_ids(&proposal), vec!["anthropic".to_string()]);
        assert_eq!(proposal.credentials.len(), 1);
        assert_eq!(
            proposal.credentials[0].status,
            CredentialStatusKind::EnvironmentRef
        );
    }

    #[test]
    fn notes_flag_provider_without_endpoint_or_credential() {
        let json = r#"{
            "model_provider_base_urls": { "orphan": {} }
        }"#;
        let adapter = AiderAdapter;
        let config = adapter.parse_config(json).expect("parse");
        let notes = adapter.import_notes(&config);
        assert!(notes
            .unsupported
            .iter()
            .any(|n| n.contains("orphan") && n.contains("cannot become")));
    }

    #[test]
    fn empty_config_yields_no_providers() {
        let adapter = AiderAdapter;
        let config = adapter
            .parse_config(r#"{"model_provider_base_urls":{}}"#)
            .expect("parse");
        assert!(config.providers.is_empty());
        assert!(adapter.import_providers(&config).is_empty());
    }

    #[test]
    fn ownership_type_is_present_for_reference() {
        // Sanity that the ownership vocabulary used above exists.
        assert_ne!(ProposedOwnership::UmrManaged, ProposedOwnership::Unknown);
        let _ = Ownership::UmrManaged;
    }

    fn detect_fixture(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("umr-aider-detect-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn detect_in_fixture_finds_installation() {
        let dir = detect_fixture("found");
        let config_path = dir.join(".aider.conf.json");
        std::fs::write(
            &config_path,
            r#"{"model_provider_base_urls":{"anthropic":{"api_key_env":"ANTHROPIC_API_KEY"}}}"#,
        )
        .expect("write fixture");

        let installations = detect_aider_in(&dir).expect("fixture detected");
        assert_eq!(installations.len(), 1);
        let installation = &installations[0];
        assert_eq!(installation.id, "aider");
        assert_eq!(installation.display_name, "Aider");
        assert_eq!(installation.config_paths.len(), 1);
        assert!(installation.config_paths[0].ends_with(".aider.conf.json"));
        assert!(installation
            .env_vars
            .contains(&"ANTHROPIC_API_KEY".to_string()));
        // `_in(base)` never consults $HOME: the reported path lives under base.
        assert!(installation.config_paths[0].starts_with(&dir.to_string_lossy().to_string()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_in_accepts_yaml_and_yaml_variants() {
        let dir = detect_fixture("yaml");
        std::fs::write(
            dir.join(".aider.conf.yml"),
            "model_provider_base_urls:\n  openrouter:\n    api_key_env: OPENROUTER_API_KEY\n",
        )
        .expect("write fixture");
        let installations = detect_aider_in(&dir).expect("yml detected");
        assert_eq!(installations.len(), 1);
        assert!(installations[0].config_paths[0].ends_with(".aider.conf.yml"));

        std::fs::remove_file(dir.join(".aider.conf.yml")).expect("remove");
        std::fs::write(
            dir.join(".aider.conf.yaml"),
            "model_provider_base_urls:\n  openrouter:\n    api_key_env: OPENROUTER_API_KEY\n",
        )
        .expect("write fixture");
        let installations = detect_aider_in(&dir).expect("yaml detected");
        assert_eq!(installations.len(), 1);
        assert!(installations[0].config_paths[0].ends_with(".aider.conf.yaml"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_missing_returns_not_installed() {
        let dir = detect_fixture("missing");
        assert!(matches!(
            detect_aider_in(&dir),
            Err(AdapterError::NotInstalled)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_in_ignores_directory_with_config_name() {
        let dir = detect_fixture("dir");
        std::fs::create_dir_all(dir.join(".aider.conf.json")).expect("dir");
        assert!(matches!(
            detect_aider_in(&dir),
            Err(AdapterError::NotInstalled)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_in_skips_malformed_config() {
        let dir = detect_fixture("malformed");
        std::fs::write(dir.join(".aider.conf.json"), "not a config at all").expect("write");
        assert!(matches!(
            detect_aider_in(&dir),
            Err(AdapterError::NotInstalled)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
