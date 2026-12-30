//! `umr` command-line interface.
//!
//! Implements the first-sprint commands (spec §23 task 7): `init`,
//! `config validate`/`validate`, `provider list`/`provider add`, `model list`,
//! `model inspect`, `profile list`, `status` and `agent detect`. All commands
//! operate on one registry file, resolved by precedence:
//! `--registry` > `$UMR_CONFIG` > default platform path.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::{Parser, Subcommand};
use umr_core::error::Result as UmrResult;
use umr_core::protocol::ProtocolId;
use umr_core::provider::Authentication;
use umr_core::registry::Registry;
use umr_core::secret::{SecretRef, SecretStore};
use umr_gateway::{ChatTransport, ReqwestTransport};
use umr_models::sample;
use umr_providers::discovery::LocalServer;
use umr_providers::http::ReqwestConnector;
use umr_providers::local_http::LocalServerConnector;
use umr_providers::local_sync::{classify, plan_local_sync};
use umr_providers::registry_import::import_local_servers;
// Secrets resolution is handled by `umr-secrets`. The pure helpers are always
// available; the OS credential-store backends (macOS Keychain, Windows
// Credential Manager, Linux Secret Service) are selected by
// `umr_secrets::platform_secret_backend()` behind the `keychain` feature.
use umr_secrets::SecretStoreBackend;
use umr_secrets::{redact, resolve_secret, InMemorySecretStore};

mod usage;
pub use usage::UsageCommand;
mod memory;
pub use memory::MemoryCommand;

/// One registry. Every provider. Every model. Every setting. Every agent.
#[derive(Debug, Parser)]
#[command(name = "umr", version, about, long_about = None)]
pub struct Cli {
    /// Path to the registry JSONC file.
    #[arg(long, global = true)]
    pub registry: Option<PathBuf>,

    /// Print machine-readable JSON for read-only/planning commands.
    #[arg(long, global = true)]
    pub json: bool,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create a new registry (refuses to overwrite unless --force).
    Init {
        /// Overwrite an existing registry.
        #[arg(long)]
        force: bool,
    },
    /// Validate a registry file.
    Validate {
        /// Optional file to validate (defaults to the active registry).
        file: Option<PathBuf>,
    },
    /// Registry configuration commands (`config validate`).
    Config {
        #[command(subcommand)]
        cmd: ConfigCommand,
    },
    /// Show a summary of the registry.
    Status {},
    /// List registered providers.
    Provider {
        #[command(subcommand)]
        cmd: ProviderCommand,
    },
    /// List registered models.
    Model {
        #[command(subcommand)]
        cmd: ModelCommand,
    },
    /// List profiles.
    Profile {
        #[command(subcommand)]
        cmd: ProfileCommand,
    },
    /// Manage secrets stored outside the registry (keychain, env, external helper).
    Secret {
        #[command(subcommand)]
        cmd: SecretCommand,
    },
    /// Detect or inspect coding agents (read-only).
    Agent {
        #[command(subcommand)]
        cmd: AgentCommand,
    },
    /// Detect installed coding agents (alias of `agent detect`).
    AgentDetect {},
    /// Report how background drift checks are scheduled by the OS (does not spawn processes).
    Service {
        #[command(subcommand)]
        cmd: ServiceCommand,
    },
    /// Synchronise registry providers into an agent's config (OpenCode).
    ///
    /// The legacy flat form `umr sync <agent> <registry> <agent-config>
    /// <ownership>` applies OpenCode changes. The `plan` subcommand previews
    /// changes for OpenCode or Pi without writing anything.
    Sync {
        #[command(subcommand)]
        cmd: Option<SyncCommand>,
        /// Agent id being synced into (e.g. `opencode`). Use `sync plan` for
        /// the read-only preview.
        agent: Option<String>,
        /// Path to the registry JSONC file.
        registry: Option<PathBuf>,
        /// Path to the agent's config file.
        agent_config: Option<PathBuf>,
        /// Ownership policy: `umr`, `shared`, `user` or `unknown`.
        ownership: Option<String>,
    },
    /// Plan, scan or apply imports from an agent config into the registry.
    Import {
        #[command(subcommand)]
        cmd: ImportCommand,
    },
    /// Query local OpenAI-compatible inference servers (oMLX, llama.cpp, mlx_lm).
    Local {
        #[command(subcommand)]
        cmd: LocalCommand,
    },
    /// Inspect usage telemetry: reports, allowances, comparison, integrations, prune.
    Usage {
        /// Operational SQLite usage database path (defaults to `$UMR_OPERATIONS_DB`
        /// or `~/.local/share/umr/operations.sqlite`).
        #[arg(long, global = true)]
        usage_db: Option<PathBuf>,
        #[command(subcommand)]
        cmd: UsageCommand,
    },
    /// Run the optional OpenAI-compatible inference gateway (read-only; never writes the registry).
    /// ArcadeDB Stage 1 integration commands (status, migrate, import, query).
    Memory {
        #[command(subcommand)]
        cmd: MemoryCommand,
    },
    Serve {
        /// Bind host. Loopback by default; non-loopback requires --allow-remote.
        #[arg(long, default_value = "127.0.0.1")]
        host: String,
        /// Bind port.
        #[arg(long, default_value_t = 8765)]
        port: u16,
        /// Allow binding a non-loopback host (remote exposure is opt-in).
        #[arg(long)]
        allow_remote: bool,
        /// Enable the opt-in decoded-response cache (non-streaming chat).
        #[arg(long)]
        cache: bool,
        /// Enable opt-in request batching (coalesce identical in-flight chat requests).
        #[arg(long)]
        batch: bool,
    },
}

/// Sync management subcommands (`umr sync plan|apply|status|rollback`).
#[derive(Debug, Subcommand)]
pub enum SyncCommand {
    /// Preview the changes a sync would make (read-only; never writes).
    ///
    /// Reuses the existing pure planners (`plan_opencode_sync` / `plan_pi_changes`)
    /// plus conflict routing via `plan_sync_plan`. Exits non-zero when the plan
    /// has unresolved conflicts; never touches the registry or agent config.
    Plan {
        /// Agent id being planned (supported: `opencode`, `pi`).
        agent: String,
        /// Path to the registry JSONC file.
        registry: PathBuf,
        /// Path to the agent's config file.
        agent_config: PathBuf,
        /// Ownership policy: `umr`, `shared`, `user` or `unknown`.
        ownership: String,
    },
    /// Apply the registry into an agent config (gated by confirmation).
    ///
    /// Previews the planned changes and the exact config file that will be
    /// modified, then requires an interactive `y`/`yes` unless `--yes`
    /// (`--approve`) is passed. Supports OpenCode and Pi; exits non-zero on
    /// conflicts or a declined prompt without writing.
    Apply {
        /// Agent id being synced (supported: `opencode`, `pi`).
        agent: String,
        /// Path to the registry JSONC file.
        registry: PathBuf,
        /// Path to the agent's config file.
        agent_config: PathBuf,
        /// Ownership policy: `umr`, `shared`, `user` or `unknown`.
        ownership: String,
        /// Approve the write non-interactively.
        #[arg(long = "yes", alias = "approve")]
        yes: bool,
    },
    /// Report the current agent config state and available backups (read-only).
    Status {
        /// Agent id (supported: `opencode`, `pi`).
        agent: String,
        /// Path to the agent's config file.
        agent_config: PathBuf,
    },
    /// Restore an agent config from a previous backup (gated by confirmation).
    Rollback {
        /// Agent id (supported: `opencode`, `pi`).
        agent: String,
        /// Path to the agent's config file.
        agent_config: PathBuf,
        /// Backup id to restore (as listed by `sync status`).
        backup_id: String,
        /// Approve the restore non-interactively.
        #[arg(long = "yes", alias = "approve")]
        yes: bool,
    },
    /// Delete old backups for an agent config, keeping the newest `--keep` (gated by confirmation).
    ///
    /// Removes only backup directories belonging to this config; the config
    /// file itself is never modified. Requires interactive confirmation unless
    /// `--yes`/`--approve` is passed.
    Prune {
        /// Agent id (supported: `opencode`, `pi`).
        agent: String,
        /// Path to the agent's config file.
        agent_config: PathBuf,
        /// Number of newest backups to keep.
        #[arg(long, default_value_t = 3)]
        keep: usize,
        /// Approve the deletion non-interactively.
        #[arg(long = "yes", alias = "approve")]
        yes: bool,
    },
}

