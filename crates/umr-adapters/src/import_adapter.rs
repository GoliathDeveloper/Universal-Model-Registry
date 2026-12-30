//! Generalised import-adaptation across coding agents (Milestone 8).
//!
//! The [`ImportAdapter`] trait unifies the *import* direction (agent → UMR
//! registry). OpenCode's existing free functions (`import::opencode_import_providers`,
//! `import::plan_opencode_import`) are specialisations of this trait; Aider,
//! Codex, Claude and Gemini land as further [`ImportAdapter`] impls
//! (see `Markdowns/design/09-more-agents.md`).
//!
//! The generalisation is clean because every adapter produces the same
//! agent-agnostic [`ParsedAgentConfig`], and the only per-agent differences are
//! **provider extraction** (`import_providers`) and **notes** (`import_notes`).
//! Everything downstream — the uniform [`plan_import`], credential classification
//! (`classify_credential_expr`), and the [`ImportProposal`] shape — is identical
//! for all six agents.
//!
//! The module is **pure**: `parse_config` only ever reads the config *string*,
//! never touches the filesystem, and the credential classification never sees a
//! secret value (spec §13) — only a [`CredentialExpression`] location.

use crate::error::AdapterResult;
use crate::types::{
    AgentInstallation, AgentProvider, CredentialExpression, CredentialStatus, CredentialStatusKind,
    ImportNotes, ImportProposal, ImportableProvider, ParsedAgentConfig, ProposedOwnership,
};

/// Import-focused adapter interface (spec §11.3, §11).
///
/// Every concrete agent adapter implements this. The OpenCode-specific
/// `opencode_import_providers` / `plan_opencode_import` become
/// `import_providers` / `plan_import`; the *shape* of every result is identical
/// across agents, which is what generalises.
pub trait ImportAdapter {
    /// The agent this adapter serves.
    fn agent(&self) -> crate::types::AgentKind;

    /// Parse raw config bytes into the agent-agnostic [`ParsedAgentConfig`].
    /// Pure: no filesystem, no env reads — only the string content.
    fn parse_config(&self, contents: &str) -> AdapterResult<ParsedAgentConfig>;

    /// Extract importable providers + proposed ownership. Returns the same
    /// `Vec<(ImportableProvider, ProposedOwnership)>` shape for every agent.
    fn import_providers(
        &self,
        config: &ParsedAgentConfig,
    ) -> Vec<(ImportableProvider, ProposedOwnership)>;

    /// Collect conflicts / unsupported fields into [`ImportNotes`] (same shape as
    /// `opencode_import_notes`).
    fn import_notes(&self, config: &ParsedAgentConfig) -> ImportNotes;

    /// Build a full [`ImportProposal`] for an installation. The body is uniform
    /// across agents (see [`plan_import`]).
    fn plan_import(
        &self,
        installation: &AgentInstallation,
        config: &ParsedAgentConfig,
    ) -> ImportProposal
    where
        Self: Sized,
    {
        plan_import(self, installation, config)
    }
}

/// Uniform `plan_import` body — byte-identical for all six agents. Only
/// `import_providers` / `import_notes` differ per agent (they encode the
/// per-agent provider extraction); this stitches their results into an
/// [`ImportProposal`].
fn plan_import(
    adapter: &dyn ImportAdapter,
    installation: &AgentInstallation,
    config: &ParsedAgentConfig,
) -> ImportProposal {
    let providers = adapter.import_providers(config);
    let credentials = credential_statuses(config);
    let notes = adapter.import_notes(config);
    ImportProposal {
        installation: installation.clone(),
        providers: providers.into_iter().map(|(p, _)| p).collect(),
        credentials,
        notes,
    }
}

/// Map each [`AgentProvider.credential`] into a redacted [`CredentialStatus`],
/// reusing the shared shape. The credential *value* is never observed — only its
/// [`CredentialExpression`] location (spec §13).
pub fn credential_statuses(config: &ParsedAgentConfig) -> Vec<CredentialStatus> {
    config
        .providers
        .iter()
        .map(|p| CredentialStatus {
            provider: p.id.clone(),
            label: p.display_name.clone(),
            status: classify_credential_expr(&p.credential),
        })
        .collect()
}

