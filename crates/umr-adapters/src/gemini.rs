//! Read-only Gemini coding-agent import adapter (Milestone 8, increment 3).
//!
//! This module implements the *import* half of the [Gemini] coding agent
//! (Google's CLI). It never writes to disk: it parses the agent's
//! `~/.gemini/config.json` (plain JSON) into the shared agent-agnostic view and
//! exposes an [`ImportAdapter`] so UMR can propose what to import into the
//! registry.
//!
//! The public surface is deliberately small:
//!
//! * [`parse_gemini_config`] — pure JSON parsing.
//! * [`GeminiAdapter`] — the [`ImportAdapter`] implementation.
//!
//! [Gemini]: https://ai.google.dev/gemini-api/docs/sdks
//!
//! Credential handling is **value-blind** (spec §13): an `env.GEMINI_API_KEY`
//! entry contributes its *variable name* (`EnvVarName("GEMINI_API_KEY")`),
//! never the literal value. An inline `apiKey` is a literal credential (its value
//! is observed for the purpose of a credential-status *presence* check only).
//! `env.GEMINI_BASE_URL` contributes the base URL *value* (that is not a secret).

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{AdapterError, AdapterResult};
use crate::import_adapter::{default_import_notes, import_providers_from_agents, ImportAdapter};
use crate::types::{
    AgentInstallation, AgentKind, AgentProvider, ConfigFormat, CredentialExpression, ImportNotes,
    ImportableProvider, ParsedAgentConfig, ProposedOwnership,
};

/// Parsed `~/.gemini/config.json`.
///
/// `env` is keyed by variable name (the API key lives at `GEMINI_API_KEY`, the
/// base URL at `GEMINI_BASE_URL`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GeminiSettings {
    #[serde(default)]
    env: HashMap<String, String>,
    /// Optional inline literal API key (`apiKey`).
    #[serde(default, alias = "apiKey")]
    api_key: Option<String>,
    /// Single model declaration (`chatModel`).
    #[serde(default, alias = "chatModel")]
    chat_model: Option<String>,
}

/// Parse raw Gemini settings JSON into a [`GeminiSettings`].
///
/// Plain JSON only (Gemini's `config.json` is not JSONC); a parse failure
/// returns [`AdapterError::Parse`].
pub fn parse_gemini_config(content: &str) -> AdapterResult<GeminiSettings> {
    serde_json::from_str(content).map_err(|e| AdapterError::Parse(e.to_string()))
}

/// Candidate Gemini config file name, relative to a base directory.
const CONFIG_FILENAME: &str = ".gemini/config.json";

/// Environment variables that commonly carry Gemini-related credentials.
const KNOWN_ENV_VARS: [&str; 1] = ["GEMINI_API_KEY"];

/// Detect Gemini installations on the current machine (uses `$HOME`).
///
/// Reads `{HOME}/.gemini/config.json` read-only. Returns a single
/// [`AgentInstallation`] if the config file parses, or
/// [`AdapterError::NotInstalled`] otherwise.
pub fn detect_gemini() -> AdapterResult<Vec<AgentInstallation>> {
    let home = std::env::var("HOME").map_err(|_| AdapterError::NotInstalled)?;
    detect_gemini_in(&PathBuf::from(home))
}

/// Read-only Gemini detection against an explicit base directory.
///
/// The single candidate path is `{base}/.gemini/config.json`. It must be a
/// regular file (directories are skipped); a candidate that exists but fails
/// to parse is skipped. Returns `Err(NotInstalled)` when no installation is
/// found.
pub fn detect_gemini_in(base: &Path) -> AdapterResult<Vec<AgentInstallation>> {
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
    if parse_gemini_config(&content).is_err() {
        return Err(AdapterError::NotInstalled);
    }
    Ok(vec![AgentInstallation {
        id: "gemini".to_string(),
        display_name: AgentKind::Gemini.display_name().to_string(),
        config_paths: vec![crate::config_display_path(&candidate)],
        env_vars: KNOWN_ENV_VARS.iter().map(|s| (*s).to_string()).collect(),
    }])
}

