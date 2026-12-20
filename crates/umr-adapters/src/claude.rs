//! Read-only Claude coding-agent import adapter (Milestone 8, increment 2).
//!
//! This module implements the *import* half of the [Claude] coding agent
//! (Anthropic's CLI). It never writes to disk: it parses the agent's
//! `~/.claude/settings.json` (plain JSON) into the shared agent-agnostic view
//! and exposes an [`ImportAdapter`] so UMR can propose what to import into the
//! registry.
//!
//! The public surface is deliberately small:
//!
//! * [`parse_claude_config`] — pure JSON parsing.
//! * [`ClaudeAdapter`] — the [`ImportAdapter`] implementation.
//!
//! [Claude]: https://docs.anthropic.com/en/docs/claude-code/settings
//!
//! Credential handling is **value-blind** (spec §13): an `env.ANTHROPIC_API_KEY`
//! entry contributes its *variable name* (`EnvVarName("ANTHROPIC_API_KEY")`),
//! never the literal value. `ANTHROPIC_BASE_URL` contributes the base URL
//! *value* (that is not a secret).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{AdapterError, AdapterResult};
use crate::import_adapter::{default_import_notes, import_providers_from_agents, ImportAdapter};
use crate::types::{
    AgentInstallation, AgentKind, AgentProvider, ConfigFormat, CredentialExpression, ImportNotes,
    ImportableProvider, ParsedAgentConfig, ProposedOwnership,
};

/// Parsed `~/.claude/settings.json`.
///
/// `env` is keyed by variable name (the API key lives at
/// `ANTHROPIC_API_KEY`, the base URL at `ANTHROPIC_BASE_URL`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClaudeSettings {
    #[serde(default)]
    env: HashMap<String, String>,
    #[serde(default, alias = "additionalModels")]
    additional_models: Vec<ClaudeModel>,
}

/// A single model declaration in Claude's `additionalModels` array.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClaudeModel {
    /// Stable model id (e.g. `anthropic/claude-3-5-sonnet`).
    #[serde(alias = "id")]
    id: String,
    #[serde(alias = "display_name", alias = "displayName")]
    display_name: Option<String>,
    #[serde(alias = "base_url", alias = "baseUrl", alias = "url")]
    base_url: Option<String>,
}

/// Parse raw Claude settings JSON into a [`ClaudeSettings`].
///
/// Plain JSON only (Claude's `settings.json` is not JSONC); a parse failure
/// returns [`AdapterError::Parse`].
pub fn parse_claude_config(content: &str) -> AdapterResult<ClaudeSettings> {
    serde_json::from_str(content).map_err(|e| AdapterError::Parse(e.to_string()))
}

/// Candidate Claude config file name, relative to a base directory.
const CONFIG_FILENAME: &str = ".claude/settings.json";

/// Environment variables that commonly carry Claude-related credentials.
const KNOWN_ENV_VARS: [&str; 1] = ["ANTHROPIC_API_KEY"];

/// Detect Claude installations on the current machine (uses `$HOME`).
///
/// Reads `{HOME}/.claude/settings.json` read-only. Returns a single
/// [`AgentInstallation`] if the config file parses, or
/// [`AdapterError::NotInstalled`] otherwise.
pub fn detect_claude() -> AdapterResult<Vec<AgentInstallation>> {
    let home = std::env::var("HOME").map_err(|_| AdapterError::NotInstalled)?;
    detect_claude_in(&PathBuf::from(home))
}

/// Read-only Claude detection against an explicit base directory.
///
/// The single candidate path is `{base}/.claude/settings.json`. It must be a
/// regular file (directories are skipped); a candidate that exists but fails
/// to parse is skipped. Returns `Err(NotInstalled)` when no installation is
/// found.
pub fn detect_claude_in(base: &Path) -> AdapterResult<Vec<AgentInstallation>> {
    let candidate = base.join(CONFIG_FILENAME);
    let meta = match std::fs::metadata(&candidate) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(AdapterError::NotInstalled)
        }
        Err(e) => {
            return Err(AdapterError::io(
                candidate.to_string_lossy().into_owned(),
                e,
            ))
        }
    };
    if !meta.is_file() {
        return Err(AdapterError::NotInstalled);
    }
    let bytes = std::fs::read(&candidate)
        .map_err(|e| AdapterError::io(candidate.to_string_lossy().into_owned(), e))?;
    let content = String::from_utf8_lossy(&bytes);
    if parse_claude_config(&content).is_err() {
        return Err(AdapterError::NotInstalled);
    }
    Ok(vec![AgentInstallation {
        id: "claude".to_string(),
        display_name: AgentKind::Claude.display_name().to_string(),
        config_paths: vec![crate::config_display_path(&candidate)],
        env_vars: KNOWN_ENV_VARS.iter().map(|s| (*s).to_string()).collect(),
    }])
}