/// Classify a [`CredentialExpression`] into a [`CredentialStatusKind`].
///
/// Reuses the exact rule from [`crate::opencode::api_key_status`]: an embedded
/// `${VAR}` / `$VAR` or a bare env var name is [`CredentialStatusKind::EnvironmentRef`],
/// a non-empty literal is [`CredentialStatusKind::Present`], absence or a blank
/// literal is [`CredentialStatusKind::Missing`]. Pure.
pub fn classify_credential_expr(expr: &CredentialExpression) -> CredentialStatusKind {
    match expr {
        CredentialExpression::None => CredentialStatusKind::Missing,
        CredentialExpression::Literal(s) => {
            if s.trim().is_empty() {
                CredentialStatusKind::Missing
            } else {
                CredentialStatusKind::Present
            }
        }
        CredentialExpression::EnvVarName(_) => CredentialStatusKind::EnvironmentRef,
        CredentialExpression::EnvRef(_) => CredentialStatusKind::EnvironmentRef,
    }
}

/// `true` when a [`CredentialExpression`] carries a secret that can migrate
/// (a present literal or an environment reference).
pub fn credential_is_importable(expr: &CredentialExpression) -> bool {
    matches!(
        classify_credential_expr(expr),
        CredentialStatusKind::Present | CredentialStatusKind::EnvironmentRef
    )
}

/// The [`ProposedOwnership`] for a provider derived from its endpoint +
/// credential: [`ProposedOwnership::Unknown`] when it has **no** endpoint and no
/// migratable credential (it cannot become a `Provider`); otherwise
/// [`ProposedOwnership::UmrManaged`].
pub fn proposed_ownership(provider: &AgentProvider) -> ProposedOwnership {
    let has_endpoint = provider
        .base_url
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    if !has_endpoint && !credential_is_importable(&provider.credential) {
        ProposedOwnership::Unknown
    } else {
        ProposedOwnership::UmrManaged
    }
}

/// Parse raw config text with a concrete adapter (convenience wrapper around
/// [`ImportAdapter::parse_config`] + [`plan_import`]). Pure.
pub fn plan_import_from_text(
    adapter: &dyn ImportAdapter,
    config_text: &str,
    installation: &AgentInstallation,
) -> AdapterResult<ImportProposal> {
    let config = adapter.parse_config(config_text)?;
    Ok(plan_import(adapter, installation, &config))
}

/// Parse raw config text, augmenting Pi configs with the `opencode-go`
/// provider when the caller detected the OpenCode console extension/setup.
/// Other agents ignore the flag. Pure.
pub fn parse_config_with_opencode_go(
    adapter: &dyn ImportAdapter,
    config_text: &str,
    opencode_go_detected: bool,
) -> AdapterResult<crate::types::ParsedAgentConfig> {
    if adapter.agent() == crate::types::AgentKind::Pi {
        crate::pi::parse_pi_with_opencode_go(config_text, opencode_go_detected)
    } else {
        adapter.parse_config(config_text)
    }
}

/// Plan an import from raw text, with the optional OpenCode Go detection flag
/// applied to Pi configs. Pure.
pub fn plan_import_from_text_with_opencode_go(
    adapter: &dyn ImportAdapter,
    config_text: &str,
    installation: &AgentInstallation,
    opencode_go_detected: bool,
) -> AdapterResult<ImportProposal> {
    let config = parse_config_with_opencode_go(adapter, config_text, opencode_go_detected)?;
    Ok(plan_import(adapter, installation, &config))
}

/// Map a parsed config to the agents it declares — the one place OpenCode's
/// `OpencodeProvider` view is translated into the shared [`AgentProvider`] view
/// (so `opencode_import_providers` and the [`ImportAdapter`] share one code path).
pub(crate) fn opencode_to_agent_providers(
    providers: &[crate::opencode::OpencodeProvider],
) -> Vec<AgentProvider> {
    providers
        .iter()
        .map(|p| AgentProvider {
            id: p.id.clone(),
            display_name: p.display_name.clone().unwrap_or_else(|| p.id.clone()),
            base_url: p.api_base.clone(),
            credential: opencode_credential_to_expression(p.api_key.as_deref()),
            models: p
                .models
                .iter()
                .map(|m| {
                    m.model_id
                        .clone()
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| m.id.clone())
                })
                .collect(),
        })
        .collect()
}

