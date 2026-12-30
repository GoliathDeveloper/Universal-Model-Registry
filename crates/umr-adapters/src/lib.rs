//! Agent adapter system (spec §11).
//!
//! An adapter knows how to detect, inspect, import from and synchronise with a
//! single coding agent (OpenCode, Pi, Aider, …). Adapters declare the settings
//! they can write via [`AdapterCapabilities`]; UMR only writes what an agent
//! actually supports (spec §11.2, §11.5).

pub mod aider;
pub mod capability;
pub mod claude;
pub mod codex;
pub mod defaults;
pub mod drift;
pub mod error;
pub mod gemini;
pub mod import;
pub mod import_adapter;
pub mod opencode;
pub mod opencode_go;
pub mod opencode_sync;
mod permissions;
pub mod pi;
pub mod pi_sync;
pub mod secret_migration;
pub mod sync;
pub mod types;
pub mod usage;

pub use aider::{detect_aider, detect_aider_in, parse_aider_config, AiderAdapter};
pub use capability::{AdapterCapabilities, CapabilityFlag};
pub use claude::{detect_claude, detect_claude_in, parse_claude_config, ClaudeAdapter};
pub use codex::{detect_codex, detect_codex_in, parse_codex_config, CodexAdapter};
pub use defaults::{
    apply_opencode_default_model, apply_pi_default_model, pi_settings_path,
    refresh_opencode_models, refresh_pi_models, set_opencode_default_model,
    set_opencode_provider_discovery, set_opencode_provider_models, set_pi_default_in_settings,
    set_pi_provider_models,
};
pub use error::{AdapterError, AdapterResult};
pub use gemini::{detect_gemini, detect_gemini_in, parse_gemini_config, GeminiAdapter};
pub use import::{
    classify_credential, opencode_import_notes, opencode_import_providers, plan_import,
    plan_opencode_import, OpenCodeAdapter,
};
pub use import_adapter::{
    classify_credential_expr, credential_statuses, parse_config_with_opencode_go,
    plan_import_from_text, plan_import_from_text_with_opencode_go, ImportAdapter,
};
pub use opencode::{
    api_key_status, detect_opencode, detect_opencode_in, opencode_credentials,
    opencode_provider_ids, parse_opencode_config, OpencodeConfig, OpencodeFormat, OpencodeModel,
    OpencodeProvider,
};
pub use opencode_go::{
    apply_opencode_go_registration, detect_opencode_go_in, opencode_go_agent_provider,
    opencode_go_deployment_key, opencode_go_deployments, opencode_go_importable_provider,
    opencode_go_model, opencode_go_model_definition, opencode_go_model_ids, opencode_go_models,
    opencode_go_provider, opencode_go_secret_ref, pi_settings_declares_opencode_go_extension,
    plan_opencode_go_registration, OpencodeGoModel, OpencodeGoRegistrationPlan,
    OPENCODE_GO_ANTHROPIC_BASE_URL, OPENCODE_GO_BASE_URL, OPENCODE_GO_DISPLAY_NAME,
    OPENCODE_GO_ENV_VAR, OPENCODE_GO_GOOGLE_BASE_URL, OPENCODE_GO_MODELS, OPENCODE_GO_PROVIDER_ID,
    OPENCODE_GO_SYSTEMONE_BASE_URL,
};
pub use opencode_sync::{
    apply_opencode_changes, backup_config, read_opencode_config, rollback_opencode, sync_opencode,
    write_opencode_config,
};
pub use pi::PiAdapter;
pub use pi::{
    detect_pi, detect_pi_in, parse_pi_config, parse_pi_with_opencode_go, pi_credentials,
    pi_model_status, pi_provider_ids, plan_pi_import_with_opencode_go, PiConfig, PiFormat, PiModel,
    PiProviderMeta,
};
pub use pi_sync::{
    apply_pi_changes, backup_config as backup_pi_config, plan_pi_changes,
    plan_pi_changes_from_registry, read_pi_config, registry_to_desired_pi_providers, rollback_pi,
    sync_pi, write_pi_config, DesiredPiProvider,
};
pub use secret_migration::{migration_target_ref, plan_secret_migration, SecretMigrationPlan};
pub use sync::{
    plan_opencode_changes, plan_opencode_sync, registry_to_desired_providers, DesiredCredential,
    DesiredProvider,
};
pub use types::{
    AdapterOutcome, AgentInstallation, AgentKind, AgentProvider, AgentSnapshot, Backup, ConfigFile,
    ConfigFormat, CredentialExpression, CredentialStatus, CredentialStatusKind, ImportNotes,
    ImportProposal, ImportableProvider, Ownership, ParsedAgentConfig, ProposedOwnership,
    ProviderSnapshot, SyncChange, SyncChangeKind, SyncPlan, SyncResult,
};
pub use usage::{
    adapter_ids as usage_adapter_ids, all_importers as usage_importers,
    importer_for as usage_importer_for, ParseOutcome as UsageParseOutcome,
    PI_SCHEMA_VERSION as USAGE_PI_SCHEMA_VERSION, SHARED_SCHEMA_VERSION as USAGE_SCHEMA_VERSION,
};

