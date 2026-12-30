//! Pure import-planning for the OpenCode agent (Milestone 4, increment 3).
//!
//! Reads a parsed OpenCode config and proposes what to import into the UMR
//! registry. This is the *reverse* direction of sync (agent → UMR).
//!
//! The module is **pure**: no filesystem access, no Registry read, no trait
//! changes. It only ever sees credential *statuses* and reference *names*, never
//! secret values (spec §13). Reuses the existing `opencode::*` helpers rather
//! than reimplementing their rules.

use std::collections::HashMap;

use crate::error::AdapterResult;
use crate::import_adapter::{
    import_providers_from_agents, opencode_to_agent_providers, ImportAdapter,
};
use crate::opencode::{api_key_status, parse_opencode_config, OpencodeConfig, OpencodeProvider};
use crate::types::{
    AgentInstallation, AgentKind, ConfigFormat, CredentialStatusKind, ImportNotes, ImportProposal,
    ImportableProvider, ParsedAgentConfig, ProposedOwnership,
};

/// Classify one raw credential string into a [`CredentialStatusKind`].
///
/// Reuses the exact rule from [`opencode::api_key_status`]: a non-empty literal
/// is [`CredentialStatusKind::Present`]; a `${VAR}`/`$VAR` reference is
/// [`CredentialStatusKind::EnvironmentRef`]; absence or blank is
/// [`CredentialStatusKind::Missing`]. Pure.
///
/// Rather than reimplementing the rule (and risking drift), it builds a
/// throwaway [`OpencodeProvider`] and reads `api_key_status`'s `.status`.
pub fn classify_credential(raw: Option<&str>) -> CredentialStatusKind {
    let probe = OpencodeProvider {
        id: String::new(),
        display_name: None,
        protocol: None,
        api_base: None,
        api_key: raw.map(|s| s.to_string()),
        ..Default::default()
    };
    api_key_status(&probe).status
}

/// Build the list of [`ImportableProvider`]s (with proposed ownership) for an
/// OpenCode config (see §3.2).
///
/// One entry per declared provider (first occurrence wins on a within-config
/// duplicate). `credential_importable` is `true` when the provider carries a
/// `Present` or `EnvironmentRef` credential (a secret that can migrate);
/// otherwise `false`.
///
/// Each provider is paired with its [`ProposedOwnership`]: [`ProposedOwnership::Unknown`]
/// when it has **no** `api_base` **and** its credential is `Missing` (it cannot
/// become a [`crate::types::Provider`]); otherwise [`ProposedOwnership::UmrManaged`].
///
/// The brief documents this as returning `Vec<ImportableProvider>`, but
/// `ImportableProvider` has no ownership field and `types.rs` is frozen in
/// increment 3, so ownership is returned alongside each provider as a tuple.
pub fn opencode_import_providers(
    config: &OpencodeConfig,
) -> Vec<(ImportableProvider, ProposedOwnership)> {
    // Delegate to the shared adapter helper: the OpenCode [`ImportAdapter`]
    // impl and this free function must never diverge (spec §11).
    OpenCodeAdapter.import_providers(&opencode_to_agent_config(config))
}

/// Detect cross-config duplicates and unsupported fields (see §3.3 / §3.4).
///
/// `configs` is the list of parsed configs belonging to *one* installation
/// (typically length 1, but OpenCode can have `opencode.jsonc` +
/// `opencode/config.json`). Returns the [`ImportNotes`] for the batch.
pub fn opencode_import_notes(configs: &[OpencodeConfig]) -> ImportNotes {
    let mut notes = ImportNotes::default();

    // Map each provider id to the config indices that declare it.
    let mut defined_in: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, config) in configs.iter().enumerate() {
        for p in &config.providers {
            defined_in.entry(p.id.clone()).or_default().push(idx);
        }
    }

    // An id declared in more than one config is a cross-config conflict.
    for (id, indices) in &defined_in {
        if indices.len() > 1 {
            notes.conflicts.push(format!(
                "provider '{id}' is defined in both config #{} and config #{}",
                indices.first().copied().unwrap_or(0),
                indices.last().copied().unwrap_or(0),
            ));
        }
    }

    // Within a single config: flag duplicate ids and providers that cannot
    // become a Provider (no endpoint + no credential). Route through the
    // shared AgentProvider view so built-in provider defaults (e.g. OpenRouter)
    // are applied exactly as the adapter path does.
    for config in configs {
        let mut agents = opencode_to_agent_providers(&config.providers);
        crate::import_adapter::fill_known_provider_defaults(&mut agents);
        let within = crate::import_adapter::default_import_notes(&agents);
        notes.unsupported.extend(within.unsupported);
    }

    // Deterministic ordering keeps `plan_opencode_import` stable.
    notes.conflicts.sort();
    notes.unsupported.sort();
    notes
}

