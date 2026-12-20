//! Data types for the adapter detection / import / sync lifecycle.

use serde::{Deserialize, Serialize};

/// A detected instance of an agent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInstallation {
    /// Stable id for this installation (often the agent id).
    pub id: String,
    /// Human-readable name.
    pub display_name: String,
    /// Config file paths inspected for this installation.
    pub config_paths: Vec<String>,
    /// Environment variables that may carry configuration/secrets.
    pub env_vars: Vec<String>,
}

/// A configuration file found while inspecting an installation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigFile {
    /// Absolute path.
    pub path: String,
    /// File format hint (`jsonc`, `json`, `toml`, …).
    pub format: String,
    /// Hash of the current content (for drift detection).
    pub content_hash: String,
}

/// What a credential's status is, for import planning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CredentialStatusKind {
    /// A literal key is present in the config.
    Present,
    /// No credential found.
    Missing,
    /// Referenced via an environment variable.
    EnvironmentRef,
    /// Can be migrated to UMR's central secret store.
    Importable,
}

/// A credential discovered during inspection (never the secret value).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialStatus {
    /// Provider the credential belongs to.
    pub provider: String,
    /// Human label (e.g. `OPENROUTER_API_KEY`).
    pub label: String,
    /// Status.
    pub status: CredentialStatusKind,
}

/// Read-only snapshot of an installation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSnapshot {
    /// The installation inspected.
    pub installation: AgentInstallation,
    /// Config files found.
    pub config_files: Vec<ConfigFile>,
    /// Providers discovered.
    pub providers: Vec<ProviderSnapshot>,
    /// Credential statuses (redacted).
    pub credentials: Vec<CredentialStatus>,
}

/// A provider discovered during inspection (read-only).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderSnapshot {
    /// Provider id in the source config.
    pub id: String,
    /// Human-readable display name.
    pub display_name: String,
    /// Protocol string, if detectable.
    pub protocol: Option<String>,
    /// Base URL, if detectable.
    pub base_url: Option<String>,
    /// Whether a credential was found for this provider.
    pub has_credentials: bool,
}

/// A provider discovered during import planning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportableProvider {
    /// Provider id (in the source config).
    pub id: String,
    /// Display name.
    pub display_name: String,
    /// Whether a credential was found that could be migrated.
    pub credential_importable: bool,
}

/// Conflicts and unsupported fields found while planning an import.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportNotes {
    /// Conflicting definitions of the same provider across configs.
    pub conflicts: Vec<String>,
    /// Fields that cannot be imported (reported, not dropped).
    pub unsupported: Vec<String>,
}

/// What an import would bring in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportProposal {
    /// The installation being imported from.
    pub installation: AgentInstallation,
    /// Providers that can be imported.
    pub providers: Vec<ImportableProvider>,
    /// Credential statuses (redacted).
    pub credentials: Vec<CredentialStatus>,
    /// Extra notes.
    #[serde(default)]
    pub notes: ImportNotes,
}

/// The lifecycle ownership of a config field (spec §11.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ownership {
    /// UMR may update this field.
    UmrManaged,
    /// Never overwrite — owned by the user.
    UserManaged,
    /// Both may own it; conflicts must be resolved.
    Shared,
    /// Uncertain — preserve and request review.
    Unknown,
}

/// A single desired change to an agent's config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncChange {
    /// What kind of change.
    pub kind: SyncChangeKind,
    /// What it targets (provider/model/profile id).
    pub target: String,
    /// Human-readable description.
    pub description: String,
    /// Who owns the field.
    pub ownership: Ownership,
}

/// Type of a sync change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncChangeKind {
    Create,
    Update,
    Delete,
}

/// A plan of changes to apply to an agent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncPlan {
    /// The changes to apply.
    pub changes: Vec<SyncChange>,
    /// Conflicts that must be resolved before applying.
    pub conflicts: Vec<String>,
    /// Warnings (non-blocking).
    pub warnings: Vec<String>,
}

impl SyncPlan {
    /// A plan can be auto-applied only if it has no unresolved conflicts and no
    /// destructive delete-only operations the user hasn't approved.
    pub fn is_autoppliable(&self) -> bool {
        self.conflicts.is_empty()
            && !self
                .changes
                .iter()
                .any(|c| c.kind == SyncChangeKind::Delete)
    }
}

/// A backup of agent config files made before a sync.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Backup {
    /// Unique backup id.
    pub id: String,
    /// Directory the backup was written to.
    pub path: String,
    /// ISO-8601 timestamp.
    pub created_at: String,
}

/// Outcome of validating an installation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterOutcome {
    /// Whether the installation is in the expected state.
    pub valid: bool,
    /// Free-form notes.
    pub notes: Vec<String>,
}