/// Translate a parsed [`ClaudeSettings`] into the shared [`ParsedAgentConfig`].
///
/// Credential lives at `env.ANTHROPIC_API_KEY` → [`CredentialExpression::EnvVarName`]
/// (value-blind). Base URL comes from `env.ANTHROPIC_BASE_URL`, or each model's
/// own `base_url` when present. Each `additionalModels` entry becomes one
/// provider (Claude lets a model point at a custom endpoint).
fn claude_to_agent_config(settings: ClaudeSettings) -> ParsedAgentConfig {
    let credential = settings
        .env
        .get("ANTHROPIC_API_KEY")
        .map(|_| CredentialExpression::EnvVarName("ANTHROPIC_API_KEY".to_string()));
    let shared_base_url = settings.env.get("ANTHROPIC_BASE_URL").cloned();

    let providers = settings
        .additional_models
        .into_iter()
        .map(|m| AgentProvider {
            id: m.id.clone(),
            display_name: m.display_name.unwrap_or_else(|| m.id.clone()),
            base_url: m.base_url.or(shared_base_url.clone()),
            credential: credential.clone().unwrap_or(CredentialExpression::None),
            models: vec![m.id],
        })
        .collect();

    let mut env_vars: Vec<String> = settings.env.keys().cloned().collect();
    env_vars.sort();

    ParsedAgentConfig {
        agent: AgentKind::Claude,
        config_path: String::new(),
        format: ConfigFormat::Json,
        providers,
        env_vars,
    }
}

/// The [`Claude`] import adapter (Milestone 8, increment 2).
///
/// [Claude]: https://docs.anthropic.com/en/docs/claude-code/settings
pub struct ClaudeAdapter;

impl ImportAdapter for ClaudeAdapter {
    fn agent(&self) -> AgentKind {
        AgentKind::Claude
    }