/// Best-effort absolute path for display of a detected config file.
///
/// Never requires the path to exist (temp fixtures may be removed) and only
/// normalizes `.`/`..` segments lexically, mirroring the OpenCode/Pi detectors.
pub(crate) fn config_display_path(path: &std::path::Path) -> String {
    use std::path::{Component, PathBuf};

    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let mut normalized = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(comp);
                }
            }
            Component::CurDir => {}
            other => normalized.push(other),
        }
    }
    normalized.to_string_lossy().into_owned()
}

/// A boxed, sendable future so the trait stays object-safe (spec §11.3).
type BoxFuture<'a, T> = std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>;

/// Detection + import + sync lifecycle for one agent type (spec §11.3).
///
/// Methods return boxed futures so the trait can be used behind `dyn` (a
/// dispatch table of adapters). The exact trait may evolve during
/// implementation; the synchronous parts (`id`, `display_name`, `capabilities`)
/// stay as plain methods.
pub trait AgentAdapter: Send + Sync {
    /// Stable id, e.g. `"opencode"`.
    fn id(&self) -> &'static str;
    /// Human-readable name.
    fn display_name(&self) -> &'static str;
    /// Settings this adapter can read/write.
    fn capabilities(&self) -> AdapterCapabilities;

    /// Detect installed instances of this agent.
    fn detect<'a>(&'a self) -> BoxFuture<'a, Result<Vec<AgentInstallation>, AdapterError>>;

    /// Inspect an installation's configuration read-only.
    fn inspect<'a>(
        &'a self,
        installation: &'a AgentInstallation,
    ) -> BoxFuture<'a, Result<AgentSnapshot, AdapterError>>;

    /// Build an import proposal for an installation.
    fn import_config<'a>(
        &'a self,
        installation: &'a AgentInstallation,
    ) -> BoxFuture<'a, Result<ImportProposal, AdapterError>>;

    /// Plan synchronisation of the registry into the installation.
    fn plan_sync<'a>(
        &'a self,
        installation: &'a AgentInstallation,
        plan: &'a SyncPlan,
    ) -> BoxFuture<'a, Result<SyncResult, AdapterError>>;

    /// Validate an installation is in the expected state.
    fn validate<'a>(
        &'a self,
        installation: &'a AgentInstallation,
    ) -> BoxFuture<'a, Result<AdapterOutcome, AdapterError>>;

    /// Roll back to a previous backup.
    fn rollback<'a>(&'a self, backup: &'a Backup) -> BoxFuture<'a, Result<(), AdapterError>>;
}

/// Construct an import adapter from an id (dispatch table).
///
/// Concrete import adapters are registered here as they are implemented
/// (OpenCode and Pi first, per spec §11.4); M8 adds Aider, Codex, Claude and
/// Gemini. It matches on `AgentKind::try_from_id` so new agents drop in by id
/// first and gain an [`ImportAdapter`] impl as a further increment. Returns
/// `None` for an unrecognised id.
pub fn adapter_for(id: &str) -> Option<Box<dyn ImportAdapter>> {
    match AgentKind::try_from_id(id) {
        Some(AgentKind::OpenCode) => Some(Box::new(OpenCodeAdapter)),
        Some(AgentKind::Pi) => Some(Box::new(PiAdapter)),
        Some(AgentKind::Claude) => Some(Box::new(ClaudeAdapter)),
        Some(AgentKind::Aider) => Some(Box::new(AiderAdapter)),
        Some(AgentKind::Codex) => Some(Box::new(CodexAdapter)),
        Some(AgentKind::Gemini) => Some(Box::new(GeminiAdapter)),
        None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capability_count_matches_enabled_flags() {
        let caps = AdapterCapabilities {
            detect_installation: true,
            inspect_config: true,
            ..AdapterCapabilities::default()
        };
        assert_eq!(caps.enabled_count(), 2);
        assert_eq!(caps.enabled_flags().len(), 2);
    }

    #[test]
    fn adapter_table_unknown_id_is_none() {
        assert!(adapter_for("does-not-exist").is_none());
    }

    #[test]
    fn adapter_for_dispatches_known_implemented_agents() {
        // OpenCode, Pi, Aider, Claude and Gemini have concrete adapters registered.
        assert!(adapter_for("opencode").is_some());
        assert!(adapter_for("pi").is_some());
        assert!(adapter_for("aider").is_some());
        assert!(adapter_for("codex").is_some());
        assert!(adapter_for("claude").is_some());
        assert!(adapter_for("gemini").is_some());
    }

    #[test]
    fn adapter_for_id_matching_is_case_and_whitespace_tolerant() {
        assert!(adapter_for("  OpenCode ").is_some());
        assert!(adapter_for("PI").is_some());
    }

    #[test]
    fn agent_kind_recognises_all_six_by_alias() {
        for (id, name) in [
            ("opencode", "OpenCode"),
            ("pi", "Pi"),
            ("aider", "Aider"),
            ("codex", "Codex"),
            ("claude", "Claude"),
            ("gemini", "Gemini"),
        ] {
            assert_eq!(
                AgentKind::try_from_id(id),
                Some(AgentKind::try_from_id(name).unwrap()),
                "{id} should resolve to {name}"
            );
        }
        assert!(AgentKind::try_from_id("bogus").is_none());
    }
}