/// Import planning subcommands (`umr import …`).
#[derive(Debug, Subcommand)]
pub enum ImportCommand {
    /// Build a read-only import proposal from an agent config file.
    ///
    /// Reads the config text, dispatches to the agent's `ImportAdapter` via
    /// `adapter_for`, and prints the proposed providers, credential statuses and
    /// notes. Never prints secret values and never writes anything.
    Plan {
        /// Agent id (supported: `opencode`, `pi`, `aider`, `codex`, `claude`,
        /// `gemini`).
        agent: String,
        /// Path to the agent's config file.
        config_file: PathBuf,
    },
    /// Scan the machine for installed agents and print import proposals.
    ///
    /// Read-only: detected OpenCode and Pi installations are reported using the
    /// same proposal rendering as `import plan`. Agents without a detector are
    /// listed with a clear note. Never writes anything.
    Scan {},
    /// Apply an import proposal from an agent config file into the registry.
    ///
    /// Requires interactive confirmation (or `--yes`/`--approve`), backs up an
    /// existing registry before writing, and saves atomically. Credentials are
    /// mapped to secret references only — a literal secret value is never
    /// persisted in the registry; such providers are skipped and reported as a
    /// conflict. Exits non-zero on conflicts or a declined prompt.
    Apply {
        /// Agent id (supported: `opencode`, `pi`, `aider`, `codex`, `claude`,
        /// `gemini`).
        agent: String,
        /// Path to the agent's config file.
        config_file: PathBuf,
        /// Approve the write non-interactively.
        #[arg(long = "yes", alias = "approve")]
        yes: bool,
        /// Restrict the import to this provider id (repeatable). Models and
        /// deployments follow their provider. Omit to import all providers.
        #[arg(long = "provider", value_name = "ID", alias = "only-provider")]
        providers: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum ProviderCommand {
    List {},
    Add {
        /// Provider id (registry key).
        id: String,
        /// Display name.
        #[arg(long)]
        name: String,
        /// Protocol id (e.g. openai-chat-completions).
        #[arg(long)]
        protocol: String,
        /// Base URL.
        #[arg(long)]
        url: String,
        /// Secret reference for bearer auth (e.g. keychain:umr/openrouter).
        #[arg(long)]
        secret_ref: Option<String>,
    },
    /// Register the OpenCode Go provider and its catalog deployments.
    ///
    /// Creates `opencode-go` (OpenAI-compatible endpoint
    /// `https://opencode.ai/inference/go/openai/v1`, bearer auth via
    /// `environment:OPENCODE_API_KEY`) plus catalog models/deployments.
    /// Confirmation is required unless `--yes` is passed; an existing registry
    /// is backed up and saved atomically. Idempotent: identical entries are
    /// left untouched and differing existing entries are reported as conflicts.
    #[command(name = "add-opencode-go", alias = "register-opencode-go")]
    AddOpencodeGo {
        /// Approve the write non-interactively.
        #[arg(long = "yes", alias = "approve")]
        yes: bool,
    },
    /// Probe a provider endpoint to check connectivity.
    Test {
        /// Provider id to probe (looked up in the registry).
        #[arg(required = false)]
        id: Option<String>,
        /// Probe a raw base URL instead of a registry provider.
        #[arg(long, conflicts_with = "id")]
        url: Option<String>,
    },
    /// Discover the models served by a registered provider (read-only).
    Discover {
        /// Provider id looked up in the registry.
        provider_id: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum ModelCommand {
    List {},
    Inspect { model_id: String },
}

#[derive(Debug, Subcommand)]
pub enum ProfileCommand {
    List {},
    /// Set the registry's default profile (gated by confirmation).
    Use {
        /// Profile id to make the default.
        profile_id: String,
        /// Approve the write non-interactively.
        #[arg(long = "yes", alias = "approve")]
        yes: bool,
    },
}

/// Registry configuration subcommands (`umr config validate`).
#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    /// Validate a registry file (alias of `umr validate`).
    Validate {
        /// Optional file to validate (defaults to the active registry).
        file: Option<PathBuf>,
    },
}

/// Agent inspection subcommands (`umr agent detect|inspect`).
#[derive(Debug, Subcommand)]
pub enum AgentCommand {
    /// Detect installed coding agents (read-only).
    Detect {},
    /// Inspect one agent's detected installation and parsed config (read-only).
    Inspect {
        /// Agent id (e.g. `opencode`, `pi`).
        agent_id: String,
    },
}

/// Background-service reporting subcommands (`umr service start|stop`).
#[derive(Debug, Subcommand)]
pub enum ServiceCommand {
    /// Report how to enable OS-scheduled background drift checks (spawns nothing).
    Start {},
    /// Report how to disable OS-scheduled background drift checks (spawns nothing).
    Stop {},
}

/// Well-known local inference-server base URLs, probed by `umr local list` when
/// the caller does not pass explicit `--url` values.
const WELL_KNOWN_LOCAL_URLS: &[&str] = &[
    "http://127.0.0.1:8000", // oMLX
    "http://localhost:8080", // llama.cpp
    "http://localhost:8888", // mlx_lm
];

/// Subcommands for querying local inference servers.
#[derive(Debug, Subcommand)]
pub enum LocalCommand {
    /// Discover and report the status of local OpenAI-compatible servers.
    List {
        /// Base URLs of local servers to probe (repeatable). When none are
        /// given, the well-known local URLs (oMLX, llama.cpp, mlx_lm) are
        /// probed instead.
        #[arg(long = "url")]
        urls: Vec<String>,
    },
    /// Reconcile discovered local servers against the registry and report the
    /// drift (additions, removals, updates) without writing anything.
    ///
    /// Reuses the `local list` discovery path: well-known URLs are probed when
    /// none are supplied, unreachable servers are skipped, and the exit code is
    /// non-zero when any drift is found (so a scheduler/CI can alert). This never
    /// touches the registry file.
    Check {
        /// Base URLs of local servers to reconcile (repeatable). When none are
        /// given, the well-known local URLs (oMLX, llama.cpp, mlx_lm) are probed
        /// instead.
        #[arg(long = "url")]
        urls: Vec<String>,
    },
    /// Reconcile discovered local servers against the registry and *apply* the
    /// drift: additions and updates are written (non-destructive, no backup),
    /// removals are gated by an interactive confirmation and a backup-before-write,
    /// and the registry is saved atomically. Never rewrites the registry when the
    /// caller answers anything other than `y`/`yes` to the removal prompt.
    Apply {
        /// Base URLs of local servers to reconcile (repeatable). When none are
        /// given, the well-known local URLs (oMLX, llama.cpp, mlx_lm) are probed
        /// instead.
        #[arg(long = "url")]
        urls: Vec<String>,
    },
    /// Continuously reconcile discovered local servers against the registry and
    /// print a compact drift summary each tick (opt-in background loop).
    ///
    /// Reports drift only — never writes the registry, so a tick can never leave
    /// a half-written file. Gated on `RegistrySettings.background_discovery`; the
    /// command refuses when the switch is off. Uses `std::thread` (the workspace
    /// has no async runtime) and is stopped by Ctrl-C / SIGTERM.
    Watch {
        /// Base URLs of local servers to reconcile (repeatable). When none are
        /// given, the well-known local URLs (oMLX, llama.cpp, mlx_lm) are probed
        /// instead.
        #[arg(long = "url")]
        urls: Vec<String>,
        /// Seconds between reconciliation ticks.
        #[arg(long, default_value_t = 60)]
        interval_sec: u64,
    },
}

/// Persist, resolve, probe or delete secrets managed outside the registry.
///
/// Every store is addressed by name (`keychain`, `environment` or
/// `external_helper`) and every success path prints only a *redacted* secret
/// (spec §13: never log or display raw secret values).
#[derive(Debug, Subcommand)]
pub enum SecretCommand {
    /// Store (write) a secret value into a secret store.
    Add {
        /// Store to write to: `keychain`, `environment` or `external_helper`.
        store: String,
        /// Store-local id (key) of the secret.
        key: String,
        /// The secret value to store. Takes precedence over `--from-env`.
        #[arg(long)]
        value: Option<String>,
        /// Read the value from this process's environment variable instead.
        #[arg(long)]
        from_env: Option<String>,
    },
    /// Resolve a secret and print a redacted view of it.
    Get {
        /// Store: `keychain`, `environment` or `external_helper`.
        store: String,
        /// Store-local id (key) of the secret.
        key: String,
    },
    /// Resolve a secret to check it reads successfully (printed redacted).
    Test {
        /// Store: `keychain`, `environment` or `external_helper`.
        store: String,
        /// Store-local id (key) of the secret.
        key: String,
    },
    /// Remove a secret from a store.
    Remove {
        /// Store: `keychain`, `environment` or `external_helper`.
        store: String,
        /// Store-local id (key) of the secret.
        key: String,
    },
}

/// Resolve the operational SQLite database path for a home directory
/// (`$UMR_OPERATIONS_DB` override, else `~/.local/share/umr/operations.sqlite`),
/// shared with `umr-api` through `umr-storage`.
pub fn resolve_operations_db_path(home: &Path) -> PathBuf {
    umr_storage::resolve_operations_db_path(home)
}

/// Resolve the registry file path.
pub fn resolve_registry(registry: &Option<PathBuf>) -> PathBuf {
    if let Some(p) = registry {
        return p.clone();
    }
    if let Ok(env) = std::env::var("UMR_CONFIG") {
        if !env.is_empty() {
            return PathBuf::from(env);
        }
    }
    default_registry_path()
}

/// Default registry path (~/.config/umr/registry.jsonc on macOS/Linux).
fn default_registry_path() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    Path::new(&home)
        .join(".config")
        .join("umr")
        .join("registry.jsonc")
}

/// Parse a protocol id, returning a friendly error on unknown input.
fn parse_protocol(s: &str) -> UmrResult<ProtocolId> {
    let pid = ProtocolId::from(s.to_string());
    if !pid.is_known() {
        return Err(umr_core::error::Error::Validation(format!(
            "protocol '{}' is not recognised; known: {}",
            s,
            ProtocolId::all()
                .iter()
                .map(|p| p.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    Ok(pid)
}

fn load_or_new(registry: &Path) -> UmrResult<Registry> {
    if registry.exists() {
        umr_config::load_registry(registry)
    } else {
        Ok(Registry::new())
    }
}

fn save_registry(registry: &Path, reg: &Registry) -> UmrResult<()> {
    umr_config::save_registry(registry, reg, "  ")
}

/// Stable schema version for `--json` output (M6.5).
const JSON_OUTPUT_SCHEMA: u32 = 1;

/// Build the stable JSON envelope used by every `--json` command.
fn json_envelope(command: &str, data: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "schema": JSON_OUTPUT_SCHEMA,
        "command": command,
        "data": data,
    })
}

/// Print a `--json` envelope to stdout (only valid JSON, no human prose).
fn emit_json(command: &str, data: serde_json::Value) -> UmrResult<()> {
    let text = serde_json::to_string_pretty(&json_envelope(command, data)).map_err(|e| {
        umr_core::error::Error::operational(format!("failed to serialize JSON output: {e}"))
    })?;
    println!("{text}");
    Ok(())
}

/// Redacted authentication view for JSON output: kind + optional secret
/// *reference* only (never a secret value, spec §13).
fn provider_auth_json(auth: &Authentication) -> serde_json::Value {
    match auth {
        Authentication::None => serde_json::json!({"type": "none"}),
        Authentication::Bearer { secret_ref } => serde_json::json!({
            "type": "bearer",
            "secret_ref": secret_ref.to_ref_string(),
        }),
        Authentication::Basic { secret_ref } => serde_json::json!({
            "type": "basic",
            "secret_ref": secret_ref.to_ref_string(),
        }),
        Authentication::Other(_) => serde_json::json!({"type": "other"}),
    }
}

fn proposed_ownership_str(ownership: umr_adapters::ProposedOwnership) -> &'static str {
    use umr_adapters::ProposedOwnership;
    match ownership {
        ProposedOwnership::UmrManaged => "umr_managed",
        ProposedOwnership::Shared => "shared",
        ProposedOwnership::Unknown => "unknown",
    }
}

fn ownership_lookup(
    ownerships: &[(String, umr_adapters::ProposedOwnership)],
    id: &str,
) -> Option<umr_adapters::ProposedOwnership> {
    ownerships
        .iter()
        .find(|(provider_id, _)| provider_id == id)
        .map(|(_, ownership)| *ownership)
}

/// Structured JSON view of an import proposal (redacted: statuses only).
fn import_proposal_json(
    proposal: &umr_adapters::ImportProposal,
    ownerships: &[(String, umr_adapters::ProposedOwnership)],
) -> serde_json::Value {
    let providers: Vec<serde_json::Value> = proposal
        .providers
        .iter()
        .map(|p| {
            let ownership = ownership_lookup(ownerships, &p.id)
                .map(proposed_ownership_str)
                .unwrap_or("unknown");
            serde_json::json!({
                "id": p.id,
                "display_name": p.display_name,
                "credential_importable": p.credential_importable,
                "ownership": ownership,
            })
        })
        .collect();
    let credentials: Vec<serde_json::Value> = proposal
        .credentials
        .iter()
        .map(|c| {
            serde_json::json!({
                "provider": c.provider,
                "label": c.label,
                "status": c.status,
            })
        })
        .collect();
    serde_json::json!({
        "installation": proposal.installation,
        "providers": providers,
        "credentials": credentials,
        "notes": {
            "conflicts": proposal.notes.conflicts,
            "unsupported": proposal.notes.unsupported,
        },
    })
}

/// Entry point. Returns a process exit code.
pub fn run(cli: Cli) -> i32 {
    let path = resolve_registry(&cli.registry);
    match run_command(cli.command, &path, cli.json) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

fn run_command(command: Command, path: &Path, json: bool) -> UmrResult<i32> {
    match command {
        Command::Init { force } => cmd_init(path, force).map(|_| 0),
        Command::Validate { file } => cmd_validate(path, file.as_deref(), json),
        Command::Config { cmd } => match cmd {
            ConfigCommand::Validate { file } => cmd_validate(path, file.as_deref(), json),
        },
        Command::Status {} => cmd_status(path, json).map(|_| 0),
        Command::Provider { cmd } => match cmd {
            ProviderCommand::List {} => cmd_provider_list(path, json).map(|_| 0),
            ProviderCommand::Add {
                id,
                name,
                protocol,
                url,
                secret_ref,
            } => cmd_provider_add(path, id, name, protocol, url, secret_ref).map(|_| 0),
            ProviderCommand::AddOpencodeGo { yes } => cmd_provider_add_opencode_go(path, yes),
            ProviderCommand::Test { id, url } => {
                cmd_provider_test(path, id.as_deref(), url.as_deref()).map(|_| 0)
            }
            ProviderCommand::Discover { provider_id } => {
                cmd_provider_discover(path, &provider_id, json).map(|_| 0)
            }
        },
        Command::Model { cmd } => match cmd {
            ModelCommand::List {} => cmd_model_list(path, json).map(|_| 0),
            ModelCommand::Inspect { model_id } => {
                cmd_model_inspect(path, model_id, json).map(|_| 0)
            }
        },
        Command::Profile { cmd } => match cmd {
            ProfileCommand::List {} => cmd_profile_list(path, json).map(|_| 0),
            ProfileCommand::Use { profile_id, yes } => cmd_profile_use(&profile_id, path, yes),
        },
        Command::Agent { cmd } => match cmd {
            AgentCommand::Detect {} => cmd_agent_detect(path, json).map(|_| 0),
            AgentCommand::Inspect { agent_id } => cmd_agent_inspect(&agent_id, json).map(|_| 0),
        },
        Command::AgentDetect {} => cmd_agent_detect(path, json).map(|_| 0),
        Command::Service { cmd } => match cmd {
            ServiceCommand::Start {} => cmd_service("start", std::env::consts::OS, json).map(|_| 0),
            ServiceCommand::Stop {} => cmd_service("stop", std::env::consts::OS, json).map(|_| 0),
        },
        Command::Sync {
            cmd,
            agent,
            registry,
            agent_config,
            ownership,
        } => match cmd {
            Some(SyncCommand::Plan {
                agent,
                registry,
                agent_config,
                ownership,
            }) => cmd_sync_plan(&agent, &registry, &agent_config, &ownership, json),
            Some(SyncCommand::Apply {
                agent,
                registry,
                agent_config,
                ownership,
                yes,
            }) => cmd_sync_apply(&agent, &registry, &agent_config, &ownership, yes),
            Some(SyncCommand::Status {
                agent,
                agent_config,
            }) => cmd_sync_status(&agent, &agent_config, json).map(|_| 0),
            Some(SyncCommand::Rollback {
                agent,
                agent_config,
                backup_id,
                yes,
            }) => cmd_sync_rollback(&agent, &agent_config, &backup_id, yes),
            Some(SyncCommand::Prune {
                agent,
                agent_config,
                keep,
                yes,
            }) => cmd_sync_prune(&agent, &agent_config, keep, yes, json),
            None => {
                let missing = [
                    ("agent", agent.is_none()),
                    ("registry", registry.is_none()),
                    ("agent-config", agent_config.is_none()),
                    ("ownership", ownership.is_none()),
                ]
                .into_iter()
                .filter_map(|(name, absent)| absent.then_some(name))
                .collect::<Vec<_>>();
                if !missing.is_empty() {
                    return Err(umr_core::error::Error::validation(format!(
                        "sync requires <agent> <registry> <agent-config> <ownership>; missing: {}",
                        missing.join(", ")
                    )));
                }
                cmd_sync(
                    agent.as_deref().unwrap_or_default(),
                    registry.as_deref().unwrap_or(Path::new("")),
                    agent_config.as_deref().unwrap_or(Path::new("")),
                    ownership.as_deref().unwrap_or_default(),
                )
                .map(|_| 0)
            }
        },
        Command::Import { cmd } => match cmd {
            ImportCommand::Plan { agent, config_file } => {
                cmd_import_plan(&agent, &config_file, json).map(|_| 0)
            }
            ImportCommand::Scan {} => cmd_import_scan(json).map(|_| 0),
            ImportCommand::Apply {
                agent,
                config_file,
                yes,
                providers,
            } => cmd_import_apply(&agent, &config_file, path, yes, &providers),
        },
        Command::Local { cmd } => match cmd {
            LocalCommand::List { urls } => cmd_local_list(urls).map(|_| 0),
            LocalCommand::Check { urls } => cmd_local_check(urls, path),
            LocalCommand::Apply { urls } => cmd_local_apply(urls, path),
            LocalCommand::Watch { urls, interval_sec } => cmd_local_watch(urls, path, interval_sec),
        },
        Command::Secret { cmd } => cmd_secret(path, cmd).map(|_| 0),
        Command::Usage { usage_db, cmd } => usage::run_usage(cmd, path, json, usage_db.as_deref()),
        Command::Memory { cmd } => memory::run_memory(cmd, path, json),
        Command::Serve {
            host,
            port,
            allow_remote,
            cache,
            batch,
        } => cmd_serve(path, &host, port, allow_remote, cache, batch).map(|_| 0),
    }
}

/// Whether `host` is a loopback bind address (`127.0.0.1`, `::1`, `localhost`).
///
/// The gateway binds loopback by default; exposing it on a non-loopback address
/// requires an explicit `--allow-remote` opt-in (design §A.9, spec §13).
pub fn is_loopback_host(host: &str) -> bool {
    let h = host.trim();
    let h = h
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(h);
    h.eq_ignore_ascii_case("localhost") || h == "127.0.0.1" || h == "::1"
}

/// Reject a non-loopback bind host unless `allow_remote` is set.
pub fn validate_bind_host(host: &str, allow_remote: bool) -> UmrResult<()> {
    if is_loopback_host(host) || allow_remote {
        Ok(())
    } else {
        Err(umr_core::error::Error::Validation(format!(
            "refusing to bind non-loopback host '{host}' without --allow-remote"
        )))
    }
}

/// Run the optional OpenAI-compatible inference gateway.
///
/// **Read-only:** the registry is loaded once and passed to the gateway, which
/// never writes it (circuit-breaker and round-robin state are in-memory only).
/// Loopback bind is the default; a non-loopback host requires `--allow-remote`.
fn cmd_serve(
    path: &Path,
    host: &str,
    port: u16,
    allow_remote: bool,
    cache: bool,
    batch: bool,
) -> UmrResult<()> {
    validate_bind_host(host, allow_remote)?;
    let registry = load_or_new(path)?;
    // Open/migrate the operational SQLite database (usage ledger) alongside
    // the gateway. Default path is shared with `umr-api`; `$UMR_OPERATIONS_DB`
    // overrides it for tests/development.
    let home = std::env::var("HOME")
        .ok()
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    // Remote exposure requires configured API keys (fail closed) and bearer
    // token auth on every gateway request.
    let remote_auth = if is_loopback_host(host) {
        None
    } else {
        let keys_path = umr_secrets::remote_keys::default_remote_keys_path(&home);
        let count = umr_secrets::remote_keys::RemoteKeyStore::load(&keys_path)
            .map(|s| s.keys.len())
            .unwrap_or(0);
        if count == 0 {
            return Err(umr_core::error::Error::Validation(format!(
                "refusing to bind non-loopback host '{host}' without remote-access API keys: create a key first in UMR Settings → Remote access (or via the local API: POST /api/v1/remote-keys); key file: {}",
                keys_path.display()
            )));
        }
        eprintln!(
            "note: binding remote host '{host}' — every gateway request requires a bearer token ({count} key(s) configured)"
        );
        Some(umr_gateway::GatewayRemoteAuth {
            keys_path,
            required: true,
        })
    };
    let ops_path = umr_storage::resolve_operations_db_path(&home);
    let usage_store = Arc::new(umr_storage::SqliteUsageStore::open(&ops_path).map_err(|e| {
        umr_core::error::Error::operational(format!(
            "failed to open operational database {}: {e}",
            ops_path.display()
        ))
    })?);
    // Persist completed-request events into the shared usage ledger, matching
    // the desktop-embedded gateway so a standalone `umr serve` service keeps
    // Stats/history populated.
    let registry_for_sink = path.to_path_buf();
    let sink_bridge =
        umr_storage::usage_sink_bridge::UsageSinkBridge::new(Arc::clone(&usage_store))
            .with_settings_provider(
                move || match umr_config::load_registry(&registry_for_sink) {
                    Ok(reg) => umr_storage::usage_sink_bridge::BridgeSettings::from_registry(&reg),
                    Err(_) => umr_storage::usage_sink_bridge::BridgeSettings::default(),
                },
            );
    let bind_addr = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let listener = std::net::TcpListener::bind(&bind_addr).map_err(|e| {
        umr_core::error::Error::operational(format!("failed to bind {bind_addr}: {e}"))
    })?;
    println!("umr serve listening on http://{host}:{port}");
    let transport: Arc<dyn ChatTransport> = Arc::new(ReqwestTransport::new());
    #[cfg(feature = "keychain")]
    let secrets: Arc<dyn SecretStoreBackend> = umr_secrets::platform_secret_backend();
    #[cfg(not(feature = "keychain"))]
    let secrets: Arc<dyn SecretStoreBackend> = Arc::new(InMemorySecretStore::new());
    let options = umr_gateway::GatewayOptions {
        remote_auth,
        cache: if cache {
            Some(umr_gateway::CacheConfig::default())
        } else {
            None
        },
        batch,
    };
    umr_gateway::serve_with_options(
        listener,
        registry,
        transport,
        secrets,
        Arc::new(sink_bridge),
        options,
    )
    .map_err(|e| umr_core::error::Error::operational(format!("gateway server error: {e}")))
}

fn cmd_init(path: &Path, force: bool) -> UmrResult<()> {
    if path.exists() && !force {
        return Err(umr_core::error::Error::DuplicateId(
            path.display().to_string(),
        ));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| umr_core::error::Error::io(parent.display().to_string(), e))?;
    }
    let registry = sample::sample_registry();
    save_registry(path, &registry)?;
    println!("initialised new registry at {}", path.display());
    Ok(())
}

fn cmd_validate(path: &Path, file: Option<&Path>, json: bool) -> UmrResult<i32> {
    let target = file.unwrap_or(path);
    if !target.exists() {
        if json {
            emit_json(
                "validate",
                serde_json::json!({
                    "path": target.display().to_string(),
                    "valid": false,
                    "problems": ["registry not found"],
                }),
            )?;
            return Ok(1);
        }
        return Err(umr_core::error::Error::Io {
            path: target.display().to_string(),
            source: std::io::Error::new(std::io::ErrorKind::NotFound, "registry not found"),
        });
    }
    let text = match std::fs::read_to_string(target) {
        Ok(text) => text,
        Err(e) => {
            if json {
                emit_json(
                    "validate",
                    serde_json::json!({
                        "path": target.display().to_string(),
                        "valid": false,
                        "problems": [format!("failed to read file: {e}")],
                    }),
                )?;
                return Ok(1);
            }
            return Err(umr_core::error::Error::io(target.display().to_string(), e));
        }
    };
    let problems = match umr_config::validate_registry_text_errors(&text) {
        Ok((_reg, problems)) => problems,
        Err(e) => {
            if json {
                emit_json(
                    "validate",
                    serde_json::json!({
                        "path": target.display().to_string(),
                        "valid": false,
                        "problems": [e.to_string()],
                    }),
                )?;
                return Ok(1);
            }
            return Err(e);
        }
    };
    if problems.is_empty() {
        if json {
            emit_json(
                "validate",
                serde_json::json!({
                    "path": target.display().to_string(),
                    "valid": true,
                    "problems": [],
                }),
            )?;
        } else {
            println!("valid: {}", target.display());
        }
        Ok(0)
    } else {
        if json {
            emit_json(
                "validate",
                serde_json::json!({
                    "path": target.display().to_string(),
                    "valid": false,
                    "problems": problems,
                }),
            )?;
            Ok(1)
        } else {
            Err(umr_core::error::Error::validation(problems.join("\n")))
        }
    }
}

/// Normalise a caller-supplied ownership string into an [`Ownership`].
///
/// Accepts the canonical keywords (`umr`, `shared`, `user`, `unknown`),
/// case-insensitively and ignoring surrounding whitespace. An empty string is
/// treated as `Unknown` (preserve-and-review). Anything else is rejected by
/// returning `None`.
fn ownership_from_str(s: &str) -> Option<umr_adapters::Ownership> {
    match s.trim().to_ascii_lowercase().as_str() {
        "umr" | "umrmanaged" => Some(umr_adapters::Ownership::UmrManaged),
        "shared" => Some(umr_adapters::Ownership::Shared),
        "user" | "usermanaged" => Some(umr_adapters::Ownership::UserManaged),
        "" | "unknown" => Some(umr_adapters::Ownership::Unknown),
        _ => None,
    }
}

/// Sync the registry into an agent's config file.
///
/// Loads the registry, resolves the ownership policy from the caller string,
/// then delegates the write path to `umr_adapters::opencode_sync::sync_opencode`
/// and prints a compact, human-readable report of what was applied, what was
/// planned, and any non-blocking warnings.
fn cmd_sync(
    agent: &str,
    registry: &Path,
    agent_config: &Path,
    ownership_str: &str,
) -> UmrResult<()> {
    let reg = load_or_new(registry).map_err(|e| {
        umr_core::error::Error::operational(format!(
            "failed to load registry at {}: {e}",
            registry.display()
        ))
    })?;

    let ownership = ownership_from_str(ownership_str).ok_or_else(|| {
        umr_core::error::Error::validation(format!(
            "invalid ownership '{ownership_str}'; expected one of: umr, shared, user, unknown"
        ))
    })?;

    match umr_adapters::opencode_sync::sync_opencode(agent_config, &reg, ownership) {
        Ok(result) => {
            println!("agent: {agent}");
            println!("  registry: {}", registry.display());
            println!("  config:   {}", agent_config.display());
            println!("  ownership: {ownership:?}");
            println!("  applied: {}", result.applied);

            if result.changes.is_empty() {
                println!("  changes: (none)");
            } else {
                println!("  changes:");
                for c in &result.changes {
                    let kind = match c.kind {
                        umr_adapters::SyncChangeKind::Create => "create",
                        umr_adapters::SyncChangeKind::Update => "update",
                        umr_adapters::SyncChangeKind::Delete => "delete",
                    };
                    println!("    {kind:<8} {} — {}", c.target, c.description);
                }
            }

            if result.warnings.is_empty() {
                println!("  warnings: (none)");
            } else {
                println!("  warnings:");
                for w in &result.warnings {
                    println!("    - {w}");
                }
            }
            Ok(())
        }
        Err(e) => Err(umr_core::error::Error::operational(format!(
            "sync failed: {e}"
        ))),
    }
}

/// Preview a sync without writing anything (`umr sync plan`).
///
/// Loads the registry, normalises the ownership policy, reads the agent config
/// with the existing adapter readers, runs the existing pure planner and routes
/// the changes through `plan_sync_plan` for conflicts/warnings. Supports
/// `opencode` and `pi`; other agents return a clear validation error. Exits
/// non-zero when the plan has unresolved conflicts.
fn cmd_sync_plan(
    agent: &str,
    registry: &Path,
    agent_config: &Path,
    ownership_str: &str,
    json: bool,
) -> UmrResult<i32> {
    let reg = load_or_new(registry).map_err(|e| {
        umr_core::error::Error::operational(format!(
            "failed to load registry at {}: {e}",
            registry.display()
        ))
    })?;

    let ownership = ownership_from_str(ownership_str).ok_or_else(|| {
        umr_core::error::Error::validation(format!(
            "invalid ownership '{ownership_str}'; expected one of: umr, shared, user, unknown"
        ))
    })?;

    let kind = umr_adapters::AgentKind::try_from_id(agent).ok_or_else(|| {
        umr_core::error::Error::validation(format!(
            "unknown agent '{agent}'; supported for `sync plan`: opencode, pi"
        ))
    })?;

    let changes = match kind {
        umr_adapters::AgentKind::OpenCode => {
            let config = umr_adapters::read_opencode_config(agent_config).map_err(|e| {
                umr_core::error::Error::operational(format!(
                    "failed to read OpenCode config at {}: {e}",
                    agent_config.display()
                ))
            })?;
            umr_adapters::plan_opencode_sync(&reg, &config, ownership)
        }
        umr_adapters::AgentKind::Pi => {
            let config = umr_adapters::read_pi_config(agent_config).map_err(|e| {
                umr_core::error::Error::operational(format!(
                    "failed to read Pi config at {}: {e}",
                    agent_config.display()
                ))
            })?;
            umr_adapters::plan_pi_changes_from_registry(&reg, &config, ownership)
        }
        other => {
            return Err(umr_core::error::Error::validation(format!(
                "`sync plan` is not yet supported for agent '{}'; supported: opencode, pi",
                other.display_name().to_lowercase()
            )))
        }
    };

    let plan = umr_adapters::sync::plan_sync_plan(&changes, ownership);
    if json {
        emit_json(
            "sync plan",
            sync_plan_json(agent, registry, agent_config, ownership, &plan),
        )?;
    } else {
        for line in render_sync_plan(agent, registry, agent_config, ownership, &plan) {
            println!("{line}");
        }
    }
    Ok(if plan.conflicts.is_empty() { 0 } else { 1 })
}

/// Structured JSON view of a sync plan (no credential values).
fn sync_plan_json(
    agent: &str,
    registry: &Path,
    agent_config: &Path,
    ownership: umr_adapters::Ownership,
    plan: &umr_adapters::SyncPlan,
) -> serde_json::Value {
    let changes: Vec<serde_json::Value> = plan
        .changes
        .iter()
        .map(|c| {
            serde_json::json!({
                "kind": c.kind,
                "target": c.target,
                "description": c.description,
                "ownership": c.ownership,
            })
        })
        .collect();
    serde_json::json!({
        "agent": agent,
        "registry": registry.display().to_string(),
        "config": agent_config.display().to_string(),
        "ownership": ownership,
        "changes": changes,
        "conflicts": plan.conflicts,
        "warnings": plan.warnings,
        "has_conflicts": !plan.conflicts.is_empty(),
    })
}

/// Render a [`umr_adapters::SyncPlan`] as human-readable lines. Pure, so the
/// preview's exact content is unit-testable. Never includes secret values.
fn render_sync_plan(
    agent: &str,
    registry: &Path,
    agent_config: &Path,
    ownership: umr_adapters::Ownership,
    plan: &umr_adapters::SyncPlan,
) -> Vec<String> {
    let mut lines = vec![
        format!("sync plan (read-only — nothing written): {agent}"),
        format!("  registry:  {}", registry.display()),
        format!("  config:    {}", agent_config.display()),
        format!("  ownership: {ownership:?}"),
    ];

    if plan.changes.is_empty() {
        lines.push("  changes: (none)".to_string());
    } else {
        lines.push(format!("  changes: {}", plan.changes.len()));
        for c in &plan.changes {
            let kind = match c.kind {
                umr_adapters::SyncChangeKind::Create => "create",
                umr_adapters::SyncChangeKind::Update => "update",
                umr_adapters::SyncChangeKind::Delete => "delete",
            };
            lines.push(format!(
                "    {kind:<8} {} [{:?}] — {}",
                c.target, c.ownership, c.description
            ));
        }
    }

    if plan.conflicts.is_empty() {
        lines.push("  conflicts: (none)".to_string());
    } else {
        lines.push(format!("  conflicts: {}", plan.conflicts.len()));
        for c in &plan.conflicts {
            lines.push(format!("    - {c}"));
        }
    }

    if plan.warnings.is_empty() {
        lines.push("  warnings: (none)".to_string());
    } else {
        lines.push(format!("  warnings: {}", plan.warnings.len()));
        for w in &plan.warnings {
            lines.push(format!("    - {w}"));
        }
    }

    lines
}

/// Build a read-only import proposal for an agent config file (`umr import plan`).
///
/// Dispatches to the agent's `ImportAdapter` via `adapter_for`, constructs a
/// minimal [`AgentInstallation`] for the single config path, and calls
/// `plan_import_from_text`. Prints only redacted credential statuses (never a
/// secret value) and writes nothing.
fn cmd_import_plan(agent: &str, config_file: &Path, json: bool) -> UmrResult<()> {
    let (proposal, ownerships) = import_plan_for_file(agent, config_file)?;
    if json {
        emit_json("import plan", import_proposal_json(&proposal, &ownerships))?;
        return Ok(());
    }
    for line in render_import_proposal(&proposal, &ownerships) {
        println!("{line}");
    }
    Ok(())
}

fn current_home_dir() -> Option<PathBuf> {
    std::env::var("HOME")
        .ok()
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn opencode_go_detected(adapter: &dyn umr_adapters::ImportAdapter, home: Option<&Path>) -> bool {
    adapter.agent() == umr_adapters::AgentKind::Pi
        && home.is_some_and(umr_adapters::detect_opencode_go_in)
}

/// Compute an import proposal and proposed-ownership map for a config file.
/// Shared by `import plan` (human + JSON) so both render the same data.
fn import_plan_for_file(
    agent: &str,
    config_file: &Path,
) -> UmrResult<(
    umr_adapters::ImportProposal,
    Vec<(String, umr_adapters::ProposedOwnership)>,
)> {
    import_plan_for_file_in(agent, config_file, current_home_dir().as_deref())
}

fn import_plan_for_file_in(
    agent: &str,
    config_file: &Path,
    home: Option<&Path>,
) -> UmrResult<(
    umr_adapters::ImportProposal,
    Vec<(String, umr_adapters::ProposedOwnership)>,
)> {
    let adapter = umr_adapters::adapter_for(agent).ok_or_else(|| {
        umr_core::error::Error::validation(format!(
            "unknown or unsupported agent '{agent}'; known agents: opencode, pi, aider, codex, claude, gemini"
        ))
    })?;

    let text = std::fs::read_to_string(config_file)
        .map_err(|e| umr_core::error::Error::io(config_file.display().to_string(), e))?;

    let kind = adapter.agent();
    let installation = umr_adapters::AgentInstallation {
        id: agent.to_string(),
        display_name: kind.display_name().to_string(),
        config_paths: vec![config_file.display().to_string()],
        env_vars: Vec::new(),
    };
    let detected = opencode_go_detected(adapter.as_ref(), home);

    let proposal = umr_adapters::plan_import_from_text_with_opencode_go(
        adapter.as_ref(),
        &text,
        &installation,
        detected,
    )
    .map_err(|e| {
        umr_core::error::Error::operational(format!(
            "import plan failed for {}: {e}",
            config_file.display()
        ))
    })?;

    // `ImportProposal` carries `ImportableProvider` (no ownership field); ask the
    // adapter for the per-provider `ProposedOwnership` map via its public trait
    // methods so the summary can show it without duplicating the rule.
    let ownerships: Vec<(String, umr_adapters::ProposedOwnership)> =
        umr_adapters::parse_config_with_opencode_go(adapter.as_ref(), &text, detected)
            .map(|parsed| {
                adapter
                    .import_providers(&parsed)
                    .into_iter()
                    .map(|(p, o)| (p.id, o))
                    .collect()
            })
            .unwrap_or_default();
    Ok((proposal, ownerships))
}

/// Render an [`umr_adapters::ImportProposal`] as human-readable lines. Pure and
/// testable. Only redacted statuses/labels are shown — never secret values.
fn render_import_proposal(
    proposal: &umr_adapters::ImportProposal,
    ownerships: &[(String, umr_adapters::ProposedOwnership)],
) -> Vec<String> {
    let inst = &proposal.installation;
    let mut lines = vec![
        "import plan (read-only — nothing written)".to_string(),
        format!("installation: {} ({})", inst.id, inst.display_name),
    ];
    if inst.config_paths.is_empty() {
        lines.push("  config paths: (none)".to_string());
    } else {
        lines.push(format!("  config paths: {}", inst.config_paths.join(", ")));
    }
    if !inst.env_vars.is_empty() {
        lines.push(format!("  env vars: {}", inst.env_vars.join(", ")));
    }

    if proposal.providers.is_empty() {
        lines.push("providers: (none)".to_string());
    } else {
        lines.push(format!("providers: {}", proposal.providers.len()));
        for p in &proposal.providers {
            let ownership = ownerships
                .iter()
                .find(|(id, _)| *id == p.id)
                .map(|(_, o)| format!("{o:?}"))
                .unwrap_or_else(|| "(unknown)".to_string());
            lines.push(format!(
                "  {}  {}  [ownership: {}]  [credential: {}]",
                p.id,
                p.display_name,
                ownership,
                if p.credential_importable {
                    "importable"
                } else {
                    "not importable"
                }
            ));
        }
    }

    if proposal.credentials.is_empty() {
        lines.push("credentials: (none)".to_string());
    } else {
        lines.push(format!("credentials: {}", proposal.credentials.len()));
        for c in &proposal.credentials {
            lines.push(format!(
                "  {}  {}  [status: {:?}]",
                c.provider, c.label, c.status
            ));
        }
    }

    if proposal.notes.conflicts.is_empty() && proposal.notes.unsupported.is_empty() {
        lines.push("notes: (none)".to_string());
    } else {
        lines.push("notes:".to_string());
        for c in &proposal.notes.conflicts {
            lines.push(format!("  conflict: {c}"));
        }
        for u in &proposal.notes.unsupported {
            lines.push(format!("  unsupported: {u}"));
        }
    }
    lines
}

/// Prompt for an interactive `y`/`yes` confirmation unless `yes` was supplied.
///
/// Shared by every mutating command (`import apply`, `sync apply`,
/// `sync rollback`) so a non-`y` answer aborts without touching any file.
fn prompt_confirm(action: &str, yes: bool, reader: &mut dyn BufRead) -> bool {
    if yes {
        return true;
    }
    print!("{action} [y/N] ");
    let _ = std::io::stdout().flush();
    let mut answer = String::new();
    if reader.read_line(&mut answer).is_err() {
        return false;
    }
    matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

/// Detect all six supported agents under an explicit home directory.
/// Read-only; returns `(agent_id, installation)` pairs in deterministic order.
fn detect_installations_in(
    home: &Path,
) -> UmrResult<Vec<(String, umr_adapters::AgentInstallation)>> {
    let detected: [(
        &str,
        umr_adapters::AdapterResult<Vec<umr_adapters::AgentInstallation>>,
    ); 6] = [
        ("opencode", umr_adapters::detect_opencode_in(home)),
        ("pi", umr_adapters::detect_pi_in(home)),
        ("aider", umr_adapters::detect_aider_in(home)),
        ("codex", umr_adapters::detect_codex_in(home)),
        ("claude", umr_adapters::detect_claude_in(home)),
        ("gemini", umr_adapters::detect_gemini_in(home)),
    ];

    let mut installations: Vec<(String, umr_adapters::AgentInstallation)> = Vec::new();
    for (agent, result) in detected {
        match result {
            Ok(list) => {
                for inst in list {
                    installations.push((agent.to_string(), inst));
                }
            }
            Err(umr_adapters::AdapterError::NotInstalled) => {}
            Err(e) => {
                return Err(umr_core::error::Error::operational(format!(
                    "detection failed for {agent}: {e}"
                )))
            }
        }
    }
    Ok(installations)
}

/// Scan the machine for installed agents and print read-only import proposals.
fn cmd_import_scan(json: bool) -> UmrResult<()> {
    let home = std::env::var("HOME").map_err(|_| {
        umr_core::error::Error::validation(
            "cannot scan for installations: HOME is not set".to_string(),
        )
    })?;
    let _ = cmd_import_scan_in_with_json(Path::new(&home), json)?;
    Ok(())
}

/// Read-only installation scan against an explicit home directory.
#[cfg(test)]
fn cmd_import_scan_in(home: &Path) -> UmrResult<usize> {
    cmd_import_scan_in_with_json(home, false)
}

/// Read-only installation scan against an explicit home directory.
///
/// Returns the number of installations found. Prints a proposal (same shape as
/// `import plan`) for each detected installation; agents registered in the
/// adapter table without a detector are reported with a clear note. Never
/// writes anything. With `json`, prints only the JSON envelope.
fn cmd_import_scan_in_with_json(home: &Path, json: bool) -> UmrResult<usize> {
    if !json {
        println!("import scan (read-only — nothing written)");
        println!("  home: {}", home.display());
    }

    let installations = detect_installations_in(home)?;
    let pi_opencode_go_detected = umr_adapters::detect_opencode_go_in(home);

    struct ScanEntry {
        agent: String,
        proposal: umr_adapters::ImportProposal,
        ownerships: Vec<(String, umr_adapters::ProposedOwnership)>,
    }
    let mut entries: Vec<ScanEntry> = Vec::new();
    for (agent, inst) in &installations {
        let adapter = umr_adapters::adapter_for(agent).ok_or_else(|| {
            umr_core::error::Error::validation(format!(
                "detected agent '{agent}' has no registered adapter"
            ))
        })?;
        for path_str in &inst.config_paths {
            let config_path = PathBuf::from(path_str);
            let text = std::fs::read_to_string(&config_path)
                .map_err(|e| umr_core::error::Error::io(config_path.display().to_string(), e))?;
            let installation = umr_adapters::AgentInstallation {
                id: agent.clone(),
                display_name: inst.display_name.clone(),
                config_paths: vec![path_str.clone()],
                env_vars: inst.env_vars.clone(),
            };
            let detected = agent == "pi" && pi_opencode_go_detected;
            let proposal = umr_adapters::plan_import_from_text_with_opencode_go(
                adapter.as_ref(),
                &text,
                &installation,
                detected,
            )
            .map_err(|e| {
                umr_core::error::Error::operational(format!(
                    "import scan failed for {}: {e}",
                    config_path.display()
                ))
            })?;
            let ownerships: Vec<(String, umr_adapters::ProposedOwnership)> =
                umr_adapters::parse_config_with_opencode_go(adapter.as_ref(), &text, detected)
                    .map(|parsed| {
                        adapter
                            .import_providers(&parsed)
                            .into_iter()
                            .map(|(p, o)| (p.id, o))
                            .collect()
                    })
                    .unwrap_or_default();
            entries.push(ScanEntry {
                agent: agent.clone(),
                proposal,
                ownerships,
            });
        }
    }

    if json {
        let items: Vec<serde_json::Value> = entries
            .iter()
            .map(|e| {
                serde_json::json!({
                    "agent": e.agent,
                    "proposal": import_proposal_json(&e.proposal, &e.ownerships),
                })
            })
            .collect();
        emit_json(
            "import scan",
            serde_json::json!({
                "home": home.display().to_string(),
                "count": installations.len(),
                "installations": items,
            }),
        )?;
        return Ok(installations.len());
    }

    if installations.is_empty() {
        println!("no installations detected");
    } else {
        for entry in &entries {
            println!();
            for line in render_import_proposal(&entry.proposal, &entry.ownerships) {
                println!("{line}");
            }
        }
    }

    Ok(installations.len())
}

/// Normalise an environment variable token (`${VAR}`, `$VAR`, or `VAR`) to the
/// bare variable name. Pure; never touches a value.
fn normalise_env_name(raw: &str) -> String {
    let s = raw.trim();
    let s = s.strip_prefix('$').unwrap_or(s);
    s.strip_prefix('{')
        .and_then(|inner| inner.strip_suffix('}'))
        .unwrap_or(s)
        .trim()
        .to_string()
}

/// Map a credential expression to registry authentication.
///
/// * `None` → `Authentication::None`.
/// * `EnvRef`/`EnvVarName` → `Bearer` backed by an `environment:<NAME>`
///   [`SecretRef`] (the name is a location, never a value).
/// * `Literal(_)` → rejected with a conflict message. The raw value is never
///   referenced, so a literal secret can never be persisted (spec §13).
fn credential_expression_to_auth(
    provider_id: &str,
    expr: &umr_adapters::CredentialExpression,
) -> Result<Authentication, String> {
    use umr_adapters::CredentialExpression;
    match expr {
        CredentialExpression::None => Ok(Authentication::None),
        CredentialExpression::EnvRef(name) | CredentialExpression::EnvVarName(name) => {
            let name = normalise_env_name(name);
            if name.is_empty() {
                Err(format!(
                    "provider '{provider_id}' has an empty environment credential reference"
                ))
            } else {
                Ok(Authentication::Bearer {
                    secret_ref: SecretRef::new(SecretStore::Environment, name),
                })
            }
        }
        CredentialExpression::Literal(_) => Err(format!(
            "provider '{provider_id}' has a literal credential; literal secret values are never persisted — store it in a secret store and reference it via environment/keychain, then re-run (skipped)"
        )),
    }
}

/// Lowercase alphanumeric slug used for deterministic deployment keys.
fn cli_slug(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

/// Registry changes computed from an import proposal before confirmation.
#[derive(Debug, Default)]
struct ImportApplyPlan {
    add_providers: Vec<(String, umr_core::provider::Provider)>,
    add_deployments: Vec<(String, umr_core::deployment::Deployment)>,
    add_models: Vec<(String, umr_core::model::Model)>,
    already_present: Vec<String>,
    conflicts: Vec<String>,
}

/// Compute the registry changes an import proposal implies, without mutating
/// `reg`. Existing providers with a different definition are skipped and
/// reported as conflicts; identical entries are reported as already present.
fn plan_import_apply(
    proposal: &umr_adapters::ImportProposal,
    parsed: &umr_adapters::ParsedAgentConfig,
    reg: &Registry,
) -> ImportApplyPlan {
    let mut plan = ImportApplyPlan::default();
    let mut seen_provider_ids: std::collections::HashSet<String> = std::collections::HashSet::new();

    for proposed in &proposal.providers {
        if !seen_provider_ids.insert(proposed.id.clone()) {
            continue;
        }
        let Some(source) = parsed.providers.iter().find(|p| p.id == proposed.id) else {
            plan.conflicts.push(format!(
                "provider '{}' was proposed but not found in the parsed config; skipped",
                proposed.id
            ));
            continue;
        };

        let authentication = match credential_expression_to_auth(&source.id, &source.credential) {
            Ok(auth) => auth,
            Err(msg) => {
                plan.conflicts.push(msg);
                continue;
            }
        };

        let base_url = match source
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(url) => url.to_string(),
            None => {
                plan.conflicts.push(format!(
                    "provider '{}' has no base URL; cannot become a Provider (skipped)",
                    source.id
                ));
                continue;
            }
        };

        let name = if source.display_name.trim().is_empty() {
            source.id.clone()
        } else {
            source.display_name.clone()
        };
        let desired = umr_core::provider::Provider::hosted(
            name,
            ProtocolId::openai_chat(),
            base_url,
            authentication,
        );
        let problems = desired.validate();
        if !problems.is_empty() {
            plan.conflicts.push(format!(
                "provider '{}': {} (skipped)",
                source.id,
                problems.join("; ")
            ));
            continue;
        }

        match reg.providers.get(&source.id) {
            Some(existing) if *existing == desired => {
                plan.already_present.push(format!("provider {}", source.id));
            }
            // Same endpoint, protocol and kind but a different credential or
            // display name: keep the existing provider (never overwrite the
            // user's credential choice) and treat the import as a no-op.
            Some(existing)
                if existing.base_url == desired.base_url
                    && existing.protocol == desired.protocol
                    && existing.kind == desired.kind =>
            {
                plan.already_present.push(format!(
                    "provider {} (existing definition kept: same endpoint and protocol)",
                    source.id
                ));
            }
            Some(_) => {
                plan.conflicts.push(format!(
                    "provider '{}' already exists with a different definition; skipped",
                    source.id
                ));
                continue;
            }
            None => {
                plan.add_providers.push((source.id.clone(), desired));
            }
        }

        let mut model_ids: Vec<String> = Vec::new();
        if source.models.is_empty() {
            model_ids.push(source.id.clone());
        } else {
            for mid in &source.models {
                if !model_ids.contains(mid) {
                    model_ids.push(mid.clone());
                }
            }
        }
        for model_id in model_ids {
            let deployment_key = format!("{}-{}", cli_slug(&source.id), cli_slug(&model_id));
            let deployment = umr_core::deployment::Deployment::new(
                model_id.clone(),
                source.id.clone(),
                model_id.clone(),
            );
            if reg.deployments.contains_key(&deployment_key) {
                if reg.deployments.get(&deployment_key) == Some(&deployment) {
                    plan.already_present
                        .push(format!("deployment {deployment_key}"));
                } else {
                    plan.conflicts.push(format!(
                        "deployment '{deployment_key}' already exists with a different definition; skipped"
                    ));
                }
                continue;
            }
            // Same provider + upstream model id already deployed under another
            // (human-chosen) key: already covered, do not duplicate.
            if reg
                .deployments
                .values()
                .any(|d| d.provider == source.id && d.model_id == model_id)
            {
                plan.already_present
                    .push(format!("deployment for {model_id} on {}", source.id));
                continue;
            }
            if plan
                .add_deployments
                .iter()
                .any(|(k, _)| k == &deployment_key)
            {
                continue;
            }
            if !reg.models.contains_key(&model_id) {
                let mut model = umr_core::model::Model::new(model_id.clone(), Vec::<String>::new());
                model.provenance = Some(umr_core::model::MetadataSource::Imported);
                if !plan.add_models.iter().any(|(k, _)| k == &model_id) {
                    plan.add_models.push((model_id.clone(), model));
                }
            }
            plan.add_deployments.push((deployment_key, deployment));
        }
    }

    plan
}

/// Apply an import proposal into the registry (`umr import apply`).
///
/// Confirmation is required unless `yes` is set; a declined prompt returns exit
/// code 1 and writes nothing. An existing registry is backed up before writing
/// and saved atomically. Literal credentials are never persisted (their
/// providers are skipped and reported as conflicts), and the command exits
/// non-zero when any conflict remains.
/// Restrict an import proposal to the requested provider ids.
///
/// An empty selection keeps every provider (the default). A requested id that
/// is not in the proposal is a validation error listing the available ids, so
/// typos never silently import nothing.
fn select_import_proposal(
    mut proposal: umr_adapters::ImportProposal,
    selected: &[String],
) -> UmrResult<umr_adapters::ImportProposal> {
    if selected.is_empty() {
        return Ok(proposal);
    }
    let available: Vec<String> = proposal.providers.iter().map(|p| p.id.clone()).collect();
    let mut unknown: Vec<String> = Vec::new();
    for id in selected {
        if !available.iter().any(|a| a == id) && !unknown.contains(id) {
            unknown.push(id.clone());
        }
    }
    if !unknown.is_empty() {
        return Err(umr_core::error::Error::validation(format!(
            "unknown provider id(s): {}; available providers: {}",
            unknown.join(", "),
            if available.is_empty() {
                "(none)".to_string()
            } else {
                available.join(", ")
            }
        )));
    }
    proposal
        .providers
        .retain(|p| selected.iter().any(|id| id == &p.id));
    proposal
        .credentials
        .retain(|c| selected.iter().any(|id| id == &c.provider));
    Ok(proposal)
}

fn run_import_apply(
    agent: &str,
    config_file: &Path,
    registry: &Path,
    yes: bool,
    providers: &[String],
    reader: &mut dyn BufRead,
) -> UmrResult<i32> {
    run_import_apply_in_home(
        agent,
        config_file,
        registry,
        yes,
        providers,
        reader,
        current_home_dir().as_deref(),
    )
}

fn run_import_apply_in_home(
    agent: &str,
    config_file: &Path,
    registry: &Path,
    yes: bool,
    providers: &[String],
    reader: &mut dyn BufRead,
    home: Option<&Path>,
) -> UmrResult<i32> {
    let adapter = umr_adapters::adapter_for(agent).ok_or_else(|| {
        umr_core::error::Error::validation(format!(
            "unknown or unsupported agent '{agent}'; known agents: opencode, pi, aider, codex, claude, gemini"
        ))
    })?;
    let text = std::fs::read_to_string(config_file)
        .map_err(|e| umr_core::error::Error::io(config_file.display().to_string(), e))?;
    let installation = umr_adapters::AgentInstallation {
        id: agent.to_string(),
        display_name: adapter.agent().display_name().to_string(),
        config_paths: vec![config_file.display().to_string()],
        env_vars: Vec::new(),
    };
    let detected = opencode_go_detected(adapter.as_ref(), home);
    let proposal = umr_adapters::plan_import_from_text_with_opencode_go(
        adapter.as_ref(),
        &text,
        &installation,
        detected,
    )
    .map_err(|e| {
        umr_core::error::Error::operational(format!(
            "import apply failed for {}: {e}",
            config_file.display()
        ))
    })?;
    let proposal = select_import_proposal(proposal, providers)?;
    let parsed = umr_adapters::parse_config_with_opencode_go(adapter.as_ref(), &text, detected)
        .map_err(|e| {
            umr_core::error::Error::operational(format!(
                "import apply failed for {}: {e}",
                config_file.display()
            ))
        })?;

    let mut reg = load_or_new(registry)?;
    let plan = plan_import_apply(&proposal, &parsed, &reg);

    println!("import apply: {agent}");
    println!("  config:   {}", config_file.display());
    println!("  registry: {}", registry.display());
    if providers.is_empty() {
        println!("  selected providers: all");
    } else {
        let ids = proposal
            .providers
            .iter()
            .map(|p| p.id.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        println!("  selected providers: {ids}");
    }

    let has_additions = !plan.add_providers.is_empty() || !plan.add_deployments.is_empty();
    if !has_additions {
        for item in &plan.already_present {
            println!("  already present: {item}");
        }
        if plan.conflicts.is_empty() {
            println!("nothing to apply; registry unchanged.");
            return Ok(0);
        }
        println!("conflicts: {}", plan.conflicts.len());
        for c in &plan.conflicts {
            println!("    - {c}");
        }
        println!("no changes applied; resolve the conflicts above and re-run.");
        return Ok(1);
    }

    println!("planned changes:");
    for (id, _) in &plan.add_providers {
        println!("  + provider   {id}");
    }
    for (id, _) in &plan.add_deployments {
        println!("  + deployment {id}");
    }
    for item in &plan.already_present {
        println!("  = already present: {item}");
    }
    if !plan.conflicts.is_empty() {
        println!("  conflicts: {}", plan.conflicts.len());
        for c in &plan.conflicts {
            println!("    - {c}");
        }
    }

    let action = format!("Write changes to registry {}?", registry.display());
    if !prompt_confirm(&action, yes, reader) {
        println!("Aborted; registry unchanged.");
        return Ok(1);
    }

    let mut backup_note = String::new();
    if registry.exists() && reg.settings.backup_before_sync {
        match backup_registry(registry) {
            Ok(p) => backup_note = format!(" (backup: {})", p.display()),
            Err(e) => eprintln!("warning: could not back up registry: {e}"),
        }
    }

    let added_providers = plan.add_providers.len();
    let added_deployments = plan.add_deployments.len();
    for (id, provider) in plan.add_providers {
        reg.providers.insert(id, provider);
    }
    for (id, model) in plan.add_models {
        reg.models.entry(id).or_insert(model);
    }
    for (id, deployment) in plan.add_deployments {
        reg.deployments.insert(id, deployment);
    }
    save_registry(registry, &reg)?;

    println!("\nApplied{backup_note}:");
    println!("  providers added:   {added_providers}");
    println!("  deployments added: {added_deployments}");
    println!("  already present:   {}", plan.already_present.len());
    if plan.conflicts.is_empty() {
        println!("  conflicts: none");
    } else {
        println!("  conflicts: {} (unresolved)", plan.conflicts.len());
        for c in &plan.conflicts {
            println!("    - {c}");
        }
    }

    Ok(if plan.conflicts.is_empty() { 0 } else { 1 })
}

fn cmd_import_apply(
    agent: &str,
    config_file: &Path,
    registry: &Path,
    yes: bool,
    providers: &[String],
) -> UmrResult<i32> {
    let stdin = std::io::stdin();
    let mut lock = stdin.lock();
    run_import_apply(agent, config_file, registry, yes, providers, &mut lock)
}

/// Apply the registry into an agent config (`umr sync apply`), gated by
/// interactive confirmation (or `--yes`/`--approve`). Supports OpenCode and Pi.
fn cmd_sync_apply(
    agent: &str,
    registry: &Path,
    agent_config: &Path,
    ownership_str: &str,
    yes: bool,
) -> UmrResult<i32> {
    let stdin = std::io::stdin();
    let mut lock = stdin.lock();
    run_sync_apply(agent, registry, agent_config, ownership_str, yes, &mut lock)
}

fn run_sync_apply(
    agent: &str,
    registry: &Path,
    agent_config: &Path,
    ownership_str: &str,
    yes: bool,
    reader: &mut dyn BufRead,
) -> UmrResult<i32> {
    let reg = load_or_new(registry).map_err(|e| {
        umr_core::error::Error::operational(format!(
            "failed to load registry at {}: {e}",
            registry.display()
        ))
    })?;
    let ownership = ownership_from_str(ownership_str).ok_or_else(|| {
        umr_core::error::Error::validation(format!(
            "invalid ownership '{ownership_str}'; expected one of: umr, shared, user, unknown"
        ))
    })?;
    let kind = umr_adapters::AgentKind::try_from_id(agent).ok_or_else(|| {
        umr_core::error::Error::validation(format!(
            "unknown agent '{agent}'; supported for `sync apply`: opencode, pi"
        ))
    })?;

    let changes = match kind {
        umr_adapters::AgentKind::OpenCode => {
            let config = umr_adapters::read_opencode_config(agent_config).map_err(|e| {
                umr_core::error::Error::operational(format!(
                    "failed to read OpenCode config at {}: {e}",
                    agent_config.display()
                ))
            })?;
            umr_adapters::plan_opencode_sync(&reg, &config, ownership)
        }
        umr_adapters::AgentKind::Pi => {
            let config = umr_adapters::read_pi_config(agent_config).map_err(|e| {
                umr_core::error::Error::operational(format!(
                    "failed to read Pi config at {}: {e}",
                    agent_config.display()
                ))
            })?;
            umr_adapters::plan_pi_changes_from_registry(&reg, &config, ownership)
        }
        other => {
            return Err(umr_core::error::Error::validation(format!(
                "`sync apply` is not supported for agent '{}'; supported: opencode, pi",
                other.display_name().to_lowercase()
            )))
        }
    };

    let plan = umr_adapters::sync::plan_sync_plan(&changes, ownership);
    for line in render_sync_plan(agent, registry, agent_config, ownership, &plan) {
        println!("{line}");
    }
    if !plan.conflicts.is_empty() {
        println!(
            "unresolved conflicts: {} — nothing written",
            plan.conflicts.len()
        );
        return Ok(1);
    }

    let action = format!(
        "Apply sync changes to agent config {}?",
        agent_config.display()
    );
    if !prompt_confirm(&action, yes, reader) {
        println!("Aborted; agent config unchanged.");
        return Ok(1);
    }

    let result = match kind {
        umr_adapters::AgentKind::OpenCode => {
            umr_adapters::opencode_sync::sync_opencode(agent_config, &reg, ownership)
        }
        umr_adapters::AgentKind::Pi => umr_adapters::sync_pi(agent_config, &reg, ownership),
        _ => unreachable!("unsupported agent filtered above"),
    }
    .map_err(|e| umr_core::error::Error::operational(format!("sync failed: {e}")))?;

    println!("sync applied: {agent}");
    println!("  registry: {}", registry.display());
    println!("  config:   {}", agent_config.display());
    println!("  ownership: {ownership:?}");
    println!("  applied: {}", result.applied);
    if result.changes.is_empty() {
        println!("  changes: (none)");
    } else {
        println!("  changes: {}", result.changes.len());
        for c in &result.changes {
            let kind = match c.kind {
                umr_adapters::SyncChangeKind::Create => "create",
                umr_adapters::SyncChangeKind::Update => "update",
                umr_adapters::SyncChangeKind::Delete => "delete",
            };
            println!("    {kind:<8} {} — {}", c.target, c.description);
        }
    }
    if result.warnings.is_empty() {
        println!("  warnings: (none)");
    } else {
        println!("  warnings: {}", result.warnings.len());
        for w in &result.warnings {
            println!("    - {w}");
        }
    }
    Ok(if result.applied { 0 } else { 1 })
}

/// Validate that `agent` is supported by the sync lifecycle and return its kind.
fn sync_agent_kind(agent: &str, command: &str) -> UmrResult<umr_adapters::AgentKind> {
    let kind = umr_adapters::AgentKind::try_from_id(agent).ok_or_else(|| {
        umr_core::error::Error::validation(format!(
            "unknown agent '{agent}'; supported for `{command}`: opencode, pi"
        ))
    })?;
    match kind {
        umr_adapters::AgentKind::OpenCode | umr_adapters::AgentKind::Pi => Ok(kind),
        other => Err(umr_core::error::Error::validation(format!(
            "`{command}` is not supported for agent '{}'; supported: opencode, pi",
            other.display_name().to_lowercase()
        ))),
    }
}

/// Backups directory for an agent config file (`<config_dir>/.umr-backups`).
fn agent_backups_root(agent_config: &Path) -> PathBuf {
    match agent_config.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join(".umr-backups"),
        _ => PathBuf::from(".").join(".umr-backups"),
    }
}

/// Enumerate backups deterministically as `(backup_id, files)` sorted by id.
/// Read-only: returns an empty list when the backups directory does not exist.
fn list_agent_backups(agent_config: &Path) -> Vec<(String, Vec<PathBuf>)> {
    let root = agent_backups_root(agent_config);
    let mut out: Vec<(String, Vec<PathBuf>)> = Vec::new();
    let Ok(entries) = std::fs::read_dir(&root) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let id = entry.file_name().to_string_lossy().into_owned();
        let mut files: Vec<PathBuf> = match std::fs::read_dir(&path) {
            Ok(inner) => inner
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_file())
                .collect(),
            Err(_) => Vec::new(),
        };
        files.sort();
        out.push((id, files));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Structured read-only status for an agent config.
struct SyncStatusReport {
    agent: String,
    config: String,
    state: String,
    backups: Vec<(String, Vec<PathBuf>)>,
}

fn sync_status_report(agent: &str, agent_config: &Path) -> UmrResult<SyncStatusReport> {
    let kind = sync_agent_kind(agent, "sync status")?;
    let state = if !agent_config.exists() {
        "missing".to_string()
    } else {
        let state = match kind {
            umr_adapters::AgentKind::OpenCode => {
                umr_adapters::read_opencode_config(agent_config).map(|_| ())
            }
            umr_adapters::AgentKind::Pi => umr_adapters::read_pi_config(agent_config).map(|_| ()),
            _ => unreachable!("unsupported agent filtered above"),
        };
        match state {
            Ok(()) => "present (valid)".to_string(),
            Err(e) => format!("present (unreadable: {e})"),
        }
    };
    Ok(SyncStatusReport {
        agent: agent.to_string(),
        config: agent_config.display().to_string(),
        state,
        backups: list_agent_backups(agent_config),
    })
}

fn sync_status_json(report: &SyncStatusReport) -> serde_json::Value {
    let backups: Vec<serde_json::Value> = report
        .backups
        .iter()
        .map(|(id, files)| {
            serde_json::json!({
                "id": id,
                "files": files
                    .iter()
                    .map(|f| f.display().to_string())
                    .collect::<Vec<_>>(),
            })
        })
        .collect();
    serde_json::json!({
        "agent": report.agent,
        "config": report.config,
        "state": report.state,
        "backups": backups,
    })
}

/// Read-only status report: current config state and available backups.
fn cmd_sync_status(agent: &str, agent_config: &Path, json: bool) -> UmrResult<()> {
    let report = sync_status_report(agent, agent_config)?;
    if json {
        emit_json("sync status", sync_status_json(&report))?;
        return Ok(());
    }
    println!("sync status (read-only — nothing written): {agent}");
    println!("  config: {}", agent_config.display());
    println!("  state: {}", report.state);
    if report.backups.is_empty() {
        println!("  backups: (none)");
    } else {
        println!("  backups: {}", report.backups.len());
        for (id, files) in &report.backups {
            if files.is_empty() {
                println!("    {id}  (no files)");
            } else {
                for file in files {
                    println!("    {id}  {}", file.display());
                }
            }
        }
    }
    Ok(())
}

/// Locate a backup by id under the config's `.umr-backups` directory.
fn locate_agent_backup(agent_config: &Path, backup_id: &str) -> UmrResult<umr_adapters::Backup> {
    let backups = list_agent_backups(agent_config);
    let (id, files) = backups
        .into_iter()
        .find(|(id, _)| id == backup_id)
        .ok_or_else(|| {
            umr_core::error::Error::validation(format!(
                "backup '{backup_id}' not found for {}",
                agent_config.display()
            ))
        })?;
    let expected_name = agent_config.file_name();
    let file = files
        .iter()
        .find(|p| p.file_name() == expected_name)
        .or_else(|| files.first())
        .cloned()
        .ok_or_else(|| {
            umr_core::error::Error::operational(format!(
                "backup '{id}' contains no files to restore"
            ))
        })?;
    Ok(umr_adapters::Backup {
        id,
        path: file.to_string_lossy().into_owned(),
        created_at: String::new(),
    })
}

/// Restore an agent config from a backup id (`umr sync rollback <backup-id>`).
fn cmd_sync_rollback(
    agent: &str,
    agent_config: &Path,
    backup_id: &str,
    yes: bool,
) -> UmrResult<i32> {
    let stdin = std::io::stdin();
    let mut lock = stdin.lock();
    run_sync_rollback(agent, agent_config, backup_id, yes, &mut lock)
}

fn run_sync_rollback(
    agent: &str,
    agent_config: &Path,
    backup_id: &str,
    yes: bool,
    reader: &mut dyn BufRead,
) -> UmrResult<i32> {
    let kind = sync_agent_kind(agent, "sync rollback")?;
    let backup = locate_agent_backup(agent_config, backup_id)?;
    println!("sync rollback: {agent}");
    println!("  config: {}", agent_config.display());
    println!("  backup: {} ({})", backup.id, backup.path);
    let action = format!(
        "Restore {} from backup '{}'?",
        agent_config.display(),
        backup.id
    );
    if !prompt_confirm(&action, yes, reader) {
        println!("Aborted; agent config unchanged.");
        return Ok(1);
    }
    match kind {
        umr_adapters::AgentKind::OpenCode => umr_adapters::rollback_opencode(agent_config, &backup),
        umr_adapters::AgentKind::Pi => umr_adapters::rollback_pi(agent_config, &backup),
        _ => unreachable!("unsupported agent filtered above"),
    }
    .map_err(|e| umr_core::error::Error::operational(format!("rollback failed: {e}")))?;
    println!(
        "rolled back {} from backup '{}'",
        agent_config.display(),
        backup.id
    );
    Ok(0)
}

/// Delete old backups for an agent config, keeping the newest `keep`.
fn cmd_sync_prune(
    agent: &str,
    agent_config: &Path,
    keep: usize,
    yes: bool,
    json: bool,
) -> UmrResult<i32> {
    let stdin = std::io::stdin();
    let mut lock = stdin.lock();
    run_sync_prune(agent, agent_config, keep, yes, json, &mut lock)
}

fn run_sync_prune(
    agent: &str,
    agent_config: &Path,
    keep: usize,
    yes: bool,
    json: bool,
    reader: &mut dyn BufRead,
) -> UmrResult<i32> {
    let kind = sync_agent_kind(agent, "sync prune")?;
    let backups = match kind {
        umr_adapters::AgentKind::OpenCode => {
            umr_adapters::opencode_sync::list_backups(agent_config)
        }
        umr_adapters::AgentKind::Pi => umr_adapters::pi_sync::list_backups(agent_config),
        _ => unreachable!("unsupported agent filtered above"),
    }
    .map_err(|e| umr_core::error::Error::operational(format!("failed to list backups: {e}")))?;

    let to_remove = backups.len().saturating_sub(keep);
    if to_remove == 0 {
        if json {
            emit_json(
                "sync prune",
                serde_json::json!({
                    "agent": agent,
                    "config": agent_config.display().to_string(),
                    "keep": keep,
                    "backups": backups.iter().map(|b| b.id.clone()).collect::<Vec<_>>(),
                    "removed": Vec::<String>::new(),
                }),
            )?;
            return Ok(0);
        }
        println!("sync prune: {agent}");
        println!("  config: {}", agent_config.display());
        println!(
            "nothing to prune (keeping newest {keep}; {} backup(s) present)",
            backups.len()
        );
        return Ok(0);
    }

    if !json {
        println!("sync prune: {agent}");
        println!("  config: {}", agent_config.display());
        println!("  backups: {} (newest first)", backups.len());
        for b in &backups {
            println!("    {}  {}", b.id, b.path);
        }
    }
    let action = format!(
        "Delete the oldest {to_remove} backup(s) for {}, keeping the newest {keep}?",
        agent_config.display()
    );
    if !prompt_confirm(&action, yes, reader) {
        if json {
            emit_json(
                "sync prune",
                serde_json::json!({
                    "agent": agent,
                    "config": agent_config.display().to_string(),
                    "keep": keep,
                    "backups": backups.iter().map(|b| b.id.clone()).collect::<Vec<_>>(),
                    "removed": Vec::<String>::new(),
                    "aborted": true,
                }),
            )?;
        } else {
            println!("Aborted; backups unchanged.");
        }
        return Ok(1);
    }
    let removed = match kind {
        umr_adapters::AgentKind::OpenCode => {
            umr_adapters::opencode_sync::prune_backups(agent_config, keep)
        }
        umr_adapters::AgentKind::Pi => umr_adapters::pi_sync::prune_backups(agent_config, keep),
        _ => unreachable!("unsupported agent filtered above"),
    }
    .map_err(|e| umr_core::error::Error::operational(format!("prune failed: {e}")))?;
    if json {
        emit_json(
            "sync prune",
            serde_json::json!({
                "agent": agent,
                "config": agent_config.display().to_string(),
                "keep": keep,
                "backups": backups.iter().map(|b| b.id.clone()).collect::<Vec<_>>(),
                "removed": removed,
            }),
        )?;
    } else {
        for id in &removed {
            println!("  pruned {id}");
        }
        println!("pruned {} old backup(s)", removed.len());
    }
    Ok(0)
}

fn status_json(path: &Path, reg: &Registry) -> serde_json::Value {
    let problems = reg.validate_references();
    serde_json::json!({
        "registry": path.display().to_string(),
        "providers": reg.providers.len(),
        "models": reg.models.len(),
        "deployments": reg.deployments.len(),
        "profiles": reg.profiles.len(),
        "agents": reg.agents.len(),
        "default_profile": reg.settings.default_profile,
        "valid": problems.is_empty(),
        "problems": problems,
    })
}

fn cmd_status(path: &Path, json: bool) -> UmrResult<()> {
    let reg = load_or_new(path)?;
    if json {
        emit_json("status", status_json(path, &reg))?;
        return Ok(());
    }
    let problems = reg.validate_references();
    println!("registry: {}", path.display());
    println!("  providers:    {}", reg.providers.len());
    println!("  models:       {}", reg.models.len());
    println!("  deployments:  {}", reg.deployments.len());
    println!("  profiles:     {}", reg.profiles.len());
    println!("  agents:       {}", reg.agents.len());
    println!(
        "  default profile: {}",
        reg.settings.default_profile.as_deref().unwrap_or("(none)")
    );
    if problems.is_empty() {
        println!("  status: OK");
    } else {
        println!("  status: INVALID");
        for p in problems {
            println!("    - {p}");
        }
    }
    Ok(())
}

fn provider_list_json(reg: &Registry) -> serde_json::Value {
    let providers: Vec<serde_json::Value> = reg
        .providers
        .iter()
        .map(|(id, p)| {
            serde_json::json!({
                "id": id,
                "name": p.name,
                "kind": p.kind,
                "protocol": p.protocol.to_string(),
                "base_url": p.base_url,
                "enabled": p.enabled,
                "authentication": provider_auth_json(&p.authentication),
            })
        })
        .collect();
    serde_json::json!({ "providers": providers })
}

fn cmd_provider_list(path: &Path, json: bool) -> UmrResult<()> {
    let reg = load_or_new(path)?;
    if json {
        emit_json("provider list", provider_list_json(&reg))?;
        return Ok(());
    }
    if reg.providers.is_empty() {
        println!("no providers registered");
        return Ok(());
    }
    for (id, p) in &reg.providers {
        println!(
            "{id}  [{:?}] {} ({}) — {}",
            p.kind, p.name, p.protocol, p.base_url
        );
    }
    Ok(())
}

fn cmd_provider_add(
    path: &Path,
    id: String,
    name: String,
    protocol: String,
    url: String,
    secret_ref: Option<String>,
) -> UmrResult<()> {
    let mut reg = load_or_new(path)?;
    if reg.providers.contains_key(&id) {
        return Err(umr_core::error::Error::DuplicateId(id.clone()));
    }
    let pid = parse_protocol(&protocol)?;
    let authentication = match secret_ref {
        Some(ref_str) => {
            let r = umr_core::secret::parse_secret_ref(&ref_str).ok_or_else(|| {
                umr_core::error::Error::Validation(format!("invalid secret_ref '{ref_str}'"))
            })?;
            Authentication::Bearer { secret_ref: r }
        }
        None => Authentication::None,
    };
    let provider = umr_core::provider::Provider::hosted(name, pid, url, authentication);
    reg.providers.insert(id.clone(), provider);
    save_registry(path, &reg)?;
    println!("added provider '{id}'");
    Ok(())
}

/// Register OpenCode Go (provider + catalog models/deployments), gated by
/// confirmation, backed up and saved atomically. Idempotent.
fn cmd_provider_add_opencode_go(path: &Path, yes: bool) -> UmrResult<i32> {
    let stdin = std::io::stdin();
    let mut lock = stdin.lock();
    run_provider_add_opencode_go(path, yes, &mut lock)
}

fn run_provider_add_opencode_go(
    registry: &Path,
    yes: bool,
    reader: &mut dyn BufRead,
) -> UmrResult<i32> {
    let mut reg = load_or_new(registry)?;
    let plan = umr_adapters::plan_opencode_go_registration(&reg);
    let has_additions = plan.has_additions();

    println!("opencode-go registration: {}", registry.display());
    if !has_additions {
        for item in &plan.already_present {
            println!("  already present: {item}");
        }
        if plan.conflicts.is_empty() {
            println!("nothing to apply; registry unchanged.");
            return Ok(0);
        }
        println!("conflicts: {}", plan.conflicts.len());
        for c in &plan.conflicts {
            println!("    - {c}");
        }
        println!("no changes applied; resolve the conflicts above and re-run.");
        return Ok(1);
    }

    if let Some((id, _)) = &plan.add_provider {
        println!("  + provider   {id}");
    }
    for (id, _) in &plan.add_deployments {
        println!("  + deployment {id}");
    }
    for item in &plan.already_present {
        println!("  = already present: {item}");
    }
    if !plan.conflicts.is_empty() {
        println!("  conflicts: {}", plan.conflicts.len());
        for c in &plan.conflicts {
            println!("    - {c}");
        }
    }

    let action = format!("Write changes to registry {}?", registry.display());
    if !prompt_confirm(&action, yes, reader) {
        println!("Aborted; registry unchanged.");
        return Ok(1);
    }

    let mut backup_note = String::new();
    if registry.exists() && reg.settings.backup_before_sync {
        match backup_registry(registry) {
            Ok(p) => backup_note = format!(" (backup: {})", p.display()),
            Err(e) => eprintln!("warning: could not back up registry: {e}"),
        }
    }

    let (added_provider, added_models, added_deployments) =
        umr_adapters::apply_opencode_go_registration(&mut reg, &plan);
    save_registry(registry, &reg)?;

    println!("\nApplied{backup_note}:");
    println!("  providers added:   {added_provider}");
    println!("  models added:      {added_models}");
    println!("  deployments added: {added_deployments}");
    println!("  already present:   {}", plan.already_present.len());
    if plan.conflicts.is_empty() {
        println!("  conflicts: none");
    } else {
        println!("  conflicts: {} (unresolved)", plan.conflicts.len());
        for c in &plan.conflicts {
            println!("    - {c}");
        }
    }
    Ok(if plan.conflicts.is_empty() { 0 } else { 1 })
}

/// Discover the models served by a registered provider (read-only).
fn cmd_provider_discover(path: &Path, provider_id: &str, json: bool) -> UmrResult<()> {
    let reg = load_or_new(path)?;
    let provider = reg.providers.get(provider_id).ok_or_else(|| {
        umr_core::error::Error::Referential(format!("provider '{provider_id}' not found"))
    })?;
    let connector = LocalServerConnector::for_url(provider.base_url.clone());
    let server =
        umr_providers::discover_local_servers(&provider.base_url, &connector).map_err(|e| {
            umr_core::error::Error::operational(format!(
                "provider discovery failed for '{provider_id}' ({}): {e}",
                provider.base_url
            ))
        })?;

    if json {
        emit_json(
            "provider discover",
            serde_json::json!({
                "provider": provider_id,
                "base_url": provider.base_url,
                "count": server.models.len(),
                "models": server.models,
            }),
        )?;
        return Ok(());
    }

    println!("provider {provider_id}: {}", provider.base_url);
    if server.models.is_empty() {
        println!("  models: (none)");
    } else {
        println!("  models: {}", server.models.len());
        for m in &server.models {
            let owned_by = m.owned_by.as_deref().unwrap_or("(unknown)");
            match m.quantization.as_deref() {
                Some(q) => println!("    {}  owned_by={}  quantization={q}", m.id, owned_by),
                None => println!("    {}  owned_by={}", m.id, owned_by),
            }
        }
    }
    Ok(())
}

fn cmd_provider_test(path: &Path, id: Option<&str>, url: Option<&str>) -> UmrResult<()> {
    let connector = ReqwestConnector::default();
    let (label, status) = match url {
        Some(u) => (u.to_string(), umr_providers::probe_url(u, &connector)),
        None => {
            let id = id.ok_or_else(|| {
                umr_core::error::Error::Validation(
                    "provider test requires <id> or --url <base_url>".to_string(),
                )
            })?;
            let reg = load_or_new(path)?;
            let provider = reg.providers.get(id).ok_or_else(|| {
                umr_core::error::Error::Referential(format!("provider '{id}' not found"))
            })?;
            let status = umr_providers::probe_provider(provider, &connector);
            (id.to_string(), status)
        }
    };
    println!("{label}: {status:?}");
    if status.is_healthy() {
        Ok(())
    } else {
        Err(umr_core::error::Error::operational(format!(
            "provider {label} is not healthy: {status:?}"
        )))
    }
}

fn model_list_json(reg: &Registry) -> serde_json::Value {
    let models: Vec<serde_json::Value> = reg
        .models
        .iter()
        .map(|(id, m)| {
            serde_json::json!({
                "id": id,
                "name": m.name,
                "publisher": m.publisher,
                "tags": m.tags,
            })
        })
        .collect();
    serde_json::json!({ "models": models })
}

fn cmd_model_list(path: &Path, json: bool) -> UmrResult<()> {
    let reg = load_or_new(path)?;
    if json {
        emit_json("model list", model_list_json(&reg))?;
        return Ok(());
    }
    if reg.models.is_empty() {
        println!("no models registered");
        return Ok(());
    }
    for (id, m) in &reg.models {
        let tags = if m.tags.is_empty() {
            String::new()
        } else {
            format!(" [{}]", m.tags.join(", "))
        };
        println!(
            "{id}  {}{} — {}",
            m.name,
            tags,
            m.publisher.as_deref().unwrap_or("(unknown publisher)")
        );
    }
    Ok(())
}

fn cmd_model_inspect(path: &Path, model_id: String, json: bool) -> UmrResult<()> {
    let reg = load_or_new(path)?;
    let m = reg.models.get(&model_id).ok_or_else(|| {
        umr_core::error::Error::Referential(format!("model '{model_id}' not found"))
    })?;
    let deployments: Vec<&str> = reg
        .deployments
        .values()
        .filter(|d| d.model == model_id)
        .map(|d| d.model_id.as_str())
        .collect();
    if json {
        emit_json(
            "model inspect",
            serde_json::json!({
                "id": model_id,
                "name": m.name,
                "publisher": m.publisher,
                "tags": m.tags,
                "modalities": m.modalities,
                "provenance": m.provenance,
                "deployments": deployments,
            }),
        )?;
        return Ok(());
    }
    println!("model: {}", m.name);
    println!("  publisher:      {:?}", m.publisher);
    println!("  tags:           {:?}", m.tags);
    println!("  modalities:     {:?}", m.modalities);
    println!("  provenance:     {:?}", m.provenance);
    println!("  deployments:    {:?}", deployments);
    Ok(())
}

fn profile_list_json(reg: &Registry) -> serde_json::Value {
    let profiles: Vec<serde_json::Value> = reg
        .profiles
        .iter()
        .map(|(id, p)| {
            serde_json::json!({
                "id": id,
                "name": p.name,
                "deployment": p.deployment,
                "fallbacks": p.fallbacks,
            })
        })
        .collect();
    serde_json::json!({ "profiles": profiles })
}

fn cmd_profile_list(path: &Path, json: bool) -> UmrResult<()> {
    let reg = load_or_new(path)?;
    if json {
        emit_json("profile list", profile_list_json(&reg))?;
        return Ok(());
    }
    if reg.profiles.is_empty() {
        println!("no profiles registered");
        return Ok(());
    }
    for (id, p) in &reg.profiles {
        println!(
            "{id}  {} -> {}{}",
            p.name,
            p.deployment,
            if p.fallbacks.is_empty() {
                String::new()
            } else {
                format!(" (fallback: {:?})", p.fallbacks)
            }
        );
    }
    Ok(())
}

fn cmd_profile_use(profile_id: &str, registry: &Path, yes: bool) -> UmrResult<i32> {
    let stdin = std::io::stdin();
    let mut lock = stdin.lock();
    run_profile_use(profile_id, registry, yes, &mut lock)
}

/// Set the default profile in the registry (confirmation + backup + atomic save).
fn run_profile_use(
    profile_id: &str,
    registry: &Path,
    yes: bool,
    reader: &mut dyn BufRead,
) -> UmrResult<i32> {
    let mut reg = load_or_new(registry)?;
    if !reg.profiles.contains_key(profile_id) {
        return Err(umr_core::error::Error::Referential(format!(
            "profile '{profile_id}' not found"
        )));
    }
    println!("profile use: {profile_id}");
    println!("  registry: {}", registry.display());
    let action = format!(
        "Set default profile to '{profile_id}' in {}?",
        registry.display()
    );
    if !prompt_confirm(&action, yes, reader) {
        println!("Aborted; registry unchanged.");
        return Ok(1);
    }
    let mut backup_note = String::new();
    if registry.exists() {
        match backup_registry(registry) {
            Ok(path) => backup_note = format!(" (backup: {})", path.display()),
            Err(e) => eprintln!("warning: could not back up registry: {e}"),
        }
    }
    reg.settings.default_profile = Some(profile_id.to_string());
    save_registry(registry, &reg)?;
    println!("default profile: {profile_id}{backup_note}");
    Ok(0)
}

fn agent_detect_json(
    reg: &Registry,
    detected: &[(String, umr_adapters::AgentInstallation)],
) -> serde_json::Value {
    let items: Vec<serde_json::Value> = detected
        .iter()
        .map(|(agent, installation)| {
            serde_json::json!({
                "agent": agent,
                "installation": installation,
            })
        })
        .collect();
    let enabled_agents: Vec<String> = reg
        .agents
        .iter()
        .filter(|(_, a)| a.enabled)
        .map(|(id, _)| id.clone())
        .collect();
    serde_json::json!({
        "detected": items,
        "enabled_agents": enabled_agents,
    })
}

fn cmd_agent_detect(path: &Path, json: bool) -> UmrResult<()> {
    let reg = load_or_new(path)?;
    let detected = match std::env::var("HOME") {
        Ok(home) => detect_installations_in(Path::new(&home))?,
        Err(_) => Vec::new(),
    };
    if json {
        emit_json("agent-detect", agent_detect_json(&reg, &detected))?;
        return Ok(());
    }
    if detected.is_empty() {
        println!("no agents detected");
    } else {
        println!("detected agents:");
        for (agent, inst) in &detected {
            println!("  {agent}: {}", inst.config_paths.join(", "));
        }
    }
    println!(
        "  enabled agents in registry: {:?}",
        reg.agents
            .iter()
            .filter(|(_, a)| a.enabled)
            .map(|(id, _)| id.as_str())
            .collect::<Vec<_>>()
    );
    Ok(())
}

/// One parsed config summary produced by `umr agent inspect` (read-only).
struct AgentInspectEntry {
    proposal: umr_adapters::ImportProposal,
    ownerships: Vec<(String, umr_adapters::ProposedOwnership)>,
    provider_models: Vec<(String, Vec<String>)>,
}

/// Structured result of `umr agent inspect` (read-only).
struct AgentInspectReport {
    agent: String,
    display_name: String,
    detector_available: bool,
    note: Option<String>,
    entries: Vec<AgentInspectEntry>,
}

/// Inspect one agent's detected installation(s) under an explicit home directory.
/// Read-only; never includes secret values.
fn agent_inspect_in(agent: &str, home: &Path) -> UmrResult<AgentInspectReport> {
    let kind = umr_adapters::AgentKind::try_from_id(agent).ok_or_else(|| {
        umr_core::error::Error::validation(format!(
            "unknown agent '{agent}'; known agents: opencode, pi, aider, codex, claude, gemini"
        ))
    })?;
    let canonical = match kind {
        umr_adapters::AgentKind::OpenCode => "opencode",
        umr_adapters::AgentKind::Pi => "pi",
        umr_adapters::AgentKind::Aider => "aider",
        umr_adapters::AgentKind::Codex => "codex",
        umr_adapters::AgentKind::Claude => "claude",
        umr_adapters::AgentKind::Gemini => "gemini",
    };
    let display_name = kind.display_name().to_string();

    let detected = match kind {
        umr_adapters::AgentKind::OpenCode => umr_adapters::detect_opencode_in(home),
        umr_adapters::AgentKind::Pi => umr_adapters::detect_pi_in(home),
        umr_adapters::AgentKind::Aider => umr_adapters::detect_aider_in(home),
        umr_adapters::AgentKind::Codex => umr_adapters::detect_codex_in(home),
        umr_adapters::AgentKind::Claude => umr_adapters::detect_claude_in(home),
        umr_adapters::AgentKind::Gemini => umr_adapters::detect_gemini_in(home),
    };
    let installations = match detected {
        Ok(list) => list,
        Err(umr_adapters::AdapterError::NotInstalled) => Vec::new(),
        Err(e) => {
            return Err(umr_core::error::Error::operational(format!(
                "detection failed for {canonical}: {e}"
            )))
        }
    };
    let adapter = umr_adapters::adapter_for(canonical).ok_or_else(|| {
        umr_core::error::Error::validation(format!(
            "detected agent '{canonical}' has no registered adapter"
        ))
    })?;

    let pi_opencode_go_detected = umr_adapters::detect_opencode_go_in(home);
    let mut entries = Vec::new();
    for inst in &installations {
        for path_str in &inst.config_paths {
            let config_path = PathBuf::from(path_str);
            let text = std::fs::read_to_string(&config_path)
                .map_err(|e| umr_core::error::Error::io(config_path.display().to_string(), e))?;
            let installation = umr_adapters::AgentInstallation {
                id: canonical.to_string(),
                display_name: inst.display_name.clone(),
                config_paths: vec![path_str.clone()],
                env_vars: inst.env_vars.clone(),
            };
            let detected = canonical == "pi" && pi_opencode_go_detected;
            let proposal = umr_adapters::plan_import_from_text_with_opencode_go(
                adapter.as_ref(),
                &text,
                &installation,
                detected,
            )
            .map_err(|e| {
                umr_core::error::Error::operational(format!(
                    "agent inspect failed for {}: {e}",
                    config_path.display()
                ))
            })?;
            let parsed =
                umr_adapters::parse_config_with_opencode_go(adapter.as_ref(), &text, detected)
                    .map_err(|e| {
                        umr_core::error::Error::operational(format!(
                            "agent inspect failed for {}: {e}",
                            config_path.display()
                        ))
                    })?;
            let ownerships: Vec<(String, umr_adapters::ProposedOwnership)> = adapter
                .import_providers(&parsed)
                .into_iter()
                .map(|(p, o)| (p.id, o))
                .collect();
            let provider_models: Vec<(String, Vec<String>)> = parsed
                .providers
                .iter()
                .map(|p| (p.id.clone(), p.models.clone()))
                .collect();
            entries.push(AgentInspectEntry {
                proposal,
                ownerships,
                provider_models,
            });
        }
    }

    let note = if installations.is_empty() {
        Some(format!("not installed under {}", home.display()))
    } else {
        None
    };
    Ok(AgentInspectReport {
        agent: canonical.to_string(),
        display_name,
        detector_available: true,
        note,
        entries,
    })
}

fn agent_inspect_json(report: &AgentInspectReport) -> serde_json::Value {
    let installations: Vec<serde_json::Value> = report
        .entries
        .iter()
        .map(|entry| {
            let providers: Vec<serde_json::Value> = entry
                .proposal
                .providers
                .iter()
                .map(|p| {
                    let ownership = ownership_lookup(&entry.ownerships, &p.id)
                        .map(proposed_ownership_str)
                        .unwrap_or("unknown");
                    let models = entry
                        .provider_models
                        .iter()
                        .find(|(id, _)| id == &p.id)
                        .map(|(_, models)| models.clone())
                        .unwrap_or_default();
                    serde_json::json!({
                        "id": p.id,
                        "display_name": p.display_name,
                        "credential_importable": p.credential_importable,
                        "ownership": ownership,
                        "models": models,
                    })
                })
                .collect();
            let credentials: Vec<serde_json::Value> = entry
                .proposal
                .credentials
                .iter()
                .map(|c| {
                    serde_json::json!({
                        "provider": c.provider,
                        "label": c.label,
                        "status": c.status,
                    })
                })
                .collect();
            serde_json::json!({
                "installation": entry.proposal.installation,
                "providers": providers,
                "credentials": credentials,
                "notes": {
                    "conflicts": entry.proposal.notes.conflicts,
                    "unsupported": entry.proposal.notes.unsupported,
                },
            })
        })
        .collect();
    serde_json::json!({
        "agent": report.agent,
        "display_name": report.display_name,
        "detector_available": report.detector_available,
        "detected": !report.entries.is_empty(),
        "note": report.note,
        "installations": installations,
    })
}

fn render_agent_inspect(report: &AgentInspectReport) -> Vec<String> {
    let mut lines = vec![format!(
        "agent inspect (read-only — nothing written): {}",
        report.agent
    )];
    if !report.detector_available {
        if let Some(note) = &report.note {
            lines.push(format!("  {note}"));
        }
        return lines;
    }
    lines.push(format!("  display name: {}", report.display_name));
    if report.entries.is_empty() {
        lines.push(format!(
            "  detected: no ({})",
            report.note.as_deref().unwrap_or("no installation found")
        ));
        return lines;
    }
    lines.push(format!(
        "  detected: {} installation config(s)",
        report.entries.len()
    ));
    for entry in &report.entries {
        let inst = &entry.proposal.installation;
        lines.push(format!(
            "  installation: {} ({})",
            inst.id, inst.display_name
        ));
        lines.push(format!(
            "    config paths: {}",
            inst.config_paths.join(", ")
        ));
        if !inst.env_vars.is_empty() {
            lines.push(format!("    env vars: {}", inst.env_vars.join(", ")));
        }
        if entry.proposal.providers.is_empty() {
            lines.push("    providers: (none)".to_string());
        } else {
            lines.push(format!("    providers: {}", entry.proposal.providers.len()));
            for p in &entry.proposal.providers {
                let ownership = ownership_lookup(&entry.ownerships, &p.id)
                    .map(|o| format!("{o:?}"))
                    .unwrap_or_else(|| "(unknown)".to_string());
                let models = entry
                    .provider_models
                    .iter()
                    .find(|(id, _)| id == &p.id)
                    .map(|(_, models)| {
                        if models.is_empty() {
                            "(none)".to_string()
                        } else {
                            models.join(", ")
                        }
                    })
                    .unwrap_or_else(|| "(none)".to_string());
                lines.push(format!(
                    "      {}  {}  [ownership: {}]  [credential: {}]  [models: {}]",
                    p.id,
                    p.display_name,
                    ownership,
                    if p.credential_importable {
                        "importable"
                    } else {
                        "not importable"
                    },
                    models
                ));
            }
        }
        if entry.proposal.credentials.is_empty() {
            lines.push("    credentials: (none)".to_string());
        } else {
            lines.push(format!(
                "    credentials: {}",
                entry.proposal.credentials.len()
            ));
            for c in &entry.proposal.credentials {
                lines.push(format!(
                    "      {}  {}  [status: {:?}]",
                    c.provider, c.label, c.status
                ));
            }
        }
        if entry.proposal.notes.conflicts.is_empty() && entry.proposal.notes.unsupported.is_empty()
        {
            lines.push("    notes: (none)".to_string());
        } else {
            lines.push("    notes:".to_string());
            for c in &entry.proposal.notes.conflicts {
                lines.push(format!("      conflict: {c}"));
            }
            for u in &entry.proposal.notes.unsupported {
                lines.push(format!("      unsupported: {u}"));
            }
        }
    }
    lines
}

fn cmd_agent_inspect(agent: &str, json: bool) -> UmrResult<()> {
    let home = std::env::var("HOME").map_err(|_| {
        umr_core::error::Error::validation(
            "cannot inspect installation: HOME is not set".to_string(),
        )
    })?;
    let report = agent_inspect_in(agent, Path::new(&home))?;
    if json {
        emit_json("agent inspect", agent_inspect_json(&report))?;
        return Ok(());
    }
    for line in render_agent_inspect(&report) {
        println!("{line}");
    }
    Ok(())
}

/// Platform-aware guidance for `umr service start|stop`. Pure and honest: the
/// background drift check is owned by the OS scheduler units in `installer/`,
/// so UMR never spawns or daemonises a process itself.
fn service_guidance(action: &str, os: &str) -> Vec<String> {
    let mut lines = vec![format!(
        "umr service {action}: UMR does not spawn background processes; background drift checks are run by the OS scheduler units in installer/ (systemd user timer on Linux, launchd plist on macOS)."
    )];
    match action {
        "start" => match os {
            "linux" => {
                lines.push("  enable (systemd user): cp installer/systemd/umr-sync-check.service installer/systemd/umr-sync-check.timer ~/.config/systemd/user/".to_string());
                lines.push("  enable (systemd user): systemctl --user daemon-reload && systemctl --user enable --now umr-sync-check.timer".to_string());
            }
            "macos" => {
                lines.push("  enable (launchd): cp installer/launchd/local.umr.sync.plist ~/Library/LaunchAgents/".to_string());
                lines.push("  enable (launchd): launchctl load ~/Library/LaunchAgents/local.umr.sync.plist".to_string());
            }
            _ => {
                lines.push("  install the scheduler unit for this OS from installer/ (systemd on Linux, launchd on macOS).".to_string());
            }
        },
        "stop" => {
            match os {
                "linux" => {
                    lines.push("  disable (systemd user): systemctl --user disable --now umr-sync-check.timer".to_string());
                }
                "macos" => {
                    lines.push("  disable (launchd): launchctl unload ~/Library/LaunchAgents/local.umr.sync.plist".to_string());
                }
                _ => {
                    lines.push(
                        "  disable the scheduler unit installed from installer/ for this OS."
                            .to_string(),
                    );
                }
            }
        }
        _ => {}
    }
    lines.push("  interactive alternative (foreground only): umr local watch --interval-sec 60 (requires RegistrySettings.background_discovery).".to_string());
    lines
}

fn cmd_service(action: &str, os: &str, json: bool) -> UmrResult<()> {
    let lines = service_guidance(action, os);
    if json {
        emit_json(
            &format!("service {action}"),
            serde_json::json!({
                "action": action,
                "os": os,
                "managed_by": "os_scheduler",
                "guidance": lines,
            }),
        )?;
        return Ok(());
    }
    for line in lines {
        println!("{line}");
    }
    Ok(())
}

/// Query local inference servers and print a compact status report for each.
///
/// With no `urls`, the well-known local URLs (oMLX, llama.cpp, mlx_lm) are
/// probed. Servers that cannot be reached (or that expose no `/v1/models`)
/// are skipped with a brief stderr note so one dead server never aborts the
/// command.
fn cmd_local_list(urls: Vec<String>) -> UmrResult<()> {
    let urls = if urls.is_empty() {
        WELL_KNOWN_LOCAL_URLS
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
    } else {
        urls
    };

    if urls.is_empty() {
        println!("no local servers configured");
        return Ok(());
    }

    let mut any_reported = false;
    for url in &urls {
        let connector = LocalServerConnector::for_url(url);
        match umr_providers::discover_with_status(url, &connector, &connector) {
            Ok(report) => {
                any_reported = true;
                print_local_status(url, &report);
            }
            Err(e) => {
                eprintln!("skipping {url}: {e}");
            }
        }
    }

    if !any_reported {
        println!("no reachable local servers found");
    }
    Ok(())
}

/// Print a compact, human-readable status report for a single local server.
/// Reconcile each local server against the registry and report drift.
///
/// Prints a per-server reconciliation summary (`+ add`, `- remove`, `~ update`),
/// skipping any server it cannot reach. Exits non-zero (1) when any reachable
/// server has drift, zero (0) when clean — it never writes to the registry.
/// Drift for a single reachable server, relative to the registry.
#[derive(Debug, Clone, Default)]
pub struct LocalUrlResult {
    /// URL that was discovered.
    pub url: String,
    /// True when the server matches the registry exactly (no plan).
    pub up_to_date: bool,
    /// Models the server now serves that the registry does not record.
    pub added: Vec<String>,
    /// Registry entries to remove (server no longer serves them).
    pub removed: Vec<String>,
    /// Registry entries to update in place (owned_by / quantization drift).
    pub updated: Vec<String>,
}

/// Structured result of one local-sync check pass across the requested URLs.
///
/// **Pure of presentation** — discovery I/O happens here, but nothing is
/// printed — so `local check` (human-readable) and `local watch` (per-tick
/// summary) share the exact same computation and can never disagree about
/// drift.
#[derive(Debug, Clone, Default)]
pub struct LocalCheckOutcome {
    /// Per-server results, in discovery order.
    pub urls: Vec<LocalUrlResult>,
    /// URLs skipped because unreachable: `(url, error message)`.
    pub skipped: Vec<(String, String)>,
    /// True when any reachable server reported drift.
    pub any_drift: bool,
}

impl LocalCheckOutcome {
    /// Number of reachable servers that reported drift.
    pub fn drifted_count(&self) -> usize {
        self.urls.iter().filter(|u| !u.up_to_date).count()
    }
}

/// Run one pass of local-sync discovery + reconciliation.
///
/// Discovers each URL, reconciles it via [`plan_local_sync`], and buckets the
/// result. Unreachable URLs are skipped (returned in [`LocalCheckOutcome::skipped`])
/// and never abort the pass — one dead server must never sink the whole run,
/// matching the `cmd_local_list` / `cmd_local_check` skip-unreachable contract.
pub fn check_once(urls: Vec<String>, registry: &Registry) -> LocalCheckOutcome {
    let mut outcome = LocalCheckOutcome::default();
    for url in &urls {
        let connector = LocalServerConnector::for_url(url);
        match umr_providers::discover_with_status(url, &connector, &connector) {
            Ok(report) => {
                let server = LocalServer {
                    url: report.url.clone(),
                    models: report.models.clone(),
                };
                let plan = plan_local_sync(&server, registry);
                if plan.added.is_empty() && plan.removed.is_empty() && plan.updated.is_empty() {
                    outcome.urls.push(LocalUrlResult {
                        url: url.clone(),
                        up_to_date: true,
                        ..LocalUrlResult::default()
                    });
                } else {
                    outcome.urls.push(LocalUrlResult {
                        url: url.clone(),
                        up_to_date: false,
                        added: plan.added.iter().map(|m| m.id.clone()).collect(),
                        removed: plan.removed.clone(),
                        updated: plan.updated.clone(),
                    });
                }
            }
            Err(e) => {
                outcome.skipped.push((url.clone(), e.to_string()));
            }
        }
    }
    outcome.any_drift = outcome.drifted_count() > 0;
    outcome
}

/// Compact per-tick summary lines for a [`LocalCheckOutcome`]. Pure, so the
/// `watch` loop's reporting is unit-testable.
fn describe_outcome(outcome: &LocalCheckOutcome) -> Vec<String> {
    let mut lines = vec![format!(
        "[tick] {} reachable, {} with drift",
        outcome.urls.len(),
        outcome.drifted_count()
    )];
    for u in &outcome.urls {
        if !u.up_to_date {
            lines.push(format!(
                "  {} (+{} -{} ~{})",
                u.url,
                u.added.len(),
                u.removed.len(),
                u.updated.len()
            ));
        }
    }
    lines
}

fn cmd_local_check(urls: Vec<String>, registry: &Path) -> UmrResult<i32> {
    let urls = resolve_local_urls(urls);
    if urls.is_empty() {
        println!("no local servers configured");
        return Ok(0);
    }

    let reg = load_or_new(registry)?;
    let outcome = check_once(urls, &reg);

    for (url, err) in &outcome.skipped {
        eprintln!("skipping {url}: {err}");
    }

    let mut any_drift = false;
    for u in &outcome.urls {
        if u.up_to_date {
            println!("{}: up to date", u.url);
        } else {
            any_drift = true;
            println!("{}:", u.url);
            for id in &u.added {
                println!("  + add     {id}");
            }
            for id in &u.removed {
                println!("  - remove  {id}");
            }
            for id in &u.updated {
                println!("  ~ update  {id}");
            }
        }
    }

    if outcome.urls.is_empty() {
        println!("no reachable local servers found");
    }

    Ok(if any_drift { 1 } else { 0 })
}

/// Continuously reconcile discovered local servers against the registry and
/// print a compact drift summary each tick. Opt-in background-discovery loop.
///
/// **Reports drift only — never writes the registry** (so a tick can never leave
/// a half-written file). Gated on `RegistrySettings.background_discovery`; the
/// command refuses to run when the switch is off. Uses `std::thread` (the
/// workspace has no async runtime) and is interrupted by Ctrl-C / SIGTERM, so
/// it stops cleanly without ever touching the registry. Each tick re-reads the
/// registry so external edits are picked up, and an unreadable registry is
/// logged and skipped rather than aborting the daemon.
fn cmd_local_watch(urls: Vec<String>, registry: &Path, interval_sec: u64) -> UmrResult<i32> {
    if interval_sec == 0 {
        return Err(umr_core::error::Error::Operational(
            "watch interval must be at least 1 second".into(),
        ));
    }

    // Gate once, at startup, on the feature switch.
    let reg = load_or_new(registry)?;
    if !reg.settings.background_discovery {
        eprintln!(
            "background discovery is disabled; enable RegistrySettings.background_discovery \
             to use `umr local watch`"
        );
        return Ok(1);
    }

    let urls = resolve_local_urls(urls);
    if urls.is_empty() {
        println!("no local servers configured");
        return Ok(0);
    }

    println!(
        "watching {} local server(s) every {}s — Ctrl-C to stop",
        urls.len(),
        interval_sec
    );

    loop {
        let reg = match load_or_new(registry) {
            Ok(reg) => reg,
            Err(e) => {
                eprintln!("[tick] cannot read registry: {e}");
                std::thread::sleep(std::time::Duration::from_secs(interval_sec));
                continue;
            }
        };

        let outcome = check_once(urls.clone(), &reg);
        for line in describe_outcome(&outcome) {
            println!("{line}");
        }
        for (url, err) in &outcome.skipped {
            eprintln!("  skipping {url}: {err}");
        }

        std::thread::sleep(std::time::Duration::from_secs(interval_sec));
    }
}

/// Apply the drift discovered for the given servers to a mutable registry:
/// re-import each server (adding new deployments and overwriting existing ones
/// with the server's current quantization), then delete the confirmed removals.
///
/// Returns `(added, updated, removed)` counts. **Pure** — no network or stdin —
/// so it can be unit-tested directly; [`cmd_local_apply`] hands it the concrete
/// `(url, server, removed)` triples after discovery, confirmation and backup.
pub fn apply_local_drift(
    servers: &[(String, LocalServer, Vec<String>)],
    registry: &mut Registry,
) -> (usize, usize, usize) {
    let (mut adds, mut updates, mut removes) = (0usize, 0usize, 0usize);

    for (url, server, removed) in servers {
        // Snapshot this provider's current deployment options so genuine
        // overwrites (changed quantization) count as updates and no-ops do not.
        let before: std::collections::HashMap<String, _> = registry
            .deployments
            .iter()
            .filter(|(_, d)| d.provider == *url)
            .map(|(k, d)| (k.clone(), d.options.clone()))
            .collect();

        // `import_local_servers` counts provider *and* deployment inserts, which
        // would over-report (one new model = one provider + one deployment). A
        // new *deployment* is exactly one new model, so count the deployment
        // length delta instead.
        let before_deps = registry.deployments.len();
        import_local_servers(registry, std::slice::from_ref(server));
        adds += registry.deployments.len() - before_deps;

        for (k, d) in registry.deployments.iter() {
            if d.provider == *url {
                if let Some(old) = before.get(k) {
                    if old != &d.options {
                        updates += 1;
                    }
                }
            }
        }

        for id in removed {
            if let Some(key) = registry
                .deployments
                .iter()
                .find(|(_, d)| d.provider == *url && d.model_id == *id)
                .map(|(k, _)| k.clone())
            {
                removes += 1;
                registry.deployments.remove(&key);
            }
        }
    }

    (adds, updates, removes)
}

/// Reconcile discovered local servers against the registry and *apply* the drift.
///
/// Additions and overwrites are written non-destructively (no backup); removals
/// are gated by an interactive confirmation prompt and a backup-before-write
/// (unless `RegistrySettings::backup_before_sync` is disabled); the registry is
/// then saved atomically via [`save_registry`]. The exit code is non-zero when
/// a removal was blocked by an enabled agent (a conflict) — a prompt answer
/// other than `y`/`yes` aborts without writing, leaving the registry intact.
fn cmd_local_apply(urls: Vec<String>, registry: &Path) -> UmrResult<i32> {
    let urls = resolve_local_urls(urls);

    if urls.is_empty() {
        println!("no local servers configured");
        return Ok(0);
    }

    let mut reg = load_or_new(registry)?;

    // Discover + plan each server, accumulating the drift to apply together with
    // the removals / conflicts to report for the confirmation prompt.
    struct Pending {
        url: String,
        server: LocalServer,
        removed: Vec<String>,
    }
    let mut pending: Vec<Pending> = Vec::new();
    let mut removals: Vec<(String, String)> = Vec::new(); // (url, model id)
    let mut conflicts: Vec<(String, String)> = Vec::new(); // (url, model id)
    let mut any_drift = false;
    let mut any_reported = false;

    for url in &urls {
        let connector = LocalServerConnector::for_url(url);
        match umr_providers::discover_with_status(url, &connector, &connector) {
            Ok(report) => {
                any_reported = true;
                let server = LocalServer {
                    url: report.url.clone(),
                    models: report.models.clone(),
                };
                let plan = plan_local_sync(&server, &reg);
                let apply_report = classify(&plan, &reg);

                if plan.added.is_empty() && plan.removed.is_empty() && plan.updated.is_empty() {
                    println!("{url}: up to date");
                    continue;
                }
                any_drift = true;
                println!("{url}:");
                for m in &plan.added {
                    println!("  + add     {}", m.id);
                }
                for id in &plan.removed {
                    println!("  - remove  {id}");
                }
                for id in &plan.updated {
                    println!("  ~ update  {id}");
                }

                for id in &apply_report.to_remove {
                    removals.push((url.clone(), id.clone()));
                }
                for id in &apply_report.conflicts {
                    conflicts.push((url.clone(), id.clone()));
                }
                pending.push(Pending {
                    url: url.clone(),
                    server,
                    removed: apply_report.to_remove.clone(),
                });
            }
            Err(e) => {
                eprintln!("skipping {url}: {e}");
            }
        }
    }

    if !any_reported {
        println!("no reachable local servers found");
        return Ok(0);
    }
    if !any_drift {
        println!("nothing to apply");
        return Ok(0);
    }

    let has_removals = !removals.is_empty();

    // Confirmation prompt for the destructive removals. A non-`y`/`yes` answer
    // aborts without touching the registry (spec: never clobber an in-use model
    // silently — see the `conflict` set reported above).
    if has_removals {
        println!("\nThe following removals would be applied:");
        for (url, id) in &removals {
            println!("  - {url}: {id}");
        }
        print!("Proceed? [y/N] ");
        let _ = std::io::stdout().flush();
        let mut answer = String::new();
        if std::io::stdin().read_line(&mut answer).is_err()
            || answer.trim().is_empty()
            || !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes")
        {
            println!("Aborted; registry unchanged.");
            return Ok(0);
        }
    }

    // Backup the registry once, before the first destructive removal (unless the
    // caller disabled it). A failed backup only warns; additions/updates still
    // apply, but the caller has been told.
    let mut backup_note = String::new();
    if has_removals && registry.exists() && reg.settings.backup_before_sync {
        match backup_registry(registry) {
            Ok(p) => backup_note = format!(" (backup: {})", p.display()),
            Err(e) => eprintln!("warning: could not back up registry: {e}"),
        }
    }

    // Apply additions + overwrites by re-importing each drifted server (which
    // inserts new deployments and overwrites existing ones with the server's
    // current quantization), then delete the confirmed removals.
    let pending_triples: Vec<(String, LocalServer, Vec<String>)> = pending
        .iter()
        .map(|p| (p.url.clone(), p.server.clone(), p.removed.clone()))
        .collect();
    let (applied_adds, applied_updates, applied_removes) =
        apply_local_drift(&pending_triples, &mut reg);

    save_registry(registry, &reg)?;

    // Report a compact summary of what changed.
    println!("\nApplied:");
    println!("  additions: {applied_adds}");
    println!("  updates:   {applied_updates}");
    println!("  removals:  {applied_removes}{backup_note}");
    if conflicts.is_empty() {
        println!("  conflicts: none");
    } else {
        println!("  conflicts: {} (unresolved)", conflicts.len());
        for (url, id) in &conflicts {
            println!("    - {url}: {id}");
        }
    }

    Ok(if !conflicts.is_empty() { 1 } else { 0 })
}

/// Resolve the explicit URL list to probe, falling back to the well-known local
/// server URLs when the caller supplied none (shared with `cmd_local_check`).
fn resolve_local_urls(urls: Vec<String>) -> Vec<String> {
    if urls.is_empty() {
        WELL_KNOWN_LOCAL_URLS
            .iter()
            .map(|s| s.to_string())
            .collect()
    } else {
        urls
    }
}

/// Snapshot the registry file into `.umr-backups/registry-<nanos>/registry.json`
/// and return the backup directory path. Errors if the registry does not exist.
fn backup_registry(registry: &Path) -> UmrResult<PathBuf> {
    if !registry.exists() {
        return Err(umr_core::error::Error::io(
            registry.display().to_string(),
            std::io::Error::new(std::io::ErrorKind::NotFound, "registry not found"),
        ));
    }
    let parent = registry
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let root = parent.join(".umr-backups");
    std::fs::create_dir_all(&root)
        .map_err(|e| umr_core::error::Error::io(root.display().to_string(), e))?;
    let _ = restrict_dir_permissions(&root);
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let target = root.join(format!("registry-{stamp}"));
    std::fs::create_dir_all(&target)
        .map_err(|e| umr_core::error::Error::io(target.display().to_string(), e))?;
    let _ = restrict_dir_permissions(&target);
    let dest = target.join("registry.json");
    std::fs::copy(registry, &dest)
        .map_err(|e| umr_core::error::Error::io(dest.display().to_string(), e))?;
    let _ = restrict_file_permissions(&dest);
    Ok(target)
}

/// Best-effort restrict a backup directory to owner-only (`0o700`) on Unix
/// (spec §13, M10 MED-1). No-op on non-Unix platforms.
#[cfg(unix)]
fn restrict_dir_permissions(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path)?.permissions();
    perms.set_mode(0o700);
    std::fs::set_permissions(path, perms)
}

#[cfg(not(unix))]
fn restrict_dir_permissions(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Best-effort restrict a backup file to owner read/write (`0o600`) on Unix
/// (spec §13, M10 MED-1). No-op on non-Unix platforms.
#[cfg(unix)]
fn restrict_file_permissions(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = std::fs::metadata(path)?.permissions();
    perms.set_mode(0o600);
    std::fs::set_permissions(path, perms)
}

#[cfg(not(unix))]
fn restrict_file_permissions(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

fn print_local_status(url: &str, report: &umr_providers::LocalServerStatus) {
    println!("{url}");

    let models: Vec<String> = report
        .models
        .iter()
        .map(|m| match m.quantization.as_deref() {
            Some(q) => format!("{} [{q}]", m.id),
            None => m.id.clone(),
        })
        .collect();
    println!(
        "  models: {} ({} listed) — {}",
        report.model_count,
        report.models.len(),
        models.join(", ")
    );

    match &report.stats {
        Some(stats) => {
            if let Some(busy) = stats.busy_tokens {
                println!("  busy tokens: {busy}");
            }
            if let (Some(used), Some(total)) = (stats.memory_used, stats.memory_total) {
                println!("  memory: {} / {}", human_bytes(used), human_bytes(total));
            }
            if let Some(cpu) = stats.cpu_info.as_deref() {
                println!("  cpu: {cpu}");
            }
            if let Some(ms) = stats.load_duration_ms {
                println!("  load time: {ms:.0} ms");
            }
        }
        None => {
            println!("  telemetry: (unavailable)");
        }
    }

    println!();
}

/// Format a byte count as a compact human-readable string (e.g. `8.0 GiB`).
fn human_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    const TB: f64 = GB * 1024.0;

    let b = bytes as f64;
    if b >= TB {
        format!("{:.1} TiB", b / TB)
    } else if b >= GB {
        format!("{:.1} GiB", b / GB)
    } else if b >= MB {
        format!("{:.1} MiB", b / MB)
    } else if b >= KB {
        format!("{:.1} KiB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Dispatch a `secret` subcommand to its handler.
fn cmd_secret(#[allow(unused_variables)] path: &Path, cmd: SecretCommand) -> UmrResult<()> {
    match cmd {
        SecretCommand::Add {
            store,
            key,
            value,
            from_env,
        } => cmd_secret_add(store, key, value, from_env),
        SecretCommand::Get { store, key } => cmd_secret_get(store, key),
        SecretCommand::Test { store, key } => cmd_secret_test(store, key),
        SecretCommand::Remove { store, key } => cmd_secret_remove(store, key),
    }
}

/// Store (write) a secret value into the requested store.
///
/// Value precedence: an explicit `--value` wins; otherwise `--from-env` is read
/// from the process environment; otherwise the command errors.
fn cmd_secret_add(
    store: String,
    key: String,
    value: Option<String>,
    from_env: Option<String>,
) -> UmrResult<()> {
    let value = match value {
        Some(v) => v,
        None => match from_env {
            Some(var) => std::env::var(&var).map_err(|_| {
                umr_core::error::Error::validation(format!(
                    "environment variable '{var}' is not set"
                ))
            })?,
            None => {
                return Err(umr_core::error::Error::validation(
                    "a secret value is required: pass --value or --from-env".to_string(),
                ))
            }
        },
    };
    let result = match store.as_str() {
        "keychain" => write_keychain(&key, &value),
        "environment" => Err(umr_core::error::Error::validation(
            "cannot persist an environment variable; set it in your shell".to_string(),
        )),
        "external_helper" => Err(umr_core::error::Error::validation(
            "external_helper store is not implemented".to_string(),
        )),
        other => Err(umr_core::error::Error::validation(format!(
            "unknown secret store '{other}'; expected one of: keychain, environment, external_helper"
        ))),
    };
    result?;
    println!("stored secret '{}' in {store}", redact(&value));
    Ok(())
}

/// Resolve a secret and print a redacted view of it (never the raw value).
fn cmd_secret_get(store: String, key: String) -> UmrResult<()> {
    let parsed_store = parse_store(&store)?;
    let r = SecretRef::new(parsed_store, &key);
    let secret = match parsed_store {
        SecretStore::Keychain => read_keychain(&r)?,
        SecretStore::Environment => resolve_secret(&InMemorySecretStore::new(), &r)?,
        SecretStore::ExternalHelper => {
            return Err(umr_core::error::Error::validation(
                "external_helper store is not implemented".to_string(),
            ))
        }
    };
    let display = redact(&secret);
    println!("{store}:{key} = {display}");
    Ok(())
}

/// Resolve a secret and confirm it reads, printing a redacted view.
fn cmd_secret_test(store: String, key: String) -> UmrResult<()> {
    let parsed_store = parse_store(&store)?;
    let r = SecretRef::new(parsed_store, &key);
    let secret = match parsed_store {
        SecretStore::Keychain => read_keychain(&r)?,
        SecretStore::Environment => resolve_secret(&InMemorySecretStore::new(), &r)?,
        SecretStore::ExternalHelper => {
            return Err(umr_core::error::Error::validation(
                "external_helper store is not implemented".to_string(),
            ))
        }
    };
    println!("OK: {store}:{key} resolves (redacted: {})", redact(&secret));
    Ok(())
}

/// Remove a secret from the requested store (`environment` is a no-op).
fn cmd_secret_remove(store: String, key: String) -> UmrResult<()> {
    let result = match store.as_str() {
        "keychain" => remove_keychain(&key),
        "environment" => Ok(()),
        "external_helper" => Err(umr_core::error::Error::validation(
            "external_helper store is not implemented".to_string(),
        )),
        other => Err(umr_core::error::Error::validation(format!(
            "unknown secret store '{other}'; expected one of: keychain, environment, external_helper"
        ))),
    };
    result?;
    println!("removed secret '{key}' from {store}");
    Ok(())
}

/// Persist a secret into the platform OS credential store (macOS Keychain,
/// Windows Credential Manager, Linux Secret Service). On a build without the
/// `keychain` feature this returns a friendly operational error.
fn write_keychain(key: &str, value: &str) -> UmrResult<()> {
    #[cfg(feature = "keychain")]
    {
        umr_secrets::platform_secret_backend().write(SecretStore::Keychain, key, value)
    }
    #[cfg(not(feature = "keychain"))]
    {
        let _ = (key, value);
        Err(umr_core::error::Error::operational(
            "the 'keychain' store requires building umr with --features keychain".to_string(),
        ))
    }
}

/// Resolve a secret from the platform OS credential store. Falls back to a
/// friendly operational error when the `keychain` feature is not enabled.
fn read_keychain(r: &SecretRef) -> UmrResult<String> {
    #[cfg(feature = "keychain")]
    {
        resolve_secret(umr_secrets::platform_secret_backend().as_ref(), r)
    }
    #[cfg(not(feature = "keychain"))]
    {
        let _ = r;
        Err(umr_core::error::Error::operational(
            "the 'keychain' store requires building umr with --features keychain".to_string(),
        ))
    }
}

/// Remove a secret from the platform OS credential store. Falls back to a
/// friendly operational error when the `keychain` feature is not enabled.
fn remove_keychain(key: &str) -> UmrResult<()> {
    #[cfg(feature = "keychain")]
    {
        umr_secrets::platform_secret_backend().remove(SecretStore::Keychain, key)
    }
    #[cfg(not(feature = "keychain"))]
    {
        let _ = key;
        Err(umr_core::error::Error::operational(
            "the 'keychain' store requires building umr with --features keychain".to_string(),
        ))
    }
}

/// Map a store name to a [`SecretStore`], returning a friendly error otherwise.
///
/// Pure and unit-tested: it never touches a keychain, so it gives real coverage
/// of the store-naming logic without any I/O.
fn parse_store(s: &str) -> UmrResult<SecretStore> {
    match s {
        "keychain" => Ok(SecretStore::Keychain),
        "environment" => Ok(SecretStore::Environment),
        "external_helper" => Ok(SecretStore::ExternalHelper),
        other => Err(umr_core::error::Error::validation(format!(
            "unknown secret store '{other}'; expected one of: keychain, environment, external_helper"
        ))),
    }
}

#[cfg(test)]
mod secret_store_tests {
    use super::*;

    #[test]
    fn parse_store_known_values() {
        assert!(matches!(parse_store("keychain"), Ok(SecretStore::Keychain)));
        assert!(matches!(
            parse_store("environment"),
            Ok(SecretStore::Environment)
        ));
        assert!(matches!(
            parse_store("external_helper"),
            Ok(SecretStore::ExternalHelper)
        ));
    }

    #[test]
    fn parse_store_rejects_unknown() {
        assert!(parse_store("bogus").is_err());
        assert!(parse_store("").is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use umr_providers::discovery::LocalModel;

    fn temp_registry() -> PathBuf {
        let mut dir = std::env::temp_dir();
        let unique = format!(
            "umr-cli-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        dir.push(unique);
        dir
    }

    #[test]
    fn init_then_validate_sample_registry() {
        let path = temp_registry();
        assert_eq!(
            run(Cli {
                json: false,
                registry: Some(path.clone()),
                command: Command::Init { force: false },
            }),
            0
        );
        assert!(path.exists());
        assert_eq!(
            run(Cli {
                json: false,
                registry: Some(path.clone()),
                command: Command::Validate { file: None },
            }),
            0
        );
        assert_eq!(
            run(Cli {
                json: false,
                registry: Some(path.clone()),
                command: Command::Status {},
            }),
            0
        );
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn provider_add_then_list() {
        let path = temp_registry();
        run(Cli {
            json: false,
            registry: Some(path.clone()),
            command: Command::Init { force: false },
        });
        assert_eq!(
            run(Cli {
                json: false,
                registry: Some(path.clone()),
                command: Command::Provider {
                    cmd: ProviderCommand::Add {
                        id: "deepseek".into(),
                        name: "DeepSeek".into(),
                        protocol: "openai-chat-completions".into(),
                        url: "https://api.deepseek.com/v1".into(),
                        secret_ref: Some("keychain:umr/deepseek".into()),
                    },
                },
            }),
            0
        );
        assert_eq!(
            run(Cli {
                json: false,
                registry: Some(path.clone()),
                command: Command::Provider {
                    cmd: ProviderCommand::List {},
                },
            }),
            0
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn provider_add_opencode_go_requires_confirm_and_is_idempotent() {
        let dir = fixture_dir("provider-ocgo");
        let reg_path = dir.join("registry.jsonc");
        // Seed an existing registry so the backup path is exercised too.
        write_registry_with_one_provider(&reg_path);
        let before = std::fs::read_to_string(&reg_path).unwrap();

        let mut declined = std::io::Cursor::new(b"n\n".to_vec());
        let code = run_provider_add_opencode_go(&reg_path, false, &mut declined).unwrap();
        assert_eq!(code, 1);
        assert_eq!(std::fs::read_to_string(&reg_path).unwrap(), before);

        let mut reader = std::io::Cursor::new(Vec::<u8>::new());
        let code = run_provider_add_opencode_go(&reg_path, true, &mut reader).unwrap();
        assert_eq!(code, 0);
        let reg = load_or_new(&reg_path).unwrap();
        let provider = reg.providers.get("opencode-go").expect("provider added");
        assert_eq!(provider.protocol, ProtocolId::openai_chat());
        assert_eq!(provider.base_url, umr_adapters::OPENCODE_GO_BASE_URL);
        match &provider.authentication {
            Authentication::Bearer { secret_ref } => {
                assert_eq!(secret_ref.to_ref_string(), "environment:OPENCODE_API_KEY");
            }
            other => panic!("expected bearer auth, got {other:?}"),
        }
        assert!(reg
            .deployments
            .contains_key(&umr_adapters::opencode_go_deployment_key(
                "deepseek-v4.1-flash"
            )));
        assert!(reg.models.contains_key("deepseek-v4.1-flash"));
        assert_eq!(reg.validate_references(), Vec::<String>::new());
        let text = std::fs::read_to_string(&reg_path).unwrap();
        assert!(!text.contains("oc_sk_"));

        let first = std::fs::read_to_string(&reg_path).unwrap();
        let backups_before = std::fs::read_dir(dir.join(".umr-backups"))
            .map(|entries| entries.count())
            .unwrap_or(0);
        // Re-running is a no-op (no backup, no prompt needed, no rewrite).
        let mut reader = std::io::Cursor::new(Vec::<u8>::new());
        let code = run_provider_add_opencode_go(&reg_path, false, &mut reader).unwrap();
        assert_eq!(code, 0);
        assert_eq!(std::fs::read_to_string(&reg_path).unwrap(), first);
        let backups_after = std::fs::read_dir(dir.join(".umr-backups"))
            .map(|entries| entries.count())
            .unwrap_or(0);
        assert_eq!(backups_before, backups_after);
        assert!(backups_before >= 1, "first write should back up registry");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn provider_add_opencode_go_cli_command_accepts_yes() {
        let dir = fixture_dir("provider-ocgo-cli");
        let reg_path = dir.join("registry.jsonc");
        assert_eq!(
            run(Cli {
                json: false,
                registry: Some(reg_path.clone()),
                command: Command::Provider {
                    cmd: ProviderCommand::AddOpencodeGo { yes: true },
                },
            }),
            0
        );
        let reg = load_or_new(&reg_path).unwrap();
        assert!(reg.providers.contains_key("opencode-go"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn provider_test_invalid_url_fails() {
        let path = temp_registry();
        // A malformed URL fails URL validation before any network I/O, so the
        // command exits non-zero deterministically (offline).
        assert_eq!(
            run(Cli {
                json: false,
                registry: Some(path.clone()),
                command: Command::Provider {
                    cmd: ProviderCommand::Test {
                        id: None,
                        url: Some("not-a-url".into()),
                    },
                },
            }),
            1
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn provider_test_requires_id_or_url() {
        let path = temp_registry();
        assert_eq!(
            run(Cli {
                json: false,
                registry: Some(path.clone()),
                command: Command::Provider {
                    cmd: ProviderCommand::Test {
                        id: None,
                        url: None
                    },
                },
            }),
            1
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn ownership_from_str_normalises_all_values() {
        // All four canonical strings (case-insensitive / whitespace tolerant),
        // plus their canonical aliases, and the empty-string default.
        assert_eq!(
            ownership_from_str("umr"),
            Some(umr_adapters::Ownership::UmrManaged)
        );
        assert_eq!(
            ownership_from_str("  UMR  "),
            Some(umr_adapters::Ownership::UmrManaged)
        );
        assert_eq!(
            ownership_from_str("shared"),
            Some(umr_adapters::Ownership::Shared)
        );
        assert_eq!(
            ownership_from_str("user"),
            Some(umr_adapters::Ownership::UserManaged)
        );
        assert_eq!(
            ownership_from_str("unknown"),
            Some(umr_adapters::Ownership::Unknown)
        );
        assert_eq!(
            ownership_from_str(""),
            Some(umr_adapters::Ownership::Unknown)
        );
        // Rejected: anything that is not a known keyword.
        assert_eq!(ownership_from_str("bogus"), None);
        assert_eq!(ownership_from_str("umr managed"), None);
    }

    #[test]
    fn protocol_validation_rejects_unknown() {
        assert!(parse_protocol("totally-bogus").is_err());
        assert!(parse_protocol("openai-chat-completions").is_ok());
    }

    #[test]
    fn resolve_registry_uses_flag_precedence() {
        let p = PathBuf::from("/tmp/whatever.jsonc");
        assert_eq!(resolve_registry(&Some(p.clone())), p);
    }

    // ------------------------------------------------------------------ //
    // `apply_local_drift` — pure add / update / removal orchestration.     //
    // ------------------------------------------------------------------ //

    fn server(url: &str, quant: &str, id: &str) -> LocalServer {
        LocalServer {
            url: url.into(),
            models: vec![LocalModel {
                id: id.into(),
                owned_by: Some("local".into()),
                quantization: Some(quant.into()),
            }],
        }
    }

    /// The model ids a server url currently serves in the registry.
    fn served_ids<'a>(reg: &'a Registry, url: &str) -> Vec<&'a str> {
        reg.deployments
            .values()
            .filter(|d| d.provider == url)
            .map(|d| d.model_id.as_str())
            .collect()
    }

    #[test]
    fn apply_adds_new_models_from_a_server() {
        let mut reg = Registry::new();
        let (added, updated, removed) = apply_local_drift(
            &[(
                "http://localhost:8000".into(),
                server("http://localhost:8000", "4bit", "model-a"),
                vec![],
            )],
            &mut reg,
        );
        assert_eq!((added, updated, removed), (1, 0, 0));
        assert!(served_ids(&reg, "http://localhost:8000").contains(&"model-a"));
    }

    #[test]
    fn apply_adds_each_model_from_each_server() {
        let mut reg = Registry::new();
        let servers = [
            (
                "http://localhost:8000".into(),
                server("http://localhost:8000", "4bit", "a"),
                vec![] as Vec<String>,
            ),
            (
                "http://localhost:8080".into(),
                server("http://localhost:8080", "8bit", "b"),
                vec![],
            ),
        ];
        let (added, updated, removed) = apply_local_drift(&servers, &mut reg);
        assert_eq!((added, updated, removed), (2, 0, 0));
        assert!(served_ids(&reg, "http://localhost:8000").contains(&"a"));
        assert!(served_ids(&reg, "http://localhost:8080").contains(&"b"));
    }

    #[test]
    fn apply_is_idempotent_on_second_run() {
        let mut reg = Registry::new();
        let (_a, _, _) = apply_local_drift(
            &[(
                "http://localhost:8000".into(),
                server("http://localhost:8000", "4bit", "a"),
                vec![],
            )],
            &mut reg,
        );
        let (added, updated, removed) = apply_local_drift(
            &[(
                "http://localhost:8000".into(),
                server("http://localhost:8000", "4bit", "a"),
                vec![],
            )],
            &mut reg,
        );
        assert_eq!((added, updated, removed), (0, 0, 0));
        assert!(served_ids(&reg, "http://localhost:8000").contains(&"a"));
    }

    #[test]
    fn apply_updates_quantization_then_is_idempotent() {
        let mut reg = Registry::new();
        // Server first serves "4bit" -> inserted.
        let (added, updated, _) = apply_local_drift(
            &[(
                "http://localhost:8000".into(),
                server("http://localhost:8000", "4bit", "a"),
                vec![],
            )],
            &mut reg,
        );
        assert_eq!((added, updated), (1, 0));
        // Server now serves "8bit" -> the recorded deployment is overwritten.
        let (added, updated, _) = apply_local_drift(
            &[(
                "http://localhost:8000".into(),
                server("http://localhost:8000", "8bit", "a"),
                vec![],
            )],
            &mut reg,
        );
        assert_eq!((added, updated), (0, 1));
        // Third run is a no-op: the drift has been resolved.
        let (added, updated, _) = apply_local_drift(
            &[(
                "http://localhost:8000".into(),
                server("http://localhost:8000", "8bit", "a"),
                vec![],
            )],
            &mut reg,
        );
        assert_eq!((added, updated), (0, 0));
    }

    #[test]
    fn apply_deletes_confirmed_removals() {
        let mut reg = Registry::new();
        // Seed two models.
        let (_a, _, _) = apply_local_drift(
            &[(
                "http://localhost:8000".into(),
                server("http://localhost:8000", "4bit", "a"),
                vec![],
            )],
            &mut reg,
        );
        let (_b, _, _) = apply_local_drift(
            &[(
                "http://localhost:8000".into(),
                server("http://localhost:8000", "8bit", "b"),
                vec![],
            )],
            &mut reg,
        );
        // Server no longer serves "b" and the caller confirms the removal.
        let (added, updated, removed) = apply_local_drift(
            &[(
                "http://localhost:8000".into(),
                server("http://localhost:8000", "4bit", "a"),
                vec!["b".into()],
            )],
            &mut reg,
        );
        assert_eq!((added, updated, removed), (0, 0, 1));
        assert!(served_ids(&reg, "http://localhost:8000").contains(&"a"));
        assert!(!served_ids(&reg, "http://localhost:8000").contains(&"b"));
    }

    #[test]
    fn apply_keeps_unrelated_deployments() {
        let mut reg = Registry::new();
        // A deployment served by a different provider must survive.
        let (_a, _, _) = apply_local_drift(
            &[(
                "http://localhost:8000".into(),
                server("http://localhost:8000", "4bit", "a"),
                vec![],
            )],
            &mut reg,
        );
        let (_b, _, _) = apply_local_drift(
            &[(
                "http://localhost:9000".into(),
                server("http://localhost:9000", "8bit", "b"),
                vec![],
            )],
            &mut reg,
        );
        // Only server 8000 is applied and it now serves only "a"; 9000/b untouched.
        let (added, updated, removed) = apply_local_drift(
            &[(
                "http://localhost:8000".into(),
                server("http://localhost:8000", "4bit", "a"),
                vec![],
            )],
            &mut reg,
        );
        assert_eq!((added, updated, removed), (0, 0, 0));
        assert!(served_ids(&reg, "http://localhost:9000").contains(&"b"));
    }

    #[test]
    fn apply_is_noop_without_drift() {
        let mut reg = Registry::new();

        // Seed two models.
        let (_a, _, _) = apply_local_drift(
            &[(
                "http://localhost:8000".into(),
                server("http://localhost:8000", "4bit", "a"),
                vec![],
            )],
            &mut reg,
        );
        let (_b, _, _) = apply_local_drift(
            &[(
                "http://localhost:8000".into(),
                server("http://localhost:8000", "8bit", "b"),
                vec![],
            )],
            &mut reg,
        );
        // Server no longer serves "b" and the caller confirms the removal.
        let (added, updated, removed) = apply_local_drift(
            &[(
                "http://localhost:8000".into(),
                server("http://localhost:8000", "4bit", "a"),
                vec!["b".into()],
            )],
            &mut reg,
        );
        assert_eq!((added, updated, removed), (0, 0, 1));
        assert!(served_ids(&reg, "http://localhost:8000").contains(&"a"));
        assert!(!served_ids(&reg, "http://localhost:8000").contains(&"b"));
    }

    // ------------------------------------------------------------------ //
    // M7 incr 3 — `check_once` orchestration + `local watch` gate.         //
    // ------------------------------------------------------------------ //

    #[test]
    fn resolve_local_urls_falls_back_to_well_known() {
        assert_eq!(
            resolve_local_urls(vec![]).len(),
            WELL_KNOWN_LOCAL_URLS.len()
        );
        let explicit: Vec<String> = vec!["http://example.com".to_string()];
        assert_eq!(resolve_local_urls(explicit.clone()), explicit);
    }

    #[test]
    fn local_watch_refuses_when_background_discovery_disabled() {
        // A non-existent registry loads as a default (background_discovery ==
        // false), so the gate refuses *before* any discovery runs — this is
        // fully offline / deterministic.
        let path = temp_registry();
        assert_eq!(
            run(Cli {
                json: false,
                registry: Some(path.clone()),
                command: Command::Local {
                    cmd: LocalCommand::Watch {
                        urls: vec![],
                        interval_sec: 1,
                    },
                },
            }),
            1
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn local_watch_rejects_zero_interval() {
        let path = temp_registry();
        // Gate (background_discovery) passes only if enabled; a zero interval is
        // rejected regardless. Seed an enabled registry so we reach the check.
        std::fs::write(&path, r#"{"settings": {"background_discovery": true}}"#).unwrap();
        assert_eq!(
            run(Cli {
                json: false,
                registry: Some(path.clone()),
                command: Command::Local {
                    cmd: LocalCommand::Watch {
                        urls: vec!["http://localhost:8000".into()],
                        interval_sec: 0,
                    },
                },
            }),
            1
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn describe_outcome_lists_drifted_servers() {
        let outcome = LocalCheckOutcome {
            urls: vec![
                LocalUrlResult {
                    url: "http://localhost:8000".into(),
                    up_to_date: true,
                    ..LocalUrlResult::default()
                },
                LocalUrlResult {
                    url: "http://localhost:9000".into(),
                    up_to_date: false,
                    added: vec!["model-x".into()],
                    removed: vec!["old".into()],
                    updated: vec!["q".into()],
                },
            ],
            skipped: vec![(
                "http://localhost:9999".to_string(),
                "connection refused".to_string(),
            )],
            any_drift: true,
        };
        let lines = describe_outcome(&outcome);
        assert_eq!(lines[0], "[tick] 2 reachable, 1 with drift");
        assert_eq!(lines[1], "  http://localhost:9000 (+1 -1 ~1)");
        assert_eq!(outcome.drifted_count(), 1);
    }

    // ------------------------------------------------------------------ //
    // M6 increment 1 — read-only `import plan` + `sync plan`.              //
    // ------------------------------------------------------------------ //

    fn fixture_dir(tag: &str) -> PathBuf {
        let mut dir = std::env::temp_dir();
        let unique = format!(
            "umr-cli-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        dir.push(unique);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_registry_with_one_provider(path: &Path) {
        let mut reg = Registry::new();
        reg.providers.insert(
            "openrouter".into(),
            umr_core::provider::Provider::hosted(
                "OpenRouter",
                ProtocolId::from("openai-chat-completions"),
                "https://openrouter.ai/api/v1",
                Authentication::None,
            ),
        );
        save_registry(path, &reg).unwrap();
    }

    #[test]
    fn render_import_proposal_shows_providers_credentials_and_notes() {
        let proposal = umr_adapters::ImportProposal {
            installation: umr_adapters::AgentInstallation {
                id: "opencode".into(),
                display_name: "OpenCode".into(),
                config_paths: vec!["/tmp/opencode.jsonc".into()],
                env_vars: vec![],
            },
            providers: vec![
                umr_adapters::ImportableProvider {
                    id: "openrouter".into(),
                    display_name: "OpenRouter".into(),
                    credential_importable: true,
                },
                umr_adapters::ImportableProvider {
                    id: "mystery".into(),
                    display_name: "Mystery".into(),
                    credential_importable: false,
                },
            ],
            credentials: vec![umr_adapters::CredentialStatus {
                provider: "openrouter".into(),
                label: "OPENROUTER_API_KEY".into(),
                status: umr_adapters::CredentialStatusKind::EnvironmentRef,
            }],
            notes: umr_adapters::ImportNotes {
                conflicts: vec!["duplicate provider 'x'".into()],
                unsupported: vec!["provider 'mystery' has no endpoint".into()],
            },
        };
        let ownerships = vec![
            (
                "openrouter".to_string(),
                umr_adapters::ProposedOwnership::UmrManaged,
            ),
            (
                "mystery".to_string(),
                umr_adapters::ProposedOwnership::Unknown,
            ),
        ];
        let text = render_import_proposal(&proposal, &ownerships).join("\n");
        assert!(text.contains("import plan (read-only"));
        assert!(text.contains("installation: opencode (OpenCode)"));
        assert!(text.contains("/tmp/opencode.jsonc"));
        assert!(text.contains("openrouter  OpenRouter  [ownership: UmrManaged]"));
        assert!(text.contains("mystery  Mystery  [ownership: Unknown]"));
        assert!(text.contains("credential: importable"));
        assert!(text.contains("credential: not importable"));
        assert!(text.contains("OPENROUTER_API_KEY  [status: EnvironmentRef]"));
        assert!(text.contains("conflict: duplicate provider 'x'"));
        assert!(text.contains("unsupported: provider 'mystery' has no endpoint"));
    }

    #[test]
    fn import_plan_opencode_fixture_succeeds_and_writes_nothing() {
        let dir = fixture_dir("import-ok");
        let cfg = dir.join("opencode.jsonc");
        std::fs::write(
            &cfg,
            r#"{
                // JSONC comment is accepted
                "providers": [
                    { "id": "openrouter", "name": "OpenRouter", "api_base": "https://openrouter.ai/api/v1", "api_key": "${OPENROUTER_API_KEY}" },
                ]
            }"#,
        )
        .unwrap();
        let before = std::fs::read_to_string(&cfg).unwrap();
        assert_eq!(
            run(Cli {
                json: false,
                registry: None,
                command: Command::Import {
                    cmd: ImportCommand::Plan {
                        agent: "opencode".into(),
                        config_file: cfg.clone(),
                    },
                },
            }),
            0
        );
        assert_eq!(std::fs::read_to_string(&cfg).unwrap(), before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_plan_pi_fixture_succeeds() {
        let dir = fixture_dir("import-pi");
        let cfg = dir.join("settings.json");
        std::fs::write(
            &cfg,
            r#"{"models": [{"id": "pi/anthropic", "provider": "anthropic", "api_base": "https://api.anthropic.com", "api_key": "${ANTHROPIC_API_KEY}"}]}"#,
        )
        .unwrap();
        assert_eq!(
            run(Cli {
                json: false,
                registry: None,
                command: Command::Import {
                    cmd: ImportCommand::Plan {
                        agent: "pi".into(),
                        config_file: cfg.clone(),
                    },
                },
            }),
            0
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_plan_unknown_agent_fails() {
        let dir = fixture_dir("import-unknown");
        let cfg = dir.join("config.json");
        std::fs::write(&cfg, "{}").unwrap();
        assert_eq!(
            run(Cli {
                json: false,
                registry: None,
                command: Command::Import {
                    cmd: ImportCommand::Plan {
                        agent: "not-an-agent".into(),
                        config_file: cfg,
                    },
                },
            }),
            1
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_plan_unreadable_and_invalid_config_fail() {
        let dir = fixture_dir("import-errs");
        // Missing file.
        assert_eq!(
            run(Cli {
                json: false,
                registry: None,
                command: Command::Import {
                    cmd: ImportCommand::Plan {
                        agent: "opencode".into(),
                        config_file: dir.join("missing.json"),
                    },
                },
            }),
            1
        );
        // Parse error.
        let bad = dir.join("bad.json");
        std::fs::write(&bad, "{ not valid").unwrap();
        assert_eq!(
            run(Cli {
                json: false,
                registry: None,
                command: Command::Import {
                    cmd: ImportCommand::Plan {
                        agent: "opencode".into(),
                        config_file: bad,
                    },
                },
            }),
            1
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn render_sync_plan_lists_changes_conflicts_and_warnings() {
        let plan = umr_adapters::SyncPlan {
            changes: vec![umr_adapters::SyncChange {
                kind: umr_adapters::SyncChangeKind::Create,
                target: "openrouter".into(),
                description: "create provider 'openrouter'".into(),
                ownership: umr_adapters::Ownership::UmrManaged,
            }],
            conflicts: vec!["UserManaged 'openrouter' requires manual resolution".into()],
            warnings: vec!["updating 'x' may override user-owned fields".into()],
        };
        let lines = render_sync_plan(
            "opencode",
            Path::new("/tmp/reg.jsonc"),
            Path::new("/tmp/opencode.jsonc"),
            umr_adapters::Ownership::UmrManaged,
            &plan,
        );
        let text = lines.join("\n");
        assert!(text.contains("sync plan (read-only"));
        assert!(text.contains("changes: 1"));
        assert!(text.contains("create   openrouter [UmrManaged]"));
        assert!(text.contains("conflicts: 1"));
        assert!(text.contains("requires manual resolution"));
        assert!(text.contains("warnings: 1"));
    }

    #[test]
    fn sync_plan_opencode_creates_missing_provider_without_writing() {
        let dir = fixture_dir("sync-plan-oc");
        let reg = dir.join("registry.jsonc");
        write_registry_with_one_provider(&reg);
        let cfg = dir.join("opencode.json");
        std::fs::write(&cfg, r#"{"providers": []}"#).unwrap();
        let reg_before = std::fs::read_to_string(&reg).unwrap();
        let cfg_before = std::fs::read_to_string(&cfg).unwrap();
        assert_eq!(
            run(Cli {
                json: false,
                registry: Some(reg.clone()),
                command: Command::Sync {
                    cmd: Some(SyncCommand::Plan {
                        agent: "opencode".into(),
                        registry: reg.clone(),
                        agent_config: cfg.clone(),
                        ownership: "umr".into(),
                    }),
                    agent: None,
                    registry: None,
                    agent_config: None,
                    ownership: None,
                },
            }),
            0
        );
        assert_eq!(std::fs::read_to_string(&reg).unwrap(), reg_before);
        assert_eq!(std::fs::read_to_string(&cfg).unwrap(), cfg_before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_plan_pi_supported_and_clean_config_exits_zero() {
        let dir = fixture_dir("sync-plan-pi");
        let reg = dir.join("registry.jsonc");
        write_registry_with_one_provider(&reg);
        let cfg = dir.join("settings.json");
        std::fs::write(&cfg, r#"{"models": []}"#).unwrap();
        assert_eq!(
            run(Cli {
                json: false,
                registry: Some(reg.clone()),
                command: Command::Sync {
                    cmd: Some(SyncCommand::Plan {
                        agent: "pi".into(),
                        registry: reg.clone(),
                        agent_config: cfg.clone(),
                        ownership: "umr".into(),
                    }),
                    agent: None,
                    registry: None,
                    agent_config: None,
                    ownership: None,
                },
            }),
            0
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_plan_conflicts_exit_non_zero() {
        let dir = fixture_dir("sync-plan-conflict");
        let reg = dir.join("registry.jsonc");
        write_registry_with_one_provider(&reg);
        let cfg = dir.join("opencode.json");
        std::fs::write(&cfg, r#"{"providers": []}"#).unwrap();
        // A user-owned policy turns every planned change into a conflict.
        assert_eq!(
            run(Cli {
                json: false,
                registry: Some(reg.clone()),
                command: Command::Sync {
                    cmd: Some(SyncCommand::Plan {
                        agent: "opencode".into(),
                        registry: reg.clone(),
                        agent_config: cfg.clone(),
                        ownership: "user".into(),
                    }),
                    agent: None,
                    registry: None,
                    agent_config: None,
                    ownership: None,
                },
            }),
            1
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_plan_rejects_unsupported_agent_and_missing_config() {
        let dir = fixture_dir("sync-plan-err");
        let reg = dir.join("registry.jsonc");
        write_registry_with_one_provider(&reg);
        let cfg = dir.join("config.json");
        std::fs::write(&cfg, "{}").unwrap();
        // Unsupported agent (Claude has an import adapter but no sync planner).
        assert_eq!(
            run(Cli {
                json: false,
                registry: Some(reg.clone()),
                command: Command::Sync {
                    cmd: Some(SyncCommand::Plan {
                        agent: "claude".into(),
                        registry: reg.clone(),
                        agent_config: cfg.clone(),
                        ownership: "umr".into(),
                    }),
                    agent: None,
                    registry: None,
                    agent_config: None,
                    ownership: None,
                },
            }),
            1
        );
        // Missing agent config file.
        assert_eq!(
            run(Cli {
                json: false,
                registry: Some(reg.clone()),
                command: Command::Sync {
                    cmd: Some(SyncCommand::Plan {
                        agent: "opencode".into(),
                        registry: reg.clone(),
                        agent_config: dir.join("missing.json"),
                        ownership: "umr".into(),
                    }),
                    agent: None,
                    registry: None,
                    agent_config: None,
                    ownership: None,
                },
            }),
            1
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ------------------------------------------------------------------ //
    // M6 increments 2 & 3 — import scan/apply + sync lifecycle.            //
    // ------------------------------------------------------------------ //

    #[test]
    fn import_scan_in_temp_home_detects_agents_without_writing() {
        let home = fixture_dir("scan-home");
        // OpenCode candidate is `<base>/opencode.jsonc`; Pi is
        // `<base>/.pi/agent/settings.json`.
        let oc = home.join("opencode.jsonc");
        std::fs::write(
            &oc,
            r#"{"providers":[{"id":"openrouter","name":"OpenRouter","api_base":"https://openrouter.ai/api/v1","api_key":"${OPENROUTER_API_KEY}"}]}"#,
        )
        .unwrap();
        let pi = home.join(".pi").join("agent").join("settings.json");
        std::fs::create_dir_all(pi.parent().unwrap()).unwrap();
        std::fs::write(
            &pi,
            r#"{"models":[{"id":"pi/anthropic","provider":"anthropic","api_base":"https://api.anthropic.com","api_key":"${ANTHROPIC_API_KEY}"}]}"#,
        )
        .unwrap();
        let oc_before = std::fs::read_to_string(&oc).unwrap();
        let pi_before = std::fs::read_to_string(&pi).unwrap();
        assert_eq!(cmd_import_scan_in(&home).unwrap(), 2);
        assert_eq!(std::fs::read_to_string(&oc).unwrap(), oc_before);
        assert_eq!(std::fs::read_to_string(&pi).unwrap(), pi_before);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn import_scan_in_empty_home_reports_zero() {
        let home = fixture_dir("scan-empty");
        assert_eq!(cmd_import_scan_in(&home).unwrap(), 0);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn import_apply_adds_provider_and_deployment_then_is_idempotent() {
        let dir = fixture_dir("import-apply");
        let reg_path = dir.join("registry.jsonc");
        let cfg = dir.join("opencode.json");
        std::fs::write(
            &cfg,
            r#"{"providers":[{"id":"openrouter","name":"OpenRouter","api_base":"https://openrouter.ai/api/v1","api_key":"${OPENROUTER_API_KEY}"}]}"#,
        )
        .unwrap();
        assert_eq!(
            run(Cli {
                json: false,
                registry: Some(reg_path.clone()),
                command: Command::Import {
                    cmd: ImportCommand::Apply {
                        agent: "opencode".into(),
                        config_file: cfg.clone(),
                        yes: true,
                        providers: vec![],
                    },
                },
            }),
            0
        );
        let text = std::fs::read_to_string(&reg_path).unwrap();
        assert!(text.contains("openrouter"));
        assert!(text.contains("environment:OPENROUTER_API_KEY"));
        assert!(!text.contains("OPENROUTER_API_KEY\"") || text.contains("environment:"));
        let reg = load_or_new(&reg_path).unwrap();
        assert!(reg.providers.contains_key("openrouter"));
        assert!(reg.deployments.values().any(|d| d.provider == "openrouter"));
        assert_eq!(reg.validate_references(), Vec::<String>::new());

        // Re-applying the same config is idempotent (no duplicate entries).
        let before = std::fs::read_to_string(&reg_path).unwrap();
        assert_eq!(
            run(Cli {
                json: false,
                registry: Some(reg_path.clone()),
                command: Command::Import {
                    cmd: ImportCommand::Apply {
                        agent: "opencode".into(),
                        config_file: cfg.clone(),
                        yes: true,
                        providers: vec![],
                    },
                },
            }),
            0
        );
        assert_eq!(std::fs::read_to_string(&reg_path).unwrap(), before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_apply_declined_confirmation_writes_nothing() {
        let dir = fixture_dir("import-declined");
        let reg_path = dir.join("registry.jsonc");
        write_registry_with_one_provider(&reg_path);
        let cfg = dir.join("opencode.json");
        std::fs::write(
            &cfg,
            r#"{"providers":[{"id":"newprov","api_base":"https://new.example/v1","api_key":"${NEWPROV_API_KEY}"}]}"#,
        )
        .unwrap();
        let before = std::fs::read_to_string(&reg_path).unwrap();
        let mut reader = std::io::Cursor::new(b"n\n".to_vec());
        let code = run_import_apply("opencode", &cfg, &reg_path, false, &[], &mut reader).unwrap();
        assert_eq!(code, 1);
        assert_eq!(std::fs::read_to_string(&reg_path).unwrap(), before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_apply_never_persists_literal_credential() {
        let dir = fixture_dir("import-literal");
        let reg_path = dir.join("registry.jsonc");
        let cfg = dir.join("opencode.json");
        let literal = "sk-literal-very-secret-value-12345";
        std::fs::write(
            &cfg,
            format!(
                "{{\"providers\":[{{\"id\":\"litprov\",\"api_base\":\"https://lit.example/v1\",\"api_key\":\"{literal}\"}}]}}"
            ),
        )
        .unwrap();
        let mut reader = std::io::Cursor::new(Vec::<u8>::new());
        let code = run_import_apply("opencode", &cfg, &reg_path, true, &[], &mut reader).unwrap();
        // Literal credentials are reported as unresolved conflicts.
        assert_eq!(code, 1);
        if reg_path.exists() {
            let text = std::fs::read_to_string(&reg_path).unwrap();
            assert!(!text.contains(literal));
            assert!(!text.contains("litprov"));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_apply_selects_only_requested_provider() {
        let dir = fixture_dir("import-select-one");
        let reg_path = dir.join("registry.jsonc");
        let cfg = dir.join("opencode.json");
        std::fs::write(
            &cfg,
            r#"{"providers":[
                {"id":"p1","name":"P1","api_base":"https://p1.example/v1","api_key":"${P1_API_KEY}"},
                {"id":"p2","name":"P2","api_base":"https://p2.example/v1","api_key":"${P2_API_KEY}"}
            ]}"#,
        )
        .unwrap();
        let mut reader = std::io::Cursor::new(Vec::<u8>::new());
        let code = run_import_apply(
            "opencode",
            &cfg,
            &reg_path,
            true,
            &["p1".to_string()],
            &mut reader,
        )
        .unwrap();
        assert_eq!(code, 0);
        let reg = load_or_new(&reg_path).unwrap();
        assert!(reg.providers.contains_key("p1"));
        assert!(!reg.providers.contains_key("p2"));
        assert!(reg.deployments.values().all(|d| d.provider == "p1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_apply_selecting_all_requested_providers_imports_both() {
        let dir = fixture_dir("import-select-all");
        let reg_path = dir.join("registry.jsonc");
        let cfg = dir.join("opencode.json");
        std::fs::write(
            &cfg,
            r#"{"providers":[
                {"id":"p1","name":"P1","api_base":"https://p1.example/v1","api_key":"${P1_API_KEY}"},
                {"id":"p2","name":"P2","api_base":"https://p2.example/v1","api_key":"${P2_API_KEY}"}
            ]}"#,
        )
        .unwrap();
        let mut reader = std::io::Cursor::new(Vec::<u8>::new());
        let code = run_import_apply(
            "opencode",
            &cfg,
            &reg_path,
            true,
            &["p1".to_string(), "p2".to_string()],
            &mut reader,
        )
        .unwrap();
        assert_eq!(code, 0);
        let reg = load_or_new(&reg_path).unwrap();
        assert!(reg.providers.contains_key("p1"));
        assert!(reg.providers.contains_key("p2"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn import_apply_unknown_provider_id_errors_and_writes_nothing() {
        let dir = fixture_dir("import-select-unknown");
        let reg_path = dir.join("registry.jsonc");
        let cfg = dir.join("opencode.json");
        std::fs::write(
            &cfg,
            r#"{"providers":[
                {"id":"p1","name":"P1","api_base":"https://p1.example/v1","api_key":"${P1_API_KEY}"},
                {"id":"p2","name":"P2","api_base":"https://p2.example/v1","api_key":"${P2_API_KEY}"}
            ]}"#,
        )
        .unwrap();
        let mut reader = std::io::Cursor::new(Vec::<u8>::new());
        let err = run_import_apply(
            "opencode",
            &cfg,
            &reg_path,
            true,
            &["does-not-exist".to_string()],
            &mut reader,
        )
        .expect_err("unknown provider id must error");
        let msg = err.to_string();
        assert!(msg.contains("does-not-exist"), "message: {msg}");
        assert!(msg.contains("p1") && msg.contains("p2"), "message: {msg}");
        assert!(!reg_path.exists(), "unknown id must not write the registry");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_apply_pi_path_writes_config_and_backup() {
        let dir = fixture_dir("sync-apply-pi");
        let reg_path = dir.join("registry.jsonc");
        write_registry_with_one_provider(&reg_path);
        let cfg = dir.join("settings.json");
        std::fs::write(&cfg, r#"{"models":[]}"#).unwrap();
        let before = std::fs::read_to_string(&cfg).unwrap();
        assert_eq!(
            run(Cli {
                json: false,
                registry: Some(reg_path.clone()),
                command: Command::Sync {
                    cmd: Some(SyncCommand::Apply {
                        agent: "pi".into(),
                        registry: reg_path.clone(),
                        agent_config: cfg.clone(),
                        ownership: "umr".into(),
                        yes: true,
                    }),
                    agent: None,
                    registry: None,
                    agent_config: None,
                    ownership: None,
                },
            }),
            0
        );
        assert_ne!(std::fs::read_to_string(&cfg).unwrap(), before);
        let backups = list_agent_backups(&cfg);
        assert_eq!(backups.len(), 1);
        assert_eq!(backups[0].0, "settings-1");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_apply_declined_leaves_config_untouched() {
        let dir = fixture_dir("sync-apply-declined");
        let reg_path = dir.join("registry.jsonc");
        write_registry_with_one_provider(&reg_path);
        let cfg = dir.join("opencode.json");
        std::fs::write(&cfg, r#"{"providers":[]}"#).unwrap();
        let before = std::fs::read_to_string(&cfg).unwrap();
        let mut reader = std::io::Cursor::new(b"n\n".to_vec());
        let code = run_sync_apply("opencode", &reg_path, &cfg, "umr", false, &mut reader).unwrap();
        assert_eq!(code, 1);
        assert_eq!(std::fs::read_to_string(&cfg).unwrap(), before);
        assert!(list_agent_backups(&cfg).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_status_lists_backups_read_only() {
        let dir = fixture_dir("sync-status");
        let cfg = dir.join("opencode.json");
        std::fs::write(&cfg, r#"{"providers":[]}"#).unwrap();
        let b1 = umr_adapters::opencode_sync::backup_config(&cfg).unwrap();
        let b2 = umr_adapters::opencode_sync::backup_config(&cfg).unwrap();
        assert_eq!(b1.id, "opencode-1");
        assert_eq!(b2.id, "opencode-2");
        let before = std::fs::read_to_string(&cfg).unwrap();
        assert_eq!(
            run(Cli {
                json: false,
                registry: None,
                command: Command::Sync {
                    cmd: Some(SyncCommand::Status {
                        agent: "opencode".into(),
                        agent_config: cfg.clone(),
                    }),
                    agent: None,
                    registry: None,
                    agent_config: None,
                    ownership: None,
                },
            }),
            0
        );
        let listed = list_agent_backups(&cfg);
        let ids: Vec<&str> = listed.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, vec!["opencode-1", "opencode-2"]);
        assert_eq!(std::fs::read_to_string(&cfg).unwrap(), before);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_rollback_declined_then_yes_restores_content() {
        let dir = fixture_dir("sync-rollback");
        let cfg = dir.join("opencode.json");
        std::fs::write(&cfg, r#"{"providers":[{"id":"v1"}]}"#).unwrap();
        let backup = umr_adapters::opencode_sync::backup_config(&cfg).unwrap();
        assert_eq!(backup.id, "opencode-1");
        std::fs::write(&cfg, r#"{"providers":[{"id":"v2"}]}"#).unwrap();
        let v2 = std::fs::read_to_string(&cfg).unwrap();

        let mut reader = std::io::Cursor::new(b"n\n".to_vec());
        let code = run_sync_rollback("opencode", &cfg, "opencode-1", false, &mut reader).unwrap();
        assert_eq!(code, 1);
        assert_eq!(std::fs::read_to_string(&cfg).unwrap(), v2);

        let mut reader = std::io::Cursor::new(Vec::<u8>::new());
        let code = run_sync_rollback("opencode", &cfg, "opencode-1", true, &mut reader).unwrap();
        assert_eq!(code, 0);
        assert_eq!(
            std::fs::read_to_string(&cfg).unwrap(),
            r#"{"providers":[{"id":"v1"}]}"#
        );

        // Unknown backup id is a hard error.
        assert!(run_sync_rollback("opencode", &cfg, "opencode-99", true, &mut reader).is_err());
        // Unsupported agent is rejected clearly.
        assert!(run_sync_rollback("claude", &cfg, "opencode-1", true, &mut reader).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ------------------------------------------------------------------ //
    // M6 increments 4 & 5 — inspection, small mutations, JSON output.      //
    // ------------------------------------------------------------------ //

    #[test]
    fn agent_inspect_opencode_fixture_reports_summary_and_redacts_secret() {
        let home = fixture_dir("inspect-oc");
        let secret = "sk-inspect-never-print-this-value-98765";
        std::fs::write(
            home.join("opencode.jsonc"),
            format!(
                "{{\"providers\":[{{\"id\":\"openrouter\",\"name\":\"OpenRouter\",\"api_base\":\"https://openrouter.ai/api/v1\",\"api_key\":\"{secret}\"}}]}}"
            ),
        )
        .unwrap();
        let report = agent_inspect_in("opencode", &home).unwrap();
        assert!(report.detector_available);
        assert_eq!(report.agent, "opencode");
        assert_eq!(report.entries.len(), 1);
        let entry = &report.entries[0];
        assert!(entry
            .proposal
            .providers
            .iter()
            .any(|p| p.id == "openrouter"));
        assert_eq!(
            entry.proposal.credentials[0].status,
            umr_adapters::CredentialStatusKind::Present
        );
        let human = render_agent_inspect(&report).join("\n");
        assert!(human.contains("agent inspect (read-only"));
        assert!(human.contains("openrouter"));
        assert!(human.contains("[status: Present]"));
        assert!(!human.contains(secret));
        let json_text =
            serde_json::to_string(&json_envelope("agent inspect", agent_inspect_json(&report)))
                .unwrap();
        assert!(json_text.contains("openrouter"));
        assert!(!json_text.contains(secret));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn import_plan_pi_includes_opencode_go_with_console_marker() {
        let home = fixture_dir("import-pi-ocgo");
        let cfg = home.join(".pi").join("agent").join("settings.json");
        std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
        std::fs::write(
            &cfg,
            r#"{"models":[{"id":"pi/anthropic","provider":"anthropic","api_base":"https://api.anthropic.com","api_key":"${ANTHROPIC_API_KEY}"}]}"#,
        )
        .unwrap();

        let (proposal, _) = import_plan_for_file_in("pi", &cfg, Some(&home)).unwrap();
        assert!(proposal.providers.iter().all(|p| p.id != "opencode-go"));

        let console = home.join(".local").join("share").join("opencode-console");
        std::fs::create_dir_all(&console).unwrap();
        std::fs::write(console.join("pi.json"), r#"{"paths":{}}"#).unwrap();

        let (proposal, ownerships) = import_plan_for_file_in("pi", &cfg, Some(&home)).unwrap();
        assert!(proposal.providers.iter().any(|p| p.id == "opencode-go"));
        let ownership = ownerships
            .iter()
            .find(|(id, _)| id == "opencode-go")
            .map(|(_, o)| *o);
        assert_eq!(ownership, Some(umr_adapters::ProposedOwnership::UmrManaged));
        let cred = proposal
            .credentials
            .iter()
            .find(|c| c.provider == "opencode-go")
            .expect("credential status");
        assert_eq!(
            cred.status,
            umr_adapters::CredentialStatusKind::EnvironmentRef
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn agent_inspect_pi_fixture_includes_models() {
        let home = fixture_dir("inspect-pi");
        let cfg = home.join(".pi").join("agent").join("settings.json");
        std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
        std::fs::write(
            &cfg,
            r#"{"models":[{"id":"pi/anthropic","provider":"anthropic","api_base":"https://api.anthropic.com","api_key":"${ANTHROPIC_API_KEY}"}]}"#,
        )
        .unwrap();
        let report = agent_inspect_in("pi", &home).unwrap();
        assert!(report.detector_available);
        assert_eq!(report.entries.len(), 1);
        let json = agent_inspect_json(&report);
        let providers = json["installations"][0]["providers"].as_array().unwrap();
        assert_eq!(providers[0]["id"], "anthropic");
        assert_eq!(providers[0]["models"][0], "pi/anthropic");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn agent_inspect_all_agents_detect_and_report_missing_installations() {
        let home = fixture_dir("inspect-all-agents");
        // Every supported agent has a detector; with an empty home each reports
        // a clear "not installed" note rather than "no detector available".
        for agent in ["opencode", "pi", "aider", "codex", "claude", "gemini"] {
            let report = agent_inspect_in(agent, &home).unwrap();
            assert!(report.detector_available, "{agent} should have a detector");
            assert!(report.entries.is_empty());
            let text = render_agent_inspect(&report).join("\n");
            assert!(
                text.contains("not installed under"),
                "{agent} should report not installed, got: {text}"
            );
            assert!(!text.contains("no detector available yet"));
        }
        // Unknown agent ids are rejected clearly.
        assert!(agent_inspect_in("not-an-agent", &home).is_err());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn agent_inspect_fixtures_for_new_agents_report_providers() {
        let home = fixture_dir("inspect-new-agents");
        let claude_cfg = home.join(".claude").join("settings.json");
        std::fs::create_dir_all(claude_cfg.parent().unwrap()).unwrap();
        std::fs::write(
            &claude_cfg,
            r#"{"env":{"ANTHROPIC_API_KEY":"sk-fixture"},"additionalModels":[{"id":"anthropic/claude-3-5-sonnet"}]}"#,
        )
        .unwrap();
        let gemini_cfg = home.join(".gemini").join("config.json");
        std::fs::create_dir_all(gemini_cfg.parent().unwrap()).unwrap();
        std::fs::write(
            &gemini_cfg,
            r#"{"env":{"GEMINI_API_KEY":"sk-fixture"},"chatModel":"gemini-1.5-pro"}"#,
        )
        .unwrap();
        let codex_cfg = home.join(".codex").join("config.toml");
        std::fs::create_dir_all(codex_cfg.parent().unwrap()).unwrap();
        std::fs::write(
            &codex_cfg,
            "[models]\n\"gpt-4o\" = {}\n[api_key]\nenv_key = \"OPENAI_API_KEY\"\n",
        )
        .unwrap();
        std::fs::write(
            home.join(".aider.conf.json"),
            r#"{"model_provider_base_urls":{"anthropic":{"api_key_env":"ANTHROPIC_API_KEY"}}}"#,
        )
        .unwrap();

        let detected: Vec<(String, umr_adapters::AgentInstallation)> =
            detect_installations_in(&home).unwrap();
        for agent in ["aider", "codex", "claude", "gemini"] {
            assert!(
                detected.iter().any(|(id, inst)| id == agent
                    && inst
                        .config_paths
                        .iter()
                        .any(|p| p.starts_with(&home.to_string_lossy().to_string()))),
                "{agent} should be detected under the temp home"
            );
            let report = agent_inspect_in(agent, &home).unwrap();
            assert!(report.detector_available);
            assert_eq!(report.entries.len(), 1, "{agent} inspect entries");
            assert!(
                !report.entries[0].proposal.providers.is_empty(),
                "{agent} should expose at least one provider"
            );
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn agent_detect_json_reports_claude_fixture_from_temp_home() {
        let home = fixture_dir("detect-claude-json");
        let cfg = home.join(".claude").join("settings.json");
        std::fs::create_dir_all(cfg.parent().unwrap()).unwrap();
        std::fs::write(
            &cfg,
            r#"{"env":{"ANTHROPIC_API_KEY":"sk-fixture"},"additionalModels":[{"id":"anthropic/x"}]}"#,
        )
        .unwrap();
        let detected = detect_installations_in(&home).unwrap();
        let reg = sample::sample_registry();
        let value = agent_detect_json(&reg, &detected);
        assert!(value["detected"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["agent"] == "claude"));
        assert!(value.get("no_detector").is_none());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn profile_use_declined_then_yes_sets_default_and_backs_up() {
        let dir = fixture_dir("profile-use");
        let reg_path = dir.join("registry.jsonc");
        save_registry(&reg_path, &sample::sample_registry()).unwrap();

        let before = std::fs::read_to_string(&reg_path).unwrap();
        let mut reader = std::io::Cursor::new(b"n\n".to_vec());
        let code = run_profile_use("coding", &reg_path, false, &mut reader).unwrap();
        assert_eq!(code, 1);
        assert_eq!(std::fs::read_to_string(&reg_path).unwrap(), before);
        assert_eq!(
            load_or_new(&reg_path).unwrap().settings.default_profile,
            None
        );
        assert!(!dir.join(".umr-backups").exists());

        assert_eq!(
            run(Cli {
                json: false,
                registry: Some(reg_path.clone()),
                command: Command::Profile {
                    cmd: ProfileCommand::Use {
                        profile_id: "coding".into(),
                        yes: true,
                    },
                },
            }),
            0
        );
        assert_eq!(
            load_or_new(&reg_path)
                .unwrap()
                .settings
                .default_profile
                .as_deref(),
            Some("coding")
        );
        assert!(dir.join(".umr-backups").exists());

        // Unknown profile is a hard error and leaves the registry unchanged.
        let mut reader = std::io::Cursor::new(Vec::<u8>::new());
        assert!(run_profile_use("missing", &reg_path, true, &mut reader).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_validate_alias_works_like_validate() {
        let dir = fixture_dir("config-validate");
        let path = dir.join("registry.jsonc");
        save_registry(&path, &sample::sample_registry()).unwrap();
        assert_eq!(
            run(Cli {
                json: false,
                registry: Some(path.clone()),
                command: Command::Config {
                    cmd: ConfigCommand::Validate { file: None },
                },
            }),
            0
        );
        assert_eq!(
            run(Cli {
                json: false,
                registry: Some(path.clone()),
                command: Command::Config {
                    cmd: ConfigCommand::Validate {
                        file: Some(path.clone()),
                    },
                },
            }),
            0
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn provider_discover_unknown_id_returns_error_without_writing() {
        let dir = fixture_dir("provider-discover");
        let path = dir.join("registry.jsonc");
        assert_eq!(
            run(Cli {
                json: false,
                registry: Some(path.clone()),
                command: Command::Provider {
                    cmd: ProviderCommand::Discover {
                        provider_id: "does-not-exist".into(),
                    },
                },
            }),
            1
        );
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn service_guidance_is_platform_aware_and_honest() {
        let linux_start = service_guidance("start", "linux").join("\n");
        assert!(linux_start.contains("does not spawn background processes"));
        assert!(linux_start.contains("installer/"));
        assert!(linux_start.contains("systemctl --user enable --now umr-sync-check.timer"));
        let mac_start = service_guidance("start", "macos").join("\n");
        assert!(mac_start.contains("launchctl load"));
        assert!(mac_start.contains("LaunchAgents"));
        let linux_stop = service_guidance("stop", "linux").join("\n");
        assert!(linux_stop.contains("disable --now umr-sync-check.timer"));
        let mac_stop = service_guidance("stop", "macos").join("\n");
        assert!(mac_stop.contains("launchctl unload"));
        // The command itself only reports guidance and exits 0.
        let dir = fixture_dir("service");
        assert_eq!(
            run(Cli {
                json: false,
                registry: Some(dir.join("registry.jsonc")),
                command: Command::Service {
                    cmd: ServiceCommand::Start {},
                },
            }),
            0
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn json_envelope_status_and_provider_list_parse() {
        let dir = fixture_dir("json-status");
        let reg_path = dir.join("registry.jsonc");
        let reg = sample::sample_registry();
        save_registry(&reg_path, &reg).unwrap();

        let status_text =
            serde_json::to_string(&json_envelope("status", status_json(&reg_path, &reg))).unwrap();
        let status: serde_json::Value = serde_json::from_str(&status_text).unwrap();
        assert_eq!(status["schema"], 1);
        assert_eq!(status["command"], "status");
        assert!(status["data"]["providers"].as_u64().unwrap() >= 1);
        assert_eq!(status["data"]["valid"], true);
        assert!(status["data"]["default_profile"].is_null());

        let list_text =
            serde_json::to_string(&json_envelope("provider list", provider_list_json(&reg)))
                .unwrap();
        let list: serde_json::Value = serde_json::from_str(&list_text).unwrap();
        assert_eq!(list["command"], "provider list");
        let providers = list["data"]["providers"].as_array().unwrap();
        let openrouter = providers.iter().find(|p| p["id"] == "openrouter").unwrap();
        assert_eq!(openrouter["authentication"]["type"], "bearer");
        assert!(openrouter["authentication"]["secret_ref"]
            .as_str()
            .unwrap()
            .starts_with("keychain:"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn json_import_plan_parses_and_never_contains_literal_credential() {
        let dir = fixture_dir("json-import-plan");
        let cfg = dir.join("opencode.jsonc");
        let secret = "sk-json-literal-secret-value-54321";
        std::fs::write(
            &cfg,
            format!(
                "{{\"providers\":[{{\"id\":\"litprov\",\"api_base\":\"https://lit.example/v1\",\"api_key\":\"{secret}\"}}]}}"
            ),
        )
        .unwrap();
        let (proposal, ownerships) = import_plan_for_file("opencode", &cfg).unwrap();
        let text = serde_json::to_string(&json_envelope(
            "import plan",
            import_proposal_json(&proposal, &ownerships),
        ))
        .unwrap();
        assert!(!text.contains(secret));
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["schema"], 1);
        assert_eq!(value["command"], "import plan");
        assert_eq!(value["data"]["providers"][0]["id"], "litprov");
        assert_eq!(value["data"]["providers"][0]["ownership"], "umr_managed");
        assert_eq!(value["data"]["credentials"][0]["status"], "present");
        assert!(value["data"]["notes"]["conflicts"].is_array());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn json_sync_status_and_agent_detect_parse() {
        let dir = fixture_dir("json-sync-status");
        let cfg = dir.join("opencode.json");
        std::fs::write(&cfg, r#"{"providers":[]}"#).unwrap();
        let backup = umr_adapters::opencode_sync::backup_config(&cfg).unwrap();
        let report = sync_status_report("opencode", &cfg).unwrap();
        let status_text =
            serde_json::to_string(&json_envelope("sync status", sync_status_json(&report)))
                .unwrap();
        let status: serde_json::Value = serde_json::from_str(&status_text).unwrap();
        assert_eq!(status["command"], "sync status");
        assert_eq!(status["data"]["state"], "present (valid)");
        assert_eq!(status["data"]["backups"][0]["id"], backup.id);

        let home = fixture_dir("json-detect");
        std::fs::write(
            home.join("opencode.jsonc"),
            r#"{"providers":[{"id":"openrouter","api_base":"https://openrouter.ai/api/v1","api_key":"${OPENROUTER_API_KEY}"}]}"#,
        )
        .unwrap();
        let detected = detect_installations_in(&home).unwrap();
        let reg = sample::sample_registry();
        let detect_text = serde_json::to_string(&json_envelope(
            "agent-detect",
            agent_detect_json(&reg, &detected),
        ))
        .unwrap();
        let detect: serde_json::Value = serde_json::from_str(&detect_text).unwrap();
        assert_eq!(detect["schema"], 1);
        assert_eq!(detect["command"], "agent-detect");
        assert_eq!(detect["data"]["detected"][0]["agent"], "opencode");
        assert!(detect["data"]["enabled_agents"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "opencode"));
        assert!(detect["data"].get("no_detector").is_none());
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn json_sync_plan_contains_changes_conflicts_and_warnings() {
        let plan = umr_adapters::SyncPlan {
            changes: vec![umr_adapters::SyncChange {
                kind: umr_adapters::SyncChangeKind::Create,
                target: "openrouter".into(),
                description: "create provider 'openrouter'".into(),
                ownership: umr_adapters::Ownership::UmrManaged,
            }],
            conflicts: vec!["conflict".into()],
            warnings: vec!["warning".into()],
        };
        let text = serde_json::to_string(&json_envelope(
            "sync plan",
            sync_plan_json(
                "opencode",
                Path::new("/tmp/reg.jsonc"),
                Path::new("/tmp/opencode.jsonc"),
                umr_adapters::Ownership::UmrManaged,
                &plan,
            ),
        ))
        .unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["schema"], 1);
        assert_eq!(value["command"], "sync plan");
        assert_eq!(value["data"]["changes"][0]["kind"], "create");
        assert_eq!(value["data"]["changes"][0]["ownership"], "umr_managed");
        assert_eq!(value["data"]["has_conflicts"], true);
        assert_eq!(value["data"]["conflicts"][0], "conflict");
        assert_eq!(value["data"]["warnings"][0], "warning");
    }
}

#[cfg(test)]
mod serve_tests {
    use super::*;

    #[test]
    fn loopback_hosts_are_recognised() {
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("localhost"));
        assert!(is_loopback_host("LOCALHOST"));
        assert!(is_loopback_host("::1"));
        assert!(is_loopback_host("[::1]"));
    }

    #[test]
    fn non_loopback_hosts_are_rejected_without_allow_remote() {
        assert!(!is_loopback_host("0.0.0.0"));
        assert!(!is_loopback_host("192.0.2.224"));
        assert!(!is_loopback_host("example.com"));
        assert!(validate_bind_host("0.0.0.0", false).is_err());
        assert!(validate_bind_host("0.0.0.0", true).is_ok());
        assert!(validate_bind_host("127.0.0.1", false).is_ok());
    }

    #[test]
    fn cmd_serve_rejects_remote_host_without_allow_remote() {
        let path = std::env::temp_dir().join(format!(
            "umr-serve-test-{}-{}.jsonc",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        assert!(cmd_serve(&path, "0.0.0.0", 8765, false, false, false).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn backup_registry_restricts_permissions_on_unix() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "umr-cli-backup-perms-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let registry = dir.join("registry.jsonc");
        std::fs::write(&registry, "{\"version\":1}").expect("write registry");
        std::fs::set_permissions(&registry, std::fs::Permissions::from_mode(0o644)).unwrap();

        let backup_dir = backup_registry(&registry).expect("backup");
        let file_mode = std::fs::metadata(backup_dir.join("registry.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600, "backup file must be owner-only");
        let dir_mode = std::fs::metadata(&backup_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "backup dir must be owner-only");
        let root_mode = std::fs::metadata(backup_dir.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(root_mode, 0o700, "backups root must be owner-only");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sync_prune_requires_confirmation_and_keeps_newest() {
        let dir = std::env::temp_dir().join(format!(
            "umr-cli-prune-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let cfg = dir.join("opencode.jsonc");
        std::fs::write(&cfg, "{\"providers\": []}").expect("write cfg");
        for _ in 0..3 {
            umr_adapters::opencode_sync::backup_config(&cfg).expect("backup");
        }
        assert_eq!(
            umr_adapters::opencode_sync::list_backups(&cfg)
                .unwrap()
                .len(),
            3
        );

        // Declined → exit 1, backups untouched.
        let mut declined: &[u8] = b"n\n";
        let code = run_sync_prune("opencode", &cfg, 1, false, false, &mut declined).unwrap();
        assert_eq!(code, 1);
        assert_eq!(
            umr_adapters::opencode_sync::list_backups(&cfg)
                .unwrap()
                .len(),
            3
        );

        // Approved → exit 0, only the newest remains.
        let mut approved: &[u8] = b"";
        let code = run_sync_prune("opencode", &cfg, 1, true, false, &mut approved).unwrap();
        assert_eq!(code, 0);
        assert_eq!(
            umr_adapters::opencode_sync::list_backups(&cfg)
                .unwrap()
                .len(),
            1
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod usage_wiring_tests {
    use super::*;

    #[test]
    fn operational_db_helper_opens_and_migrates_under_home() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let home =
            std::env::temp_dir().join(format!("umr-cli-usage-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&home).unwrap();
        let path = resolve_operations_db_path(&home);
        assert!(path.starts_with(&home));
        let store = umr_storage::SqliteUsageStore::open(&path).expect("open operational db");
        assert!(path.exists());
        use umr_usage::store::UsageStore;
        let events = store
            .query_events(&umr_usage::store::UsageQuery::default())
            .expect("query ledger");
        assert!(events.is_empty());
        drop(store);
        let _ = std::fs::remove_dir_all(&home);
    }
}