/// Classify Gemini's credential.
///
/// Priority: an explicit non-empty inline `apiKey` is a literal credential,
/// otherwise `env.GEMINI_API_KEY` contributes its variable name (value-blind),
/// otherwise there is no credential.
fn gemini_credential(settings: &GeminiSettings) -> CredentialExpression {
    if let Some(key) = settings.api_key.as_deref().filter(|k| !k.is_empty()) {
        CredentialExpression::Literal(key.to_string())
    } else if settings.env.contains_key("GEMINI_API_KEY") {
        CredentialExpression::EnvVarName("GEMINI_API_KEY".to_string())
    } else {
        CredentialExpression::None
    }
}

/// Translate a parsed [`GeminiSettings`] into the shared [`ParsedAgentConfig`].
///
/// The single `chatModel` entry becomes one provider. Credential comes from the
/// inline `apiKey` (literal) or `env.GEMINI_API_KEY` (env var name, value-blind).
/// Base URL comes from `env.GEMINI_BASE_URL` when present.
fn gemini_to_agent_config(settings: GeminiSettings) -> ParsedAgentConfig {
    let credential = gemini_credential(&settings);
    let base_url = settings.env.get("GEMINI_BASE_URL").cloned();

    let providers = match settings.chat_model {
        Some(id) => vec![AgentProvider {
            id: id.clone(),
            display_name: id.clone(),
            base_url,
            credential,
            models: vec![id],
        }],
        None => Vec::new(),
    };

    let mut env_vars: Vec<String> = settings.env.keys().cloned().collect();
    env_vars.sort();

    ParsedAgentConfig {
        agent: AgentKind::Gemini,
        config_path: String::new(),
        format: ConfigFormat::Json,
        providers,
        env_vars,
    }
}

/// The [`Gemini`] import adapter (Milestone 8, increment 3).
///
/// [Gemini]: https://ai.google.dev/gemini-api/docs/sdks
pub struct GeminiAdapter;

impl ImportAdapter for GeminiAdapter {
    fn agent(&self) -> AgentKind {
        AgentKind::Gemini
    }