/// Plan an OpenCode import: the full [`ImportProposal`] for one installation.
///
/// This is the synchronous core `AgentAdapter::import_config` will call. Pure.
pub fn plan_opencode_import(
    config: &OpencodeConfig,
    installation: &AgentInstallation,
) -> ImportProposal {
    let parsed = opencode_to_agent_config(config);
    let providers = crate::import_adapter::import_providers_from_agents(&parsed.providers);
    let credentials = crate::import_adapter::credential_statuses(&parsed);
    let notes = crate::import_adapter::default_import_notes(&parsed.providers);

    ImportProposal {
        installation: installation.clone(),
        providers: providers.into_iter().map(|(p, _)| p).collect(),
        credentials,
        notes,
    }
}

/// Convenience wrapper: plan an import from raw OpenCode config text.
///
/// Parses the (JSONC-aware) text via [`crate::opencode::parse_opencode_config`]
/// and plans the import. No filesystem access — parsing is pure.
pub fn plan_import(
    config_text: &str,
    installation: &AgentInstallation,
) -> AdapterResult<ImportProposal> {
    let config = parse_opencode_config(config_text)?;
    Ok(plan_opencode_import(&config, installation))
}

/// Translate a parsed OpenCode config into the shared [`ParsedAgentConfig`]
/// view, so both [`opencode_import_providers`] and the [`OpenCodeAdapter`] share
/// one extraction path.
fn opencode_to_agent_config(config: &OpencodeConfig) -> ParsedAgentConfig {
    let mut providers = opencode_to_agent_providers(&config.providers);
    crate::import_adapter::fill_known_provider_defaults(&mut providers);
    let referenced_models = config.opencode_go_referenced_models();
    let has_opencode_go_entry = config
        .providers
        .iter()
        .any(|p| p.id == crate::opencode_go::OPENCODE_GO_PROVIDER_ID);
    crate::opencode_go::merge_opencode_go_agent_provider(
        &mut providers,
        &referenced_models,
        has_opencode_go_entry,
    );
    ParsedAgentConfig {
        agent: AgentKind::OpenCode,
        config_path: String::new(),
        format: ConfigFormat::Jsonc,
        providers,
        env_vars: Vec::new(),
    }
}

/// The OpenCode [`ImportAdapter`] — the reference implementation the
/// generalisation is built around (spec §11.4). Parses JSONC-aware OpenCode
/// config and extracts its providers/credentials into the shared
/// [`ParsedAgentConfig`].
pub struct OpenCodeAdapter;

impl ImportAdapter for OpenCodeAdapter {
    fn agent(&self) -> AgentKind {
        AgentKind::OpenCode
    }

    fn parse_config(&self, contents: &str) -> AdapterResult<ParsedAgentConfig> {
        let config = parse_opencode_config(contents)?;
        Ok(opencode_to_agent_config(&config))
    }

    fn import_providers(
        &self,
        config: &ParsedAgentConfig,
    ) -> Vec<(ImportableProvider, ProposedOwnership)> {
        import_providers_from_agents(&config.providers)
    }