    fn parse_config(&self, contents: &str) -> AdapterResult<ParsedAgentConfig> {
        let settings = parse_claude_config(contents)?;
        Ok(claude_to_agent_config(settings))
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
            id: "claude".to_string(),
            display_name: "Claude".to_string(),
            config_paths: vec![".claude/settings.json".to_string()],
            env_vars: vec!["ANTHROPIC_API_KEY".to_string()],
        }
    }

    fn provider_ids(proposal: &crate::types::ImportProposal) -> Vec<String> {
        proposal.providers.iter().map(|p| p.id.clone()).collect()
    }

    #[test]
    fn parses_additional_models_and_env() {
        let json = r#"{
            "env": {
                "ANTHROPIC_API_KEY": "sk-ant-SECRET",
                "ANTHROPIC_BASE_URL": "https://api.anthropic.com"
            },
            "additionalModels": [
                {
                    "id": "anthropic/claude-3-5-sonnet",
                    "display_name": "Claude 3.5 Sonnet",
                    "base_url": "https://proxy.example.com"
                },
                {"id": "anthropic/claude-haiku"}
            ]
        }"#;
        let adapter = ClaudeAdapter;
        let config = adapter.parse_config(json).expect("parse");

        assert_eq!(config.agent, AgentKind::Claude);
        assert_eq!(config.format, ConfigFormat::Json);
        assert_eq!(config.providers.len(), 2);

        let first = &config.providers[0];
        assert_eq!(first.id, "anthropic/claude-3-5-sonnet");
        assert_eq!(first.display_name, "Claude 3.5 Sonnet");
        assert_eq!(first.base_url.as_deref(), Some("https://proxy.example.com"));
        assert_eq!(
            first.models,
            vec!["anthropic/claude-3-5-sonnet".to_string()]
        );

        // Second model falls back to the shared env base URL.
        let second = &config.providers[1];
        assert_eq!(
            second.base_url.as_deref(),
            Some("https://api.anthropic.com")
        );
        assert_eq!(second.models, vec!["anthropic/claude-haiku".to_string()]);
    }

    #[test]
    fn credential_is_env_var_name_not_literal_value() {
        // Value-blind: the secret *value* is never observed — only the variable
        // name. See spec §13.
        let json = r#"{"env":{"ANTHROPIC_API_KEY":"sk-ant-SECRET"},"additionalModels":[{"id":"anthropic/x"}]}"#;
        let adapter = ClaudeAdapter;
        let config = adapter.parse_config(json).expect("parse");
        assert_eq!(
            config.providers[0].credential,
            CredentialExpression::EnvVarName("ANTHROPIC_API_KEY".to_string())
        );
    }

    #[test]
    fn import_providers_and_plan_match() {
        let json = r#"{"env":{"ANTHROPIC_API_KEY":"sk-ant-x"},"additionalModels":[{"id":"anthropic/x","base_url":"https://api.anthropic.com"}]}"#;
        let adapter = ClaudeAdapter;
        let config = adapter.parse_config(json).expect("parse");

        let providers = adapter.import_providers(&config);
        assert_eq!(providers.len(), 1);
        let (provider, ownership) = &providers[0];
        assert_eq!(provider.id, "anthropic/x");
        assert!(provider.credential_importable);
        assert_eq!(*ownership, ProposedOwnership::UmrManaged);

        let proposal = adapter.plan_import(&installation(), &config);
        assert_eq!(provider_ids(&proposal), vec!["anthropic/x".to_string()]);
        assert_eq!(proposal.credentials.len(), 1);
        assert_eq!(
            proposal.credentials[0].status,
            CredentialStatusKind::EnvironmentRef
        );
    }

    #[test]
    fn notes_flag_provider_without_endpoint_or_credential() {
        let json = r#"{"additionalModels":[{"id":"anthropic/orphan"}]}"#;
        let adapter = ClaudeAdapter;
        let config = adapter.parse_config(json).expect("parse");
        let notes = adapter.import_notes(&config);
        assert!(notes
            .unsupported
            .iter()
            .any(|n| n.contains("anthropic/orphan") && n.contains("cannot become")));
    }

    #[test]
    fn empty_config_yields_no_providers() {
        let adapter = ClaudeAdapter;
        let config = adapter
            .parse_config(r#"{"additionalModels":[]}"#)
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
            std::env::temp_dir().join(format!("umr-claude-detect-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn detect_in_fixture_finds_installation() {
        let dir = detect_fixture("found");
        std::fs::create_dir_all(dir.join(".claude")).expect("config dir");
        let config_path = dir.join(".claude/settings.json");
        std::fs::write(
            &config_path,
            r#"{"env":{"ANTHROPIC_API_KEY":"sk-fixture"},"additionalModels":[{"id":"anthropic/claude-3-5-sonnet"}]}"#,
        )
        .expect("write fixture");

        let installations = detect_claude_in(&dir).expect("fixture detected");
        assert_eq!(installations.len(), 1);
        let installation = &installations[0];
        assert_eq!(installation.id, "claude");
        assert_eq!(installation.display_name, "Claude");
        assert_eq!(installation.config_paths.len(), 1);
        assert!(installation.config_paths[0].ends_with(".claude/settings.json"));
        assert!(installation
            .env_vars
            .contains(&"ANTHROPIC_API_KEY".to_string()));
        // `_in(base)` never consults $HOME: the reported path lives under base.
        assert!(installation.config_paths[0].starts_with(&dir.to_string_lossy().to_string()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_missing_returns_not_installed() {
        let dir = detect_fixture("missing");
        assert!(matches!(
            detect_claude_in(&dir),
            Err(AdapterError::NotInstalled)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_in_ignores_directory_with_config_name() {
        let dir = detect_fixture("dir");
        std::fs::create_dir_all(dir.join(".claude/settings.json")).expect("dir");
        assert!(matches!(
            detect_claude_in(&dir),
            Err(AdapterError::NotInstalled)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_in_skips_malformed_config() {
        let dir = detect_fixture("malformed");
        std::fs::create_dir_all(dir.join(".claude")).expect("config dir");
        std::fs::write(dir.join(".claude/settings.json"), "not json").expect("write");
        assert!(matches!(
            detect_claude_in(&dir),
            Err(AdapterError::NotInstalled)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