    fn parse_config(&self, contents: &str) -> AdapterResult<ParsedAgentConfig> {
        let settings = parse_gemini_config(contents)?;
        Ok(gemini_to_agent_config(settings))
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
            id: "gemini".to_string(),
            display_name: "Gemini".to_string(),
            config_paths: vec![".gemini/config.json".to_string()],
            env_vars: vec!["GEMINI_API_KEY".to_string()],
        }
    }

    fn provider_ids(proposal: &crate::types::ImportProposal) -> Vec<String> {
        proposal.providers.iter().map(|p| p.id.clone()).collect()
    }

    #[test]
    fn parses_chat_model_and_env() {
        let json = r#"{
            "env": {
                "GEMINI_API_KEY": "sk-gemini-SECRET",
                "GEMINI_BASE_URL": "https://gemini.example.com"
            },
            "chatModel": "gemini-1.5-pro"
        }"#;
        let adapter = GeminiAdapter;
        let config = adapter.parse_config(json).expect("parse");

        assert_eq!(config.agent, AgentKind::Gemini);
        assert_eq!(config.format, ConfigFormat::Json);
        assert_eq!(config.providers.len(), 1);

        let provider = &config.providers[0];
        assert_eq!(provider.id, "gemini-1.5-pro");
        assert_eq!(
            provider.base_url.as_deref(),
            Some("https://gemini.example.com")
        );
        assert_eq!(provider.models, vec!["gemini-1.5-pro".to_string()]);
    }

    #[test]
    fn credential_is_env_var_name_not_literal_value() {
        // Value-blind: the secret *value* is never observed — only the variable
        // name. See spec §13.
        let json = r#"{"env":{"GEMINI_API_KEY":"sk-gemini-SECRET"},"chatModel":"gemini/x"}"#;
        let adapter = GeminiAdapter;
        let config = adapter.parse_config(json).expect("parse");
        assert_eq!(
            config.providers[0].credential,
            CredentialExpression::EnvVarName("GEMINI_API_KEY".to_string())
        );
    }

    #[test]
    fn inline_api_key_is_a_literal_credential() {
        // An explicit inline apiKey is a literal credential (present, needs
        // confirmation) rather than an environment reference.
        let json = r#"{"apiKey":"sk-gemini-inline","chatModel":"gemini/x"}"#;
        let adapter = GeminiAdapter;
        let config = adapter.parse_config(json).expect("parse");
        assert_eq!(
            config.providers[0].credential,
            CredentialExpression::Literal("sk-gemini-inline".to_string())
        );
    }

    #[test]
    fn import_providers_and_plan_match() {
        let json = r#"{"env":{"GEMINI_API_KEY":"sk-gemini-x"},"chatModel":"gemini/x"}"#;
        let adapter = GeminiAdapter;
        let config = adapter.parse_config(json).expect("parse");

        let providers = adapter.import_providers(&config);
        assert_eq!(providers.len(), 1);
        let (provider, ownership) = &providers[0];
        assert_eq!(provider.id, "gemini/x");
        assert!(provider.credential_importable);
        assert_eq!(*ownership, ProposedOwnership::UmrManaged);

        let proposal = adapter.plan_import(&installation(), &config);
        assert_eq!(provider_ids(&proposal), vec!["gemini/x".to_string()]);
        assert_eq!(proposal.credentials.len(), 1);
        assert_eq!(
            proposal.credentials[0].status,
            CredentialStatusKind::EnvironmentRef
        );
    }

    #[test]
    fn notes_flag_provider_without_endpoint_or_credential() {
        let json = r#"{"chatModel":"gemini/orphan"}"#;
        let adapter = GeminiAdapter;
        let config = adapter.parse_config(json).expect("parse");
        let notes = adapter.import_notes(&config);
        assert!(notes
            .unsupported
            .iter()
            .any(|n| n.contains("gemini/orphan") && n.contains("cannot become")));
    }

    #[test]
    fn empty_config_yields_no_providers() {
        let adapter = GeminiAdapter;
        let config = adapter.parse_config(r#"{}"#).expect("parse");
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
            std::env::temp_dir().join(format!("umr-gemini-detect-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn detect_in_fixture_finds_installation() {
        let dir = detect_fixture("found");
        std::fs::create_dir_all(dir.join(".gemini")).expect("config dir");
        let config_path = dir.join(".gemini/config.json");
        std::fs::write(
            &config_path,
            r#"{"env":{"GEMINI_API_KEY":"sk-fixture"},"chatModel":"gemini-1.5-pro"}"#,
        )
        .expect("write fixture");

        let installations = detect_gemini_in(&dir).expect("fixture detected");
        assert_eq!(installations.len(), 1);
        let installation = &installations[0];
        assert_eq!(installation.id, "gemini");
        assert_eq!(installation.display_name, "Gemini");
        assert_eq!(installation.config_paths.len(), 1);
        assert!(installation.config_paths[0].ends_with(".gemini/config.json"));
        assert!(installation
            .env_vars
            .contains(&"GEMINI_API_KEY".to_string()));
        // `_in(base)` never consults $HOME: the reported path lives under base.
        assert!(installation.config_paths[0].starts_with(&dir.to_string_lossy().to_string()));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_missing_returns_not_installed() {
        let dir = detect_fixture("missing");
        assert!(matches!(
            detect_gemini_in(&dir),
            Err(AdapterError::NotInstalled)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_in_ignores_directory_with_config_name() {
        let dir = detect_fixture("dir");
        std::fs::create_dir_all(dir.join(".gemini/config.json")).expect("dir");
        assert!(matches!(
            detect_gemini_in(&dir),
            Err(AdapterError::NotInstalled)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detect_in_skips_malformed_config() {
        let dir = detect_fixture("malformed");
        std::fs::create_dir_all(dir.join(".gemini")).expect("config dir");
        std::fs::write(dir.join(".gemini/config.json"), "not json").expect("write");
        assert!(matches!(
            detect_gemini_in(&dir),
            Err(AdapterError::NotInstalled)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