/// Result of applying a sync plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncResult {
    /// Whether the changes were actually applied.
    pub applied: bool,
    /// Changes that were planned.
    pub changes: Vec<SyncChange>,
    /// Backups created.
    pub backups: Vec<Backup>,
    /// Warnings.
    pub warnings: Vec<String>,
}

/// A config file format hint (spec §11.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConfigFormat {
    /// JSON (possibly with comments / trailing commas).
    Jsonc,
    /// Strict JSON.
    Json,
    /// TOML.
    Toml,
    /// YAML.
    Yaml,
}

/// A coding agent whose configuration UMR can import from / synchronise with
/// (spec §11). The dispatch table ([`crate::import_adapter::ImportAdapter`]) is
/// keyed on this; the six variants are recognised even before every agent has a
/// concrete adapter (the unmapped ones simply return `None` from `adapter_for`)
/// so new agents register by id first and gain an impl later.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentKind {
    /// `~/.config/opencode.jsonc` — already implemented.
    OpenCode,
    /// `~/.pi/agent/settings.json` — already implemented.
    Pi,
    /// `~/.aider.conf.json(.yml)`.
    Aider,
    /// `~/.codex/config.toml(.json)`.
    Codex,
    /// `~/.claude/settings.json`.
    Claude,
    /// `~/.gemini/config.json`.
    Gemini,
}

impl AgentKind {
    /// Recognise an agent by the id string a caller passes (`"opencode"`,
    /// `"pi"`, `"aider"`, …). Case-insensitive and whitespace tolerant.
    pub fn try_from_id(id: &str) -> Option<AgentKind> {
        match id.trim().to_ascii_lowercase().as_str() {
            "opencode" => Some(AgentKind::OpenCode),
            "pi" => Some(AgentKind::Pi),
            "aider" | "aider.conf" => Some(AgentKind::Aider),
            "codex" | "openai-codex" => Some(AgentKind::Codex),
            "claude" | "claude-code" => Some(AgentKind::Claude),
            "gemini" | "gemini-cli" => Some(AgentKind::Gemini),
            _ => None,
        }
    }

    /// Human-readable name (used by detection / CLI output).
    pub fn display_name(&self) -> &'static str {
        match self {
            AgentKind::OpenCode => "OpenCode",
            AgentKind::Pi => "Pi",
            AgentKind::Aider => "Aider",
            AgentKind::Codex => "Codex",
            AgentKind::Claude => "Claude",
            AgentKind::Gemini => "Gemini",
        }
    }
}

/// How a provider's credential is expressed — the only thing that varies
/// between agents; [`crate::import_adapter::classify_credential_expr`]
/// / `plan_secret_migration` consume this uniformly (see `09` §2, §5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CredentialExpression {
    /// No credential found.
    None,
    /// An inline literal value (e.g. Codex keyfile / inline `api_key`).
    Literal(String),
    /// A bare env var *name* (Aider `api_key_env`, Claude `env.{K}`,
    /// Gemini `env.{K}`). The name is a location, not a value.
    EnvVarName(String),
    /// An embedded `${VAR}` / `$VAR` reference (OpenCode style).
    EnvRef(String),
}

/// One provider as the agent expresses it — the single point where agents
/// differ; everything downstream ([`crate::import_adapter::ImportAdapter`]) is
/// uniform.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentProvider {
    /// Provider id in the source config (e.g. `openrouter`, `anthropic`).
    pub id: String,
    /// Human-readable display name.
    pub display_name: String,
    /// Base URL, if detectable (drives `ProtocolId` mapping).
    pub base_url: Option<String>,
    /// Where the credential lives (see [`CredentialExpression`]).
    pub credential: CredentialExpression,
    /// Model ids this provider serves (agent-specific; may be empty).
    pub models: Vec<String>,
}

/// Agent-agnostic parsed config. Every concrete adapter produces one; the
/// shared planner consumes only this shape (spec §11).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedAgentConfig {
    /// Which agent produced this config.
    pub agent: AgentKind,
    /// The config file path (for `AgentInstallation.config_paths`).
    pub config_path: String,
    /// Parsed format.
    pub format: ConfigFormat,
    /// Providers discovered in the config.
    pub providers: Vec<AgentProvider>,
    /// Environment variable names the agent may read.
    pub env_vars: Vec<String>,
}

/// Proposed ownership of the registry entry the import would create (see `09`
/// §4.1). Returned alongside each [`ImportableProvider`] from
/// [`ImportAdapter::import_providers`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProposedOwnership {
    /// UMR may update this field.
    UmrManaged,
    /// Both may own it; conflicts must be resolved.
    Shared,
    /// Uncertain — preserve and request review (no endpoint + no credential).
    Unknown,
}