    fn import_notes(&self, config: &ParsedAgentConfig) -> ImportNotes {
        // Within-config: duplicate ids and providers that cannot become a
        // `Provider` (no endpoint and no migratable credential). Shared by every
        // adapter's `import_notes` (see `import_adapter::default_import_notes`).
        crate::import_adapter::default_import_notes(&config.providers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal, reusable installation for planning.
    fn installation() -> AgentInstallation {
        AgentInstallation {
            id: "opencode".to_string(),
            display_name: "OpenCode".to_string(),
            config_paths: vec![".config/opencode.jsonc".to_string()],
            env_vars: vec!["OPENROUTER_API_KEY".to_string()],
        }
    }

    /// Parse a providers-only JSON snippet into an `OpencodeConfig`.
    fn config_from(json: &str) -> OpencodeConfig {
        parse_opencode_config(json).expect("providers snippet should parse")
    }

    /// The provider ids an import proposal would carry.
    fn provider_ids(proposal: &ImportProposal) -> Vec<String> {
        proposal.providers.iter().map(|p| p.id.clone()).collect()
    }

    #[test]
    fn classify_present_literal() {
        assert_eq!(
            classify_credential(Some("sk-live")),
            CredentialStatusKind::Present
        );
    }

    #[test]
    fn classify_environment_ref_and_missing() {
        assert_eq!(
            classify_credential(Some("${OPENROUTER_API_KEY}")),
            CredentialStatusKind::EnvironmentRef
        );
        assert_eq!(
            classify_credential(Some("$OPENROUTER_API_KEY")),
            CredentialStatusKind::EnvironmentRef
        );
        // Missing (None) and blank both classify as Missing.
        assert_eq!(classify_credential(None), CredentialStatusKind::Missing);
        assert_eq!(
            classify_credential(Some("   ")),
            CredentialStatusKind::Missing
        );
    }

    #[test]
    fn single_provider_importable_with_literal() {
        let config = config_from(r#"{"providers":[{"id":"openrouter","api_key":"sk-live"}]}"#);
        let providers = opencode_import_providers(&config);

        assert_eq!(providers.len(), 1);
        let (provider, ownership) = &providers[0];
        assert!(provider.credential_importable);
        assert_eq!(*ownership, ProposedOwnership::UmrManaged);
    }

    #[test]
    fn environment_ref_is_importable() {
        let config =
            config_from(r#"{"providers":[{"id":"openrouter","api_key":"${OPENROUTER_API_KEY}"}]}"#);
        let proposal = plan_opencode_import(&config, &installation());
        let providers = opencode_import_providers(&config);

        let (provider, ownership) = &providers[0];
        assert!(provider.credential_importable);
        assert_eq!(*ownership, ProposedOwnership::UmrManaged);

        // Its credential status is an EnvironmentRef.
        let cred = proposal
            .credentials
            .iter()
            .find(|c| c.provider == "openrouter")
            .expect("credential present");
        assert_eq!(cred.status, CredentialStatusKind::EnvironmentRef);
    }

    #[test]
    fn no_endpoint_no_credential_is_unknown() {
        let config = config_from(r#"{"providers":[{"id":"localonly"}]}"#);
        let providers = opencode_import_providers(&config);
        let proposal = plan_opencode_import(&config, &installation());

        let (provider, ownership) = &providers[0];
        assert_eq!(provider.id, "localonly");
        assert_eq!(*ownership, ProposedOwnership::Unknown);
        assert!(proposal
            .notes
            .unsupported
            .iter()
            .any(|n| n.contains("localonly")));
    }

    #[test]
    fn openrouter_builtin_defaults_make_it_importable() {
        let config = config_from(
            r#"{"providers":{"openrouter":{"models":{"z-ai/glm-5.3-flash:floor":{"name":"GLM 5.3 Flash"}}}}}"#,
        );
        let parsed = opencode_to_agent_config(&config);
        let provider = parsed
            .providers
            .iter()
            .find(|p| p.id == "openrouter")
            .expect("openrouter present");
        assert_eq!(
            provider.base_url.as_deref(),
            Some("https://openrouter.ai/api/v1")
        );
        assert_eq!(
            provider.credential,
            crate::types::CredentialExpression::EnvRef("OPENROUTER_API_KEY".to_string())
        );

        let providers = opencode_import_providers(&config);
        let (p, ownership) = providers
            .iter()
            .find(|(p, _)| p.id == "openrouter")
            .expect("openrouter importable");
        assert!(p.credential_importable);
        assert_eq!(*ownership, ProposedOwnership::UmrManaged);

        let proposal = plan_opencode_import(&config, &installation());
        let cred = proposal
            .credentials
            .iter()
            .find(|c| c.provider == "openrouter")
            .expect("credential status present");
        assert_eq!(cred.status, CredentialStatusKind::EnvironmentRef);
        assert!(
            proposal.notes.unsupported.is_empty(),
            "openrouter must not be flagged unsupported: {:?}",
            proposal.notes.unsupported
        );
    }

    #[test]
    fn provider_ids_carried_through() {
        let config = config_from(
            r#"{
            "providers":[
                {"id":"openrouter","api_key":"sk-router"},
                {"id":"anthropic","api_key":"${ANTHROPIC_API_KEY}"}
            ]
        }"#,
        );
        let proposal = plan_opencode_import(&config, &installation());
        assert_eq!(
            provider_ids(&proposal),
            vec!["openrouter".to_string(), "anthropic".to_string()]
        );
    }

    #[test]
    fn duplicate_across_configs_conflicts() {
        let config_a = config_from(r#"{"providers":[{"id":"openrouter","api_key":"sk-a"}]}"#);
        let config_b = config_from(r#"{"providers":[{"id":"openrouter","api_key":"sk-b"}]}"#);

        let notes = opencode_import_notes(&[config_a.clone(), config_b]);
        assert_eq!(notes.conflicts.len(), 1);
        assert!(notes.conflicts[0].contains("openrouter"));

        // Planning from one config still lists it once.
        let proposal = plan_opencode_import(&config_a, &installation());
        assert_eq!(provider_ids(&proposal), vec!["openrouter".to_string()]);
    }

    #[test]
    fn duplicate_within_one_config_unsupported() {
        let config = config_from(
            r#"{"providers":[
            {"id":"openrouter","api_key":"sk-a"},
            {"id":"openrouter","api_key":"sk-b"}
        ]}"#,
        );
        let proposal = plan_opencode_import(&config, &installation());

        assert!(proposal
            .notes
            .unsupported
            .iter()
            .any(|n| n.contains("duplicate") && n.contains("openrouter")));
        // Import picks one.
        assert_eq!(provider_ids(&proposal), vec!["openrouter".to_string()]);
    }

    #[test]
    fn credentials_are_redacted_statuses() {
        let config = config_from(r#"{"providers":[{"id":"openrouter","api_key":"sk-live-123"}]}"#);
        let proposal = plan_opencode_import(&config, &installation());

        let cred = proposal
            .credentials
            .iter()
            .find(|c| c.provider == "openrouter")
            .expect("credential present");
        // Only the status is stored, never the value.
        assert_eq!(cred.status, classify_credential(Some("sk-live-123")));
        assert_eq!(cred.label, "openrouter");
    }

    #[test]
    fn installation_is_propagated() {
        let config = config_from(r#"{"providers":[{"id":"openrouter","api_key":"sk-live"}]}"#);
        let installation = installation();
        let proposal = plan_opencode_import(&config, &installation);
        assert_eq!(proposal.installation, installation);
    }

    #[test]
    fn plan_opencode_import_is_deterministic() {
        let config = config_from(
            r#"{"providers":[
            {"id":"openrouter","api_key":"sk-router"},
            {"id":"localonly"}
        ]}"#,
        );
        let a = plan_opencode_import(&config, &installation());
        let b = plan_opencode_import(&config, &installation());
        assert_eq!(a, b);
    }

    #[test]
    fn empty_config_yields_empty_proposal() {
        let config = config_from("{}");
        let proposal = plan_opencode_import(&config, &installation());
        assert!(proposal.providers.is_empty());
        assert!(proposal.credentials.is_empty());
        assert!(proposal.notes.conflicts.is_empty());
        assert!(proposal.notes.unsupported.is_empty());
    }

    #[test]
    fn plan_import_parses_text() {
        let installation = installation();
        let proposal = plan_import(
            r#"{"providers":[{"id":"openrouter","api_key":"sk-live"}]}"#,
            &installation,
        )
        .expect("plan_import should succeed");
        assert_eq!(provider_ids(&proposal), vec!["openrouter".to_string()]);
    }

    #[test]
    fn opencode_adapter_trait_path_matches_free_functions() {
        let inst = installation();
        let adapter = OpenCodeAdapter;
        let json = r#"{"providers":[
            {"id":"openrouter","api_key":"sk-live","api_base":"https://openrouter.ai/api/v1"},
            {"id":"empty"}
        ]}"#;
        let config = adapter.parse_config(json).expect("parse");
        assert_eq!(config.agent, AgentKind::OpenCode);

        // import_providers mirrors opencode_import_providers.
        let trait_providers = adapter.import_providers(&config);
        let fn_providers = opencode_import_providers(&config_from(json));
        assert_eq!(trait_providers, fn_providers);

        // plan_import via the trait equals plan_opencode_import.
        let proposal = adapter.plan_import(&inst, &config);
        let expected = plan_opencode_import(&config_from(json), &inst);
        assert_eq!(provider_ids(&proposal), provider_ids(&expected));

        // endpoint + literal key -> importable, UmrManaged; neither -> Unknown.
        let openrouter = trait_providers
            .iter()
            .find(|(p, _)| p.id == "openrouter")
            .expect("openrouter present");
        assert!(openrouter.0.credential_importable);
        assert_eq!(openrouter.1, ProposedOwnership::UmrManaged);
        let empty = trait_providers
            .iter()
            .find(|(p, _)| p.id == "empty")
            .expect("empty present");
        assert!(!empty.0.credential_importable);
        assert_eq!(empty.1, ProposedOwnership::Unknown);

        // import_notes flags the endpoint-less, credential-less provider.
        let notes = adapter.import_notes(&config);
        assert!(notes
            .unsupported
            .iter()
            .any(|n| n.contains("empty") && n.contains("cannot become")));
    }
}