/// Built-in endpoint + environment credential for provider ids the agents
/// resolve internally when the user's config omits them.
///
/// OpenCode and Pi both ship a built-in `openrouter` provider
/// (`https://openrouter.ai/api/v1`, key read from `OPENROUTER_API_KEY`), so a
/// config entry that only lists models is still fully importable once these
/// defaults are applied.
fn known_provider_default(id: &str) -> Option<(&'static str, &'static str)> {
    match id {
        "openrouter" => Some(("https://openrouter.ai/api/v1", "OPENROUTER_API_KEY")),
        _ => None,
    }
}

/// Fill missing endpoint / credential for provider ids that resolve from the
/// agent's built-in provider table (currently OpenRouter). Values present in
/// the config always win; blank values count as missing.
///
/// Call this once on the converted [`AgentProvider`] list so the provider
/// becomes importable (not flagged as "no endpoint and no credential").
pub(crate) fn fill_known_provider_defaults(providers: &mut [AgentProvider]) {
    for p in providers {
        let Some((base_url, env_var)) = known_provider_default(&p.id) else {
            continue;
        };
        let has_endpoint = p.base_url.as_deref().is_some_and(|s| !s.trim().is_empty());
        if !has_endpoint {
            p.base_url = Some(base_url.to_string());
        }
        let has_credential = match &p.credential {
            CredentialExpression::None => false,
            CredentialExpression::Literal(s) => !s.trim().is_empty(),
            CredentialExpression::EnvRef(s) | CredentialExpression::EnvVarName(s) => {
                !s.trim().is_empty()
            }
        };
        if !has_credential {
            p.credential = CredentialExpression::EnvRef(env_var.to_string());
        }
    }
}

/// Translate an OpenCode `api_key` into a [`CredentialExpression`].
pub(crate) fn opencode_credential_to_expression(raw: Option<&str>) -> CredentialExpression {
    match raw {
        Some(s) if s.starts_with("${") && s.ends_with('}') => {
            CredentialExpression::EnvRef(s[2..s.len() - 1].to_string())
        }
        Some(s) if s.starts_with('$') => {
            let rest = &s[1..];
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            CredentialExpression::EnvRef(rest[..end].to_string())
        }
        Some(s) => CredentialExpression::Literal(s.to_string()),
        None => CredentialExpression::None,
    }
}

/// Shared within-config `import_notes`: flag duplicate provider ids and
/// providers that cannot become a [`crate::types::Provider`] (no endpoint and no
/// migratable credential). Used by every adapter's `import_notes` so the notes
/// shape stays identical across agents.
pub(crate) fn default_import_notes(providers: &[AgentProvider]) -> ImportNotes {
    let mut notes = ImportNotes::default();
    let mut seen = std::collections::HashSet::new();
    for p in providers {
        if !seen.insert(p.id.clone()) {
            notes.unsupported.push(format!(
                "duplicate provider '{}' in one config; importing first occurrence",
                p.id
            ));
            continue;
        }
        let has_endpoint = p.base_url.as_deref().is_some_and(|s| !s.trim().is_empty());
        if !has_endpoint && !credential_is_importable(&p.credential) {
            notes.unsupported.push(format!(
                "provider '{}' cannot become a Provider: no endpoint and no credential",
                p.id
            ));
        }
    }
    notes.unsupported.sort();
    notes
}

/// Shared: build `ImportableProvider`s (+ ownership) from a provider list,
/// keeping the first occurrence of each id within the batch. Used by both the
/// OpenCode free functions and the [`ImportAdapter`] impl so the two never
/// diverge.
pub(crate) fn import_providers_from_agents(
    providers: &[AgentProvider],
) -> Vec<(ImportableProvider, ProposedOwnership)> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for p in providers {
        if !seen.insert(p.id.clone()) {
            continue;
        }
        let ownership = proposed_ownership(p);
        let provider = ImportableProvider {
            id: p.id.clone(),
            display_name: p.display_name.clone(),
            credential_importable: credential_is_importable(&p.credential),
        };
        out.push((provider, ownership));
    }

    out
}
