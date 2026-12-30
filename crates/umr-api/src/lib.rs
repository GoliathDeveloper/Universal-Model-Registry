//! UMR loopback local HTTP API + embedded static browser UI (M6 increment 6a).
//!
//! Fully **synchronous** (no tokio/axum/hyper): the listener is
//! `std::net::TcpListener` with one thread per connection, and the HTTP/1.1
//! codec is reused from `umr_gateway` ([`umr_gateway::parse_http_request`] /
//! [`umr_gateway::write_http_response`]).
//!
//! The API is a thin transport over the existing service crates — it calls
//! `umr_config` (load/save/validate), `umr_adapters` (detect/parse/import/sync/
//! rollback) and `umr_core` domain constructors directly. No business logic is
//! re-implemented here beyond the CLI's import credential-mapping rule, which is
//! mirrored verbatim (environment references become `SecretRef`s; literal
//! secrets are never persisted).
//!
//! ## Security model
//!
//! * **Loopback only.** [`is_loopback_host`] rejects anything other than
//!   `localhost`, `::1` or a loopback `IpAddr`; the binary refuses to bind a
//!   non-loopback host.
//! * **No raw secret values.** Provider responses carry `authentication` as a
//!   type + `secret_ref` (`store:key`) reference only; `Other(_)` auth values
//!   are never echoed. Import/inspect responses expose credential *status
//!   kinds* and labels, never literal values. Errors never echo body secrets.
//! * **CSRF.** No CORS headers are ever sent. Every `POST` requires
//!   `Content-Type: application/json` and a JSON object body, so a browser
//!   cannot issue a cross-origin "simple" request; a cross-origin
//!   `application/json` POST triggers a (failing) preflight.
//! * **Confirmation gate.** Every mutating route requires `"confirm": true` in
//!   the body; missing/false confirmation returns `400` and writes nothing.
//! * **Backup before write + serialized writes.** Registry mutations take a
//!   backup under `<registry-dir>/.umr-backups/` (`0o700` dir / `0o600` file on
//!   Unix) before an atomic `save_registry`. Writes are serialized behind a
//!   process-local `Mutex`. Read-only routes never write.
//! * **Body cap.** Requests are capped at 8 MiB ([`MAX_BODY_BYTES`]).

use std::fs;
use std::io;
use std::net::{IpAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use umr_adapters::{
    adapter_for, apply_opencode_go_registration, classify_credential_expr, credential_statuses,
    detect_aider_in, detect_claude_in, detect_codex_in, detect_gemini_in, detect_opencode_go_in,
    detect_opencode_in, detect_pi_in, parse_config_with_opencode_go,
    plan_import_from_text_with_opencode_go, plan_opencode_go_registration, plan_opencode_sync,
    plan_pi_changes_from_registry, read_opencode_config, read_pi_config, AgentInstallation,
    AgentKind, CredentialExpression, ImportProposal, Ownership, ParsedAgentConfig,
    ProposedOwnership,
};
use umr_core::agent::{Agent, SyncMode};
use umr_core::deployment::{Capabilities, Deployment, Limits, Pricing};
use umr_core::model::{MetadataSource, Modality, Model};
use umr_core::profile::{Generation, GenerationPreference, Profile};
use umr_core::protocol::ProtocolId;
use umr_core::provider::{Authentication, Provider, ProviderKind};
use umr_core::registry::Registry;
use umr_core::secret::{parse_secret_ref, SecretRef, SecretStore};
use umr_gateway::{
    parse_http_request, write_http_response, GatewayHandle, HttpRequest, HttpResponse,
    ReqwestTransport, MAX_BODY_BYTES,
};
use umr_providers::{
    discover_with_status, import_local_servers, plan_local_sync, LocalServer, LocalServerConnector,
    LocalServerStatus, ServerStats,
};

pub mod assets;
mod memory_routes;
pub mod usage_routes;
pub use umr_storage::usage_sink_bridge;

/// Maximum accepted request body (8 MiB), shared with the gateway codec.
pub const MAX_BODY_BYTES_LIMIT: usize = MAX_BODY_BYTES;

/// Read/write timeout applied to each client connection.
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(30);

/// Monotonic counter for unique backup directory names within a process.
static BACKUP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Default loopback port for an in-interface started gateway.
pub const DEFAULT_GATEWAY_PORT: u16 = 8765;

/// Pi provider extension source (UMR gateway discovery via `refreshModels`).
const PI_EXTENSION_SOURCE: &str = include_str!("../../../extensions/pi/umr-gateway.ts");

/// Well-known local inference-server base URLs (mirrors `umr-cli`'s list).
const WELL_KNOWN_LOCAL_URLS: &[&str] = &[
    "http://127.0.0.1:8000", // oMLX
    "http://localhost:8080", // llama.cpp
    "http://localhost:8888", // mlx_lm
];

/// Short per-endpoint timeout for API discovery probes so unreachable servers
/// never hang a request thread.
const LOCAL_PROBE_TIMEOUT: Duration = Duration::from_millis(1500);

/// Note returned by the non-destructive local apply endpoint about removals.
const LOCAL_REMOVAL_NOTE: &str =
    "Removals are not applied by this API; use `umr local apply` to review and confirm removals.";

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// A JSON API error: rendered as `{"error":{"type":..,"message":..}}`.
#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct ApiError {
    /// HTTP status code.
    pub status: u16,
    /// Stable error type string for the JSON envelope.
    pub kind: &'static str,
    /// Human-readable message (never contains secret values).
    pub message: String,
}

impl ApiError {
    /// Construct an error with an explicit status and type.
    pub fn new(status: u16, kind: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            kind,
            message: message.into(),
        }
    }

    fn bad_request(message: impl Into<String>) -> Self {
        Self::new(400, "invalid_request_error", message)
    }

    fn not_found(message: impl Into<String>) -> Self {
        Self::new(404, "not_found_error", message)
    }

    fn conflict(message: impl Into<String>) -> Self {
        Self::new(409, "conflict_error", message)
    }

    fn internal(message: impl Into<String>) -> Self {
        Self::new(500, "server_error", message)
    }

    fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(401, "authentication_error", message)
    }

    fn forbidden(message: impl Into<String>) -> Self {
        Self::new(403, "permission_error", message)
    }
}

fn method_not_allowed(allowed: &str) -> ApiError {
    ApiError::new(
        405,
        "method_not_allowed",
        format!("method not allowed; allowed: {allowed}"),
    )
}

fn map_core_err(e: umr_core::Error) -> ApiError {
    match e {
        umr_core::Error::Validation(_)
        | umr_core::Error::Parse(_)
        | umr_core::Error::Referential(_)
        | umr_core::Error::DuplicateId(_)
        | umr_core::Error::InvalidId { .. } => ApiError::new(400, "registry_error", e.to_string()),
        _ => ApiError::new(500, "registry_error", e.to_string()),
    }
}

// ---------------------------------------------------------------------------
// Server state
// ---------------------------------------------------------------------------

/// The loopback API service: one registry path + process-local state.
///
/// `handle` is pure over the filesystem (with a temp-dir fixture the whole
/// route surface is unit-testable without a socket).
pub struct Api {
    registry_path: PathBuf,
    home: PathBuf,
    write_lock: Mutex<()>,
    history: Mutex<Vec<Value>>,
    /// In-process gateway handle, shared across connection threads so the API
    /// can start, query and stop the loopback gateway.
    gateway: Arc<Mutex<Option<GatewayHandle>>>,
    /// Canonical usage ledger store (SQLite operational database).
    usage_store: Arc<umr_storage::SqliteUsageStore>,
    /// Resolved operational DB path (also exposed for diagnostics/tests).
    operations_db_path: PathBuf,
    /// OpenRouter billing HTTP transport (production reqwest by default;
    /// injectable fake for tests). Holds no credential material.
    openrouter_http: Arc<dyn umr_usage::BillingHttp>,
    /// Secret backend used to resolve OpenRouter `SecretRef`s at call time
    /// (environment refs resolve directly; keychain/store refs use this).
    secrets_backend: Arc<dyn umr_secrets::SecretStoreBackend>,
    /// Cross-request cache for `GET /analytics/meta` (safe non-secret catalog).
    openrouter_analytics_meta_cache:
        Mutex<Option<umr_usage::openrouter::analytics_client::CachedAnalyticsMeta>>,
    /// When true (non-loopback bind), every `/api/v1/*` request requires a
    /// valid admin-scope bearer token from the remote-access key store.
    require_auth: bool,
    /// Optional loopback port probed for an externally-managed UMR gateway
    /// (standalone `umr serve` background service). `None` disables probing
    /// (default for tests); production binaries enable `DEFAULT_GATEWAY_PORT`.
    external_gateway_port: Option<u16>,
}

impl std::fmt::Debug for Api {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Api")
            .field("registry_path", &self.registry_path)
            .field("home", &self.home)
            .field("operations_db_path", &self.operations_db_path)
            .finish()
    }
}

impl Api {
    /// Create an API bound to `registry_path` using `$HOME` for agent detection.
    pub fn new(registry_path: impl Into<PathBuf>) -> Self {
        let home = std::env::var("HOME")
            .ok()
            .filter(|h| !h.is_empty())
            .or_else(|| std::env::var("USERPROFILE").ok().filter(|h| !h.is_empty()))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        Self::with_home(registry_path, home)
    }

    /// Create an API with an explicit home directory (testable detection).
    ///
    /// Also opens the operational SQLite database at the resolved path
    /// (`$UMR_OPERATIONS_DB` override, else
    /// `<home>/.local/share/umr/operations.sqlite`, owner-only `0o600`),
    /// falling back to an in-memory migrated store if the file cannot be
    /// opened.
    pub fn with_home(registry_path: impl Into<PathBuf>, home: impl Into<PathBuf>) -> Self {
        let home = home.into();
        let operations_db_path = umr_storage::resolve_operations_db_path(&home);
        let usage_store = umr_storage::SqliteUsageStore::open(&operations_db_path)
            .or_else(|_| umr_storage::SqliteUsageStore::memory())
            .expect("in-memory usage store opens");
        Self {
            registry_path: registry_path.into(),
            home,
            write_lock: Mutex::new(()),
            history: Mutex::new(Vec::new()),
            gateway: Arc::new(Mutex::new(None)),
            usage_store: Arc::new(usage_store),
            operations_db_path,
            openrouter_http: Arc::new(umr_usage::ReqwestBillingHttp::new()),
            secrets_backend: Arc::new(umr_secrets::InMemorySecretStore::new()),
            openrouter_analytics_meta_cache: Mutex::new(None),
            require_auth: false,
            external_gateway_port: None,
        }
    }

    /// Enable probing `127.0.0.1:<port>` for an externally-managed UMR gateway
    /// (e.g. the `umr serve` launchd/systemd background service). When found,
    /// status reports it as running (`managed: "external"`), start returns
    /// `already_running`, and stop refuses to kill a service it does not own.
    pub fn with_external_gateway_probe(mut self, port: u16) -> Self {
        self.external_gateway_port = Some(port);
        self
    }

    /// Inject a custom OpenRouter billing HTTP transport (tests/embedders).
    /// Keeps the default production `ReqwestBillingHttp` when unused.
    pub fn with_openrouter_http(mut self, http: Arc<dyn umr_usage::BillingHttp>) -> Self {
        self.openrouter_http = http;
        self
    }

    /// Inject a secret backend used to resolve OpenRouter `SecretRef`s.
    /// `environment:` refs still resolve directly from the process environment.
    pub fn with_secrets_backend(
        mut self,
        backend: Arc<dyn umr_secrets::SecretStoreBackend>,
    ) -> Self {
        self.secrets_backend = backend;
        self
    }

    /// Require a valid admin-scope bearer token on `/api/v1/*` (used when the
    /// API is bound to a non-loopback address via `--allow-remote`).
    pub fn with_require_auth(mut self, required: bool) -> Self {
        self.require_auth = required;
        self
    }

    /// Path of the remote-access key store (`<home>/.config/umr/remote-keys.json`).
    fn remote_keys_path(&self) -> PathBuf {
        umr_secrets::remote_keys::default_remote_keys_path(&self.home)
    }

    /// Require a valid admin-scope bearer token for management requests.
    fn authorize_admin(&self, req: &HttpRequest) -> Result<(), ApiError> {
        let unauthorized = || {
            ApiError::unauthorized(
                "missing or invalid API key (send Authorization: Bearer <token>)",
            )
        };
        let header = req
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
            .map(|(_, v)| v.trim().to_string())
            .ok_or_else(unauthorized)?;
        let (scheme, rest) = header.split_once(' ').ok_or_else(unauthorized)?;
        if !scheme.eq_ignore_ascii_case("bearer") {
            return Err(unauthorized());
        }
        let token = rest.trim();
        if token.is_empty() {
            return Err(unauthorized());
        }
        let record = umr_secrets::remote_keys::authenticate_at(&self.remote_keys_path(), token)
            .ok_or_else(unauthorized)?;
        if record.scope != umr_secrets::remote_keys::KeyScope::Admin {
            return Err(ApiError::forbidden(
                "this API key is gateway-scoped; the management API requires an admin key",
            ));
        }
        Ok(())
    }

    /// Canonical usage store backing `/api/v1/usage/*`.
    pub fn usage_store(&self) -> &umr_storage::SqliteUsageStore {
        &self.usage_store
    }

    /// Resolved operational SQLite database path.
    pub fn operations_db_path(&self) -> &Path {
        &self.operations_db_path
    }

    /// The registry file this API reads and writes.
    pub fn registry_path(&self) -> &Path {
        &self.registry_path
    }

    fn lock_write(&self) -> MutexGuard<'_, ()> {
        match self.write_lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn lock_gateway(&self) -> MutexGuard<'_, Option<GatewayHandle>> {
        match self.gateway.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        }
    }

    fn record_run(&self, kind: &str, detail: Value) {
        let entry = json!({
            "kind": kind,
            "at": unix_secs(),
            "detail": detail,
        });
        if let Ok(mut history) = self.history.lock() {
            history.push(entry);
            if history.len() > 200 {
                let excess = history.len() - 200;
                history.drain(0..excess);
            }
        }
    }

    // -- HTTP entry point ---------------------------------------------------

    /// Handle one HTTP request and return the response to write.
    pub fn handle(&self, req: &HttpRequest) -> HttpResponse {
        let method = req.method.to_ascii_uppercase();
        let (path, query) = match req.path.split_once('?') {
            Some((p, q)) => (p, q),
            None => (req.path.as_str(), ""),
        };

        // DNS-rebinding / CSRF hardening: reject foreign Host headers and
        // foreign-Origin state-changing requests.
        if let Some(host) = req
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("host"))
            .map(|(_, v)| v.as_str())
        {
            if !umr_secrets::remote_keys::host_header_allowed(host) {
                return error_response(ApiError::forbidden("host header not allowed"));
            }
        }
        if !matches!(method.as_str(), "GET" | "HEAD" | "OPTIONS") {
            if let Some(origin) = req
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("origin"))
                .map(|(_, v)| v.as_str())
            {
                if !umr_secrets::remote_keys::origin_header_allowed(origin) {
                    return error_response(ApiError::forbidden("origin not allowed"));
                }
            }
        }

        if let Some((content_type, body)) = assets::static_asset(path) {
            if method != "GET" {
                return error_response(method_not_allowed("GET"));
            }
            let mut resp = HttpResponse::new(200);
            resp.headers
                .push(("Content-Type".to_string(), content_type.to_string()));
            resp.headers
                .push(("Cache-Control".to_string(), "no-store".to_string()));
            resp.body = body.as_bytes().to_vec();
            return resp;
        }

        if !path.starts_with("/api/") {
            return error_response(ApiError::not_found(format!("not found: {path}")));
        }

        // When bound remotely, every management API request needs an admin key.
        if self.require_auth {
            if let Err(e) = self.authorize_admin(req) {
                return error_response(e);
            }
        }

        match self.route_api(&method, path, query, req) {
            Ok(value) => HttpResponse::json(200, &value),
            Err(e) => error_response(e),
        }
    }

    fn route_api(
        &self,
        method: &str,
        path: &str,
        query: &str,
        req: &HttpRequest,
    ) -> Result<Value, ApiError> {
        // Remote-access API keys (management UI + remote auth).
        if path == "/api/v1/remote-keys" {
            return match method {
                "GET" => self.list_remote_keys(),
                "POST" => self.create_remote_key(req),
                _ => Err(method_not_allowed("GET, POST")),
            };
        }
        if let Some(rest) = path.strip_prefix("/api/v1/remote-keys/") {
            if !rest.is_empty() && !rest.contains('/') {
                let id = decode_path_id(rest)?;
                return match method {
                    "DELETE" => self.delete_remote_key(&id, req),
                    _ => Err(method_not_allowed("DELETE")),
                };
            }
        }
        // Static agent-collection action: POST /api/v1/agents/refresh-models
        // must come before the dynamic /api/v1/agents/{id} handling.
        if path == "/api/v1/agents/refresh-models" {
            if method != "POST" {
                return Err(method_not_allowed("POST"));
            }
            return self.refresh_agent_models(req);
        }
        // Dynamic agent routes: POST /api/v1/agents/{id}/inspect and
        // GET/PUT/DELETE /api/v1/agents/{id}.
        if let Some(rest) = path.strip_prefix("/api/v1/agents/") {
            if rest == "pi/extension" {
                return match method {
                    "GET" => self.pi_extension_status(),
                    "POST" => self.install_pi_extension(req),
                    _ => Err(method_not_allowed("GET, POST")),
                };
            }
            if let Some(id) = rest.strip_suffix("/inspect") {
                if !id.is_empty() && !id.contains('/') {
                    if method != "POST" {
                        return Err(method_not_allowed("POST"));
                    }
                    return self.inspect_agent(id, req);
                }
            }
            if let Some(id) = rest.strip_suffix("/default-model") {
                if !id.is_empty() && !id.contains('/') {
                    if method != "POST" {
                        return Err(method_not_allowed("POST"));
                    }
                    return self.set_agent_default_model(id, req);
                }
            }
            if !rest.is_empty() && !rest.contains('/') {
                let id = decode_path_id(rest)?;
                return match method {
                    "GET" => self.get_agent(&id),
                    "PUT" => self.update_agent(&id, req),
                    "DELETE" => self.delete_agent(&id, req),
                    _ => Err(method_not_allowed("GET, PUT, DELETE")),
                };
            }
        }
        if let Some(rest) = path.strip_prefix("/api/v1/providers/") {
            if !rest.is_empty() && !rest.contains('/') {
                let id = decode_path_id(rest)?;
                return match method {
                    "GET" => self.get_provider(&id),
                    "PUT" => self.update_provider(&id, req),
                    "DELETE" => self.delete_provider(&id, req),
                    _ => Err(method_not_allowed("GET, PUT, DELETE")),
                };
            }
        }
        if let Some(rest) = path.strip_prefix("/api/v1/models/") {
            if !rest.is_empty() && !rest.contains('/') {
                let id = decode_path_id(rest)?;
                return match method {
                    "GET" => self.get_model(&id),
                    "PUT" => self.update_model(&id, req),
                    "DELETE" => self.delete_model(&id, req),
                    _ => Err(method_not_allowed("GET, PUT, DELETE")),
                };
            }
        }
        if let Some(rest) = path.strip_prefix("/api/v1/deployments/") {
            if !rest.is_empty() && !rest.contains('/') {
                let id = decode_path_id(rest)?;
                return match method {
                    "GET" => self.get_deployment(&id),
                    "PUT" => self.update_deployment(&id, req),
                    "DELETE" => self.delete_deployment(&id, req),
                    _ => Err(method_not_allowed("GET, PUT, DELETE")),
                };
            }
        }
        if let Some(rest) = path.strip_prefix("/api/v1/profiles/") {
            // `/profiles/use` is a static route handled below.
            if rest != "use" && !rest.is_empty() && !rest.contains('/') {
                let id = decode_path_id(rest)?;
                return match method {
                    "GET" => self.get_profile(&id),
                    "PUT" => self.update_profile(&id, req),
                    "DELETE" => self.delete_profile(&id, req),
                    _ => Err(method_not_allowed("GET, PUT, DELETE")),
                };
            }
        }

        match path {
            "/api/v1/summary" => {
                require_method(method, "GET")?;
                self.get_summary()
            }
            "/api/v1/providers" => match method {
                "GET" => self.get_providers(),
                "POST" => self.create_provider(req),
                _ => Err(method_not_allowed("GET, POST")),
            },
            "/api/v1/providers/opencode-go/register" => {
                require_method(method, "POST")?;
                self.register_opencode_go(req)
            }
            "/api/v1/models" => match method {
                "GET" => self.get_models(),
                "POST" => self.create_model(req),
                _ => Err(method_not_allowed("GET, POST")),
            },
            "/api/v1/deployments" => match method {
                "GET" => self.get_deployments(),
                "POST" => self.create_deployment(req),
                _ => Err(method_not_allowed("GET, POST")),
            },
            "/api/v1/profiles" => match method {
                "GET" => self.get_profiles(),
                "POST" => self.create_profile(req),
                _ => Err(method_not_allowed("GET, POST")),
            },
            "/api/v1/profiles/use" => {
                require_method(method, "POST")?;
                self.use_profile(req)
            }
            "/api/v1/agents" => match method {
                "GET" => Ok(self.get_agents()),
                "POST" => self.create_agent(req),
                _ => Err(method_not_allowed("GET, POST")),
            },
            "/api/v1/import/plan" => {
                require_method(method, "POST")?;
                self.import_plan(req)
            }
            "/api/v1/import/apply" => {
                require_method(method, "POST")?;
                self.import_apply(req)
            }
            "/api/v1/sync/plan" => {
                require_method(method, "POST")?;
                self.sync_plan(req)
            }
            "/api/v1/sync/apply" => {
                require_method(method, "POST")?;
                self.sync_apply(req)
            }
            "/api/v1/sync/rollback" => {
                require_method(method, "POST")?;
                self.sync_rollback(req)
            }
            "/api/v1/sync/history" => {
                require_method(method, "GET")?;
                Ok(self.sync_history(query))
            }
            "/api/v1/settings" => match method {
                "GET" => self.get_settings(),
                "PUT" => self.update_settings(req),
                _ => Err(method_not_allowed("GET, PUT")),
            },
            "/api/v1/settings/validate" => {
                require_method(method, "POST")?;
                self.validate_settings(req)
            }
            "/api/v1/desktop/preferences" => match method {
                "GET" => self.get_desktop_preferences(),
                "PUT" => self.update_desktop_preferences(req),
                _ => Err(method_not_allowed("GET, PUT")),
            },
            "/api/v1/stats" => {
                require_method(method, "GET")?;
                self.get_stats()
            }
            "/api/v1/discovery/local" => {
                require_method(method, "GET")?;
                self.get_discovery_local(query)
            }
            "/api/v1/discovery/local/apply" => {
                require_method(method, "POST")?;
                self.apply_discovery_local(req)
            }
            "/api/v1/arcadedb/status" => {
                require_method(method, "GET")?;
                self.arcadedb_status()
            }
            "/api/v1/memory/import" => {
                require_method(method, "POST")?;
                self.memory_import(req)
            }
            "/api/v1/memory/migrate" => {
                require_method(method, "POST")?;
                self.memory_migrate(req)
            }
            "/api/v1/memory/query" => {
                require_method(method, "POST")?;
                self.memory_query(req)
            }
            "/api/v1/gateway/status" => {
                require_method(method, "GET")?;
                self.get_gateway_status()
            }
            "/api/v1/gateway/start" => {
                require_method(method, "POST")?;
                self.start_gateway(req)
            }
            "/api/v1/gateway/stop" => {
                require_method(method, "POST")?;
                self.stop_gateway(req)
            }
            "/api/v1/usage/events" => match method {
                "GET" => self.usage_events(query),
                "POST" => self.usage_events_ingest(req),
                _ => Err(method_not_allowed("GET, POST")),
            },
            "/api/v1/usage/integrations" => {
                require_method(method, "GET")?;
                self.usage_integrations()
            }
            "/api/v1/usage/summary" => {
                require_method(method, "GET")?;
                self.usage_summary(query)
            }
            "/api/v1/usage/fx" => {
                require_method(method, "GET")?;
                usage_routes::usage_fx()
            }
            "/api/v1/usage/reports" => {
                require_method(method, "GET")?;
                self.usage_reports(query)
            }
            "/api/v1/usage/compare" => {
                require_method(method, "GET")?;
                self.usage_compare(query)
            }
            "/api/v1/usage/allowances" => {
                require_method(method, "GET")?;
                self.usage_allowances(query)
            }
            "/api/v1/usage/snapshots" => {
                require_method(method, "GET")?;
                self.usage_snapshots(query)
            }
            "/api/v1/usage/fixed-charges" => match method {
                "GET" => self.usage_fixed_charges(query),
                "POST" => self.usage_fixed_charges_create(req),
                _ => Err(method_not_allowed("GET, POST")),
            },
            "/api/v1/usage/outcomes" => match method {
                "GET" => self.usage_outcomes(query),
                "POST" => self.usage_outcomes_create(req),
                _ => Err(method_not_allowed("GET, POST")),
            },
            "/api/v1/usage/adapter-events" => {
                require_method(method, "GET")?;
                self.usage_adapter_events(query)
            }
            "/api/v1/usage/prune" => {
                require_method(method, "POST")?;
                self.usage_prune(req)
            }
            "/api/v1/usage/opencode-go/poll" => {
                require_method(method, "POST")?;
                self.usage_opencode_go_poll(req)
            }
            "/api/v1/usage/ingest/run" => {
                require_method(method, "POST")?;
                self.usage_ingest_run(req)
            }
            p if p.starts_with("/api/v1/usage/openrouter/") => {
                let sub = p
                    .strip_prefix("/api/v1/usage/openrouter/")
                    .unwrap_or_default();
                self.usage_openrouter_route(method, sub, query, req)
            }
            _ => Err(ApiError::not_found(format!("not found: {path}"))),
        }
    }

    // -- Registry helpers ---------------------------------------------------

    fn load_or_new(&self) -> Result<Registry, ApiError> {
        if self.registry_path.exists() {
            umr_config::load_registry(&self.registry_path).map_err(map_core_err)
        } else {
            Ok(Registry::new())
        }
    }

    fn backup_registry(&self) -> Result<Option<String>, ApiError> {
        if !self.registry_path.exists() {
            return Ok(None);
        }
        let parent = self
            .registry_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        let root = parent.join(".umr-backups");
        fs::create_dir_all(&root)
            .map_err(|e| ApiError::internal(format!("could not create backup directory: {e}")))?;
        let _ = restrict_dir(&root);

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let counter = BACKUP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let target = root.join(format!("registry-{nanos}-{counter}"));
        fs::create_dir_all(&target)
            .map_err(|e| ApiError::internal(format!("could not create backup directory: {e}")))?;
        let _ = restrict_dir(&target);
        let dest = target.join("registry.json");
        fs::copy(&self.registry_path, &dest)
            .map_err(|e| ApiError::internal(format!("could not copy registry backup: {e}")))?;
        let _ = restrict_file(&dest);
        Ok(Some(target.display().to_string()))
    }

    fn save_registry(&self, reg: &Registry) -> Result<(), ApiError> {
        if let Some(parent) = self.registry_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| {
                    ApiError::internal(format!("could not create registry directory: {e}"))
                })?;
            }
        }
        umr_config::save_registry(&self.registry_path, reg, "  ").map_err(map_core_err)
    }

    fn summary_value(&self, reg: &Registry, errors: &[String]) -> Value {
        json!({
            "registry": self.registry_path.display().to_string(),
            "providers": reg.providers.len(),
            "models": reg.models.len(),
            "deployments": reg.deployments.len(),
            "profiles": reg.profiles.len(),
            "agents": reg.agents.len(),
            "settings": settings_json(reg),
            "errors": errors,
        })
    }

    fn current_summary(&self, reg: &Registry) -> Value {
        let errors = reg.validate_references();
        self.summary_value(reg, &errors)
    }

    // -- Read-only routes ---------------------------------------------------

    fn get_summary(&self) -> Result<Value, ApiError> {
        let reg = self.load_or_new()?;
        Ok(self.current_summary(&reg))
    }

    fn get_providers(&self) -> Result<Value, ApiError> {
        let reg = self.load_or_new()?;
        let providers: Vec<Value> = reg
            .providers
            .iter()
            .map(|(id, p)| provider_json(id, p))
            .collect();
        Ok(json!({ "providers": providers }))
    }

    fn get_models(&self) -> Result<Value, ApiError> {
        let reg = self.load_or_new()?;
        let models: Vec<Value> = reg.models.iter().map(|(id, m)| with_id(id, m)).collect();
        Ok(json!({ "models": models }))
    }

    fn get_deployments(&self) -> Result<Value, ApiError> {
        let reg = self.load_or_new()?;
        let deployments: Vec<Value> = reg
            .deployments
            .iter()
            .map(|(id, d)| with_id(id, d))
            .collect();
        Ok(json!({ "deployments": deployments }))
    }

    fn get_profiles(&self) -> Result<Value, ApiError> {
        let reg = self.load_or_new()?;
        let default_profile = reg.settings.default_profile.clone();
        let profiles: Vec<Value> = reg.profiles.iter().map(|(id, p)| with_id(id, p)).collect();
        Ok(json!({
            "default_profile": default_profile,
            "profiles": profiles,
        }))
    }

    fn get_agents(&self) -> Value {
        const KNOWN: [(&str, &str); 6] = [
            ("opencode", "OpenCode"),
            ("pi", "Pi"),
            ("aider", "Aider"),
            ("codex", "Codex"),
            ("claude", "Claude"),
            ("gemini", "Gemini"),
        ];
        let agents: Vec<Value> = KNOWN
            .iter()
            .map(|(id, display_name)| match *id {
                "opencode" => agent_entry(id, display_name, detect_opencode_in(&self.home)),
                "pi" => agent_entry(id, display_name, detect_pi_in(&self.home)),
                "aider" => agent_entry(id, display_name, detect_aider_in(&self.home)),
                "codex" => agent_entry(id, display_name, detect_codex_in(&self.home)),
                "claude" => agent_entry(id, display_name, detect_claude_in(&self.home)),
                "gemini" => agent_entry(id, display_name, detect_gemini_in(&self.home)),
                _ => unreachable!("all six known agents have detectors"),
            })
            .collect();
        let registry_agents: Vec<Value> = self
            .load_or_new()
            .map(|reg| reg.agents.iter().map(|(id, a)| with_id(id, a)).collect())
            .unwrap_or_default();
        json!({
            "agents": agents,
            "registry_agents": registry_agents,
            "opencode_go": {
                "provider_id": umr_adapters::OPENCODE_GO_PROVIDER_ID,
                "display_name": umr_adapters::OPENCODE_GO_DISPLAY_NAME,
                "base_url": umr_adapters::OPENCODE_GO_BASE_URL,
                "env_var": umr_adapters::OPENCODE_GO_ENV_VAR,
                "detected": detect_opencode_go_in(&self.home),
            }
        })
    }

    // -- Inspect ------------------------------------------------------------

    fn inspect_agent(&self, agent_id: &str, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        let adapter = adapter_for(agent_id).ok_or_else(|| {
            ApiError::bad_request(format!(
                "unknown or unsupported agent '{agent_id}'; known agents: opencode, pi, aider, codex, claude, gemini"
            ))
        })?;

        let config_file = match optional_str(&body, "config_file")? {
            Some(path) => expand_home_path(&path, &self.home),
            None => self.default_config_path(agent_id).ok_or_else(|| {
                ApiError::bad_request(format!(
                    "config_file is required (no {agent_id} installation detected)"
                ))
            })?,
        };
        let text = fs::read_to_string(&config_file).map_err(|e| {
            ApiError::bad_request(format!(
                "failed to read config file {}: {e}",
                config_file.display()
            ))
        })?;
        let detected = adapter.agent() == AgentKind::Pi && detect_opencode_go_in(&self.home);
        let parsed =
            parse_config_with_opencode_go(adapter.as_ref(), &text, detected).map_err(|e| {
                ApiError::bad_request(format!(
                    "failed to parse config file {}: {e}",
                    config_file.display()
                ))
            })?;
        let ownerships: Vec<(String, ProposedOwnership)> = adapter
            .import_providers(&parsed)
            .into_iter()
            .map(|(p, o)| (p.id, o))
            .collect();
        let providers: Vec<Value> = parsed
            .providers
            .iter()
            .map(|p| {
                let ownership = lookup_ownership(&ownerships, &p.id);
                json!({
                    "id": p.id,
                    "display_name": p.display_name,
                    "base_url": p.base_url,
                    "models": p.models,
                    "ownership": ownership,
                    "credential_status": classify_credential_expr(&p.credential),
                })
            })
            .collect();
        let credentials: Vec<Value> = credential_statuses(&parsed)
            .iter()
            .map(|c| {
                json!({
                    "provider": c.provider,
                    "label": c.label,
                    "status": c.status,
                })
            })
            .collect();
        let notes = adapter.import_notes(&parsed);
        Ok(json!({
            "agent": agent_id,
            "config_file": config_file.display().to_string(),
            "format": format!("{:?}", parsed.format).to_lowercase(),
            "providers": providers,
            "credentials": credentials,
            "notes": {
                "conflicts": notes.conflicts,
                "unsupported": notes.unsupported,
            },
        }))
    }

    fn default_config_path(&self, agent_id: &str) -> Option<PathBuf> {
        let installations = match AgentKind::try_from_id(agent_id) {
            Some(AgentKind::OpenCode) => detect_opencode_in(&self.home).ok(),
            Some(AgentKind::Pi) => detect_pi_in(&self.home).ok(),
            Some(AgentKind::Aider) => detect_aider_in(&self.home).ok(),
            Some(AgentKind::Codex) => detect_codex_in(&self.home).ok(),
            Some(AgentKind::Claude) => detect_claude_in(&self.home).ok(),
            Some(AgentKind::Gemini) => detect_gemini_in(&self.home).ok(),
            None => None,
        }?;
        installations
            .first()
            .and_then(|i| i.config_paths.first())
            .map(PathBuf::from)
    }

    /// `POST /api/v1/agents/{id}/default-model` — set the tool's default model
    /// to `<provider>/<model>` in its own config:
    ///
    /// * OpenCode — top-level `"model"` in its config file;
    /// * Pi — `defaultProvider` / `defaultModel` in the sibling `settings.json`.
    ///
    /// Backs up the config file first (when it exists) and writes atomically.
    /// Only agents with a config writer (opencode, pi) are supported; other
    /// agents return a 400.
    fn set_agent_default_model(
        &self,
        agent_id: &str,
        req: &HttpRequest,
    ) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let provider = required_str(&body, "provider")?;
        let model = required_str(&body, "model")?;
        let models: Option<Vec<String>> = match body.get("models") {
            None | Some(Value::Null) => None,
            Some(Value::Array(items)) => {
                let mut out: Vec<String> = Vec::with_capacity(items.len());
                for item in items {
                    let s = item
                        .as_str()
                        .filter(|s| !s.trim().is_empty())
                        .ok_or_else(|| {
                            ApiError::bad_request(
                                "field 'models' must be an array of non-empty strings",
                            )
                        })?;
                    if !out.iter().any(|m| m == s) {
                        out.push(s.to_string());
                    }
                }
                Some(out)
            }
            Some(_) => {
                return Err(ApiError::bad_request(
                    "field 'models' must be an array of strings",
                ))
            }
        };
        let config_file = match optional_str(&body, "config_file")? {
            Some(path) => expand_home_path(&path, &self.home),
            None => self.default_config_path(agent_id).ok_or_else(|| {
                ApiError::bad_request(format!(
                    "config_file is required (no {agent_id} installation detected)"
                ))
            })?,
        };

        let _guard = self.lock_write();
        let backups: Vec<String> = match agent_id {
            "opencode" => {
                let b = umr_adapters::apply_opencode_default_model(&config_file, &provider, &model)
                    .map_err(|e| {
                        ApiError::internal(format!("could not update OpenCode config: {e}"))
                    })?;
                vec![b.id]
            }
            "pi" => {
                let base_url = self
                    .load_or_new()
                    .ok()
                    .and_then(|reg| reg.providers.get(&provider).map(|p| p.base_url.clone()));
                let bs = umr_adapters::apply_pi_default_model(
                    &config_file,
                    &provider,
                    &model,
                    base_url.as_deref(),
                    models.as_deref(),
                )
                .map_err(|e| {
                    ApiError::internal(format!("could not update Pi config/settings: {e}"))
                })?;
                bs.into_iter().map(|b| b.id).collect()
            }
            _ => {
                return Err(ApiError::bad_request(format!(
                    "agent '{agent_id}' has no config writer; only opencode and pi support default-model updates"
                )))
            }
        };
        self.record_run(
            "agent_default_model",
            json!({
                "agent": agent_id,
                "provider": provider,
                "model": model,
                "models_declared": models.as_ref().map(|m| m.len()),
                "config": config_file.display().to_string(),
            }),
        );
        Ok(json!({
            "updated": true,
            "agent": agent_id,
            "provider": provider,
            "model": model,
            "config_file": config_file.display().to_string(),
            "backups": backups,
        }))
    }

    /// `POST /api/v1/agents/refresh-models` — rewrite the `umr-gateway`
    /// provider's declared model list in every detected sync-capable agent
    /// config (OpenCode, Pi) from the gateway's currently enabled models
    /// (available deployments with enabled providers and enabled models).
    ///
    /// Backs up each config before writing; agents without a `umr-gateway`
    /// provider entry are reported as not configured and left untouched.
    /// Path of the Pi provider extension installed by UMR.
    fn pi_extension_path(&self) -> PathBuf {
        self.home
            .join(".pi")
            .join("agent")
            .join("extensions")
            .join("umr-gateway.ts")
    }

    /// `GET /api/v1/agents/pi/extension` — install state of the Pi UMR-gateway
    /// provider extension (read-only).
    fn pi_extension_status(&self) -> Result<Value, ApiError> {
        let path = self.pi_extension_path();
        let installed = path.exists();
        let up_to_date = fs::read_to_string(&path)
            .map(|c| c == PI_EXTENSION_SOURCE)
            .unwrap_or(false);
        Ok(json!({
            "agent": "pi",
            "detected": detect_pi_in(&self.home).is_ok(),
            "installed": installed,
            "up_to_date": up_to_date,
            "path": path.display().to_string(),
        }))
    }

    /// `POST /api/v1/agents/pi/extension` — install or update the Pi provider
    /// extension that registers the `umr-gateway` provider with dynamic model
    /// discovery (`refreshModels` → `GET /v1/models`).
    fn install_pi_extension(&self, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let _guard = self.lock_write();
        let path = self.pi_extension_path();
        let existing = fs::read_to_string(&path).ok();
        let updated = existing.as_deref() != Some(PI_EXTENSION_SOURCE);
        if updated {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(|e| {
                    ApiError::internal(format!("could not create Pi extension directory: {e}"))
                })?;
            }
            let tmp = path.with_extension("ts.tmp");
            fs::write(&tmp, PI_EXTENSION_SOURCE)
                .map_err(|e| ApiError::internal(format!("could not write Pi extension: {e}")))?;
            fs::rename(&tmp, &path).map_err(|e| {
                let _ = fs::remove_file(&tmp);
                ApiError::internal(format!("could not install Pi extension: {e}"))
            })?;
        }
        self.record_run(
            "agents_pi_extension",
            json!({ "path": path.display().to_string(), "updated": updated }),
        );
        Ok(json!({
            "agent": "pi",
            "installed": true,
            "updated": updated,
            "detected": detect_pi_in(&self.home).is_ok(),
            "path": path.display().to_string(),
        }))
    }

    fn refresh_agent_models(&self, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;

        let _guard = self.lock_write();
        let reg = self.load_or_new()?;
        let models = gateway_model_ids(&reg);

        let mut agents = Vec::new();
        for agent in ["opencode", "pi"] {
            if agent == "pi" {
                // Pi discovers models through the installed provider extension
                // (`refreshModels` → gateway `/v1/models`).
                if detect_pi_in(&self.home).is_err() {
                    agents.push(json!({ "agent": "pi", "detected": false, "updated": false }));
                    continue;
                }
                let path = self.pi_extension_path();
                let existing = fs::read_to_string(&path).ok();
                let updated = existing.as_deref() != Some(PI_EXTENSION_SOURCE);
                let write_result: Result<(), String> = if updated {
                    (|| -> std::io::Result<()> {
                        if let Some(parent) = path.parent() {
                            fs::create_dir_all(parent)?;
                        }
                        let tmp = path.with_extension("ts.tmp");
                        fs::write(&tmp, PI_EXTENSION_SOURCE)?;
                        fs::rename(&tmp, &path)
                    })()
                    .map_err(|e| format!("could not install Pi extension: {e}"))
                } else {
                    Ok(())
                };
                match write_result {
                    Ok(()) => agents.push(json!({
                        "agent": "pi",
                        "detected": true,
                        "updated": true,
                        "extension": true,
                        "models": models.len(),
                        "config_file": path.display().to_string(),
                    })),
                    Err(e) => agents.push(json!({
                        "agent": "pi",
                        "detected": true,
                        "updated": false,
                        "error": e,
                        "config_file": path.display().to_string(),
                    })),
                }
                continue;
            }
            let Some(path) = self.default_config_path(agent) else {
                agents.push(json!({ "agent": agent, "detected": false, "updated": false }));
                continue;
            };
            let outcome = umr_adapters::refresh_opencode_models(&path, "umr-gateway");
            match outcome {
                Ok(Some(backup)) => agents.push(json!({
                    "agent": agent,
                    "detected": true,
                    "updated": true,
                    "models": models.len(),
                    "config_file": path.display().to_string(),
                    "backup": backup.id,
                })),
                Ok(None) => agents.push(json!({
                    "agent": agent,
                    "detected": true,
                    "updated": false,
                    "reason": "umr-gateway provider not configured in the agent config",
                    "config_file": path.display().to_string(),
                })),
                Err(e) => agents.push(json!({
                    "agent": agent,
                    "detected": true,
                    "updated": false,
                    "error": e.to_string(),
                    "config_file": path.display().to_string(),
                })),
            }
        }
        self.record_run(
            "agents_refresh_models",
            json!({ "gateway_models": models.len() }),
        );
        Ok(json!({
            "refreshed": true,
            "gateway_models": models,
            "agents": agents,
        }))
    }

    // -- Remote access keys ---------------------------------------------------

    /// `GET /api/v1/remote-keys` — list stored remote-access keys (hashes are
    /// never exposed; plaintext tokens are shown once at creation only).
    fn list_remote_keys(&self) -> Result<Value, ApiError> {
        let store = umr_secrets::remote_keys::RemoteKeyStore::load(&self.remote_keys_path())
            .map_err(map_core_err)?;
        let keys: Vec<Value> = store
            .keys
            .iter()
            .map(|k| {
                json!({
                    "id": k.id,
                    "label": k.label,
                    "scope": k.scope.as_str(),
                    "allow": k.allow,
                    "created_at": k.created_at,
                })
            })
            .collect();
        Ok(json!({
            "keys": keys,
            "path": self.remote_keys_path().display().to_string(),
        }))
    }

    /// `POST /api/v1/remote-keys` — create a remote-access key. The plaintext
    /// token is returned once in the response and never stored.
    fn create_remote_key(&self, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let label = required_str(&body, "label")?;
        let scope_raw = required_str(&body, "scope")?;
        let scope = umr_secrets::remote_keys::KeyScope::parse(&scope_raw)
            .ok_or_else(|| ApiError::bad_request("field 'scope' must be 'gateway' or 'admin'"))?;
        let allow: Option<Vec<String>> = match body.get("allow") {
            None | Some(Value::Null) => None,
            Some(Value::Array(items)) => {
                let mut out = Vec::with_capacity(items.len());
                for item in items {
                    let s = item.as_str().ok_or_else(|| {
                        ApiError::bad_request("field 'allow' must be an array of deployment ids")
                    })?;
                    let s = s.trim();
                    if !s.is_empty() {
                        out.push(s.to_string());
                    }
                }
                if out.is_empty() {
                    None
                } else {
                    Some(out)
                }
            }
            Some(_) => {
                return Err(ApiError::bad_request(
                    "field 'allow' must be an array of deployment ids",
                ))
            }
        };
        if scope == umr_secrets::remote_keys::KeyScope::Admin && allow.is_some() {
            return Err(ApiError::bad_request(
                "admin-scope keys have unrestricted access; omit 'allow'",
            ));
        }
        let _guard = self.lock_write();
        let path = self.remote_keys_path();
        let mut store =
            umr_secrets::remote_keys::RemoteKeyStore::load(&path).map_err(map_core_err)?;
        let created = store.create(&label, scope, allow);
        store.save(&path).map_err(map_core_err)?;
        self.record_run(
            "remote_key_create",
            json!({ "id": created.record.id, "label": created.record.label, "scope": scope.as_str() }),
        );
        Ok(json!({
            "key": {
                "id": created.record.id,
                "label": created.record.label,
                "scope": created.record.scope.as_str(),
                "allow": created.record.allow,
                "created_at": created.record.created_at,
            },
            "token": created.token,
            "path": path.display().to_string(),
        }))
    }

    /// `DELETE /api/v1/remote-keys/{id}` — revoke a remote-access key.
    fn delete_remote_key(&self, id: &str, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let _guard = self.lock_write();
        let path = self.remote_keys_path();
        let mut store =
            umr_secrets::remote_keys::RemoteKeyStore::load(&path).map_err(map_core_err)?;
        if !store.revoke(id) {
            return Err(ApiError::not_found(format!("remote key '{id}' not found")));
        }
        store.save(&path).map_err(map_core_err)?;
        self.record_run("remote_key_revoke", json!({ "id": id }));
        Ok(json!({ "revoked": true, "id": id }))
    }

    // -- Import -------------------------------------------------------------

    /// Register the OpenCode Go provider + catalog models/deployments.
    ///
    /// Mutating: requires `{"confirm": true}`, backs up an existing registry,
    /// saves atomically and is idempotent (identical entries are untouched,
    /// differing existing entries are reported as conflicts).
    fn register_opencode_go(&self, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;

        let _guard = self.lock_write();
        let mut reg = self.load_or_new()?;
        let plan = plan_opencode_go_registration(&reg);
        if !plan.has_additions() {
            let summary = self.current_summary(&reg);
            return Ok(json!({
                "applied": false,
                "provider": "opencode-go",
                "added_providers": 0,
                "added_models": 0,
                "added_deployments": 0,
                "already_present": plan.already_present,
                "conflicts": plan.conflicts,
                "backup": Value::Null,
                "summary": summary,
            }));
        }

        let backup = self.backup_registry()?;
        let (added_providers, added_models, added_deployments) =
            apply_opencode_go_registration(&mut reg, &plan);
        self.save_registry(&reg)?;
        let summary = self.current_summary(&reg);
        self.record_run(
            "opencode_go_register",
            json!({
                "provider": "opencode-go",
                "added_providers": added_providers,
                "added_models": added_models,
                "added_deployments": added_deployments,
                "backup": backup,
            }),
        );
        Ok(json!({
            "applied": true,
            "provider": "opencode-go",
            "added_providers": added_providers,
            "added_models": added_models,
            "added_deployments": added_deployments,
            "already_present": plan.already_present,
            "conflicts": plan.conflicts,
            "backup": backup,
            "summary": summary,
        }))
    }

    fn import_plan(&self, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        let agent = required_str(&body, "agent")?;
        let config_file = required_str(&body, "config_file")?;
        let config_path = expand_home_path(&config_file, &self.home);
        let (parsed, proposal, ownerships) = build_import(&agent, &config_path, &self.home)?;
        Ok(proposal_json(&proposal, &ownerships, &parsed))
    }

    fn import_apply(&self, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        let agent = required_str(&body, "agent")?;
        let config_file = required_str(&body, "config_file")?;
        require_confirm(&body)?;
        let selection = parse_provider_selection(&body)?;
        let config_path = expand_home_path(&config_file, &self.home);

        let _guard = self.lock_write();
        let (parsed, proposal, _ownerships) = build_import(&agent, &config_path, &self.home)?;
        let proposal = match selection {
            Some(ids) => filter_import_proposal(proposal, &ids)?,
            None => proposal,
        };
        let selected_providers: Vec<String> =
            proposal.providers.iter().map(|p| p.id.clone()).collect();
        let mut reg = self.load_or_new()?;
        let plan = plan_import_apply(&proposal, &parsed, &reg);

        let has_additions = !plan.add_providers.is_empty()
            || !plan.add_deployments.is_empty()
            || !plan.add_models.is_empty();

        if !has_additions {
            let summary = self.current_summary(&reg);
            return Ok(json!({
                "applied": false,
                "agent": agent,
                "config_file": config_file,
                "selected_providers": selected_providers,
                "added_providers": 0,
                "added_deployments": 0,
                "added_models": 0,
                "already_present": plan.already_present,
                "conflicts": plan.conflicts,
                "backup": Value::Null,
                "summary": summary,
            }));
        }

        let backup = self.backup_registry()?;
        let added_providers = plan.add_providers.len();
        let added_deployments = plan.add_deployments.len();
        let added_models = plan.add_models.len();
        for (id, provider) in plan.add_providers {
            reg.providers.insert(id, provider);
        }
        for (id, model) in plan.add_models {
            reg.models.entry(id).or_insert(model);
        }
        for (id, deployment) in plan.add_deployments {
            reg.deployments.insert(id, deployment);
        }
        self.save_registry(&reg)?;
        let summary = self.current_summary(&reg);
        self.record_run(
            "import_apply",
            json!({
                "agent": agent,
                "config_file": config_file,
                "selected_providers": selected_providers.clone(),
                "added_providers": added_providers,
                "added_deployments": added_deployments,
                "backup": backup,
            }),
        );
        Ok(json!({
            "applied": true,
            "agent": agent,
            "config_file": config_file,
            "selected_providers": selected_providers,
            "added_providers": added_providers,
            "added_deployments": added_deployments,
            "added_models": added_models,
            "already_present": plan.already_present,
            "conflicts": plan.conflicts,
            "backup": backup,
            "summary": summary,
        }))
    }

    // -- Sync ---------------------------------------------------------------

    fn compute_sync_plan(
        &self,
        agent: &str,
        agent_config: &Path,
        ownership: Ownership,
    ) -> Result<(AgentKind, Registry, umr_adapters::SyncPlan), ApiError> {
        let reg = self.load_or_new()?;
        let kind = sync_agent_kind(agent)?;
        let changes = match kind {
            AgentKind::OpenCode => {
                let config = read_opencode_config(agent_config).map_err(|e| {
                    ApiError::bad_request(format!(
                        "failed to read OpenCode config at {}: {e}",
                        agent_config.display()
                    ))
                })?;
                plan_opencode_sync(&reg, &config, ownership)
            }
            AgentKind::Pi => {
                let config = read_pi_config(agent_config).map_err(|e| {
                    ApiError::bad_request(format!(
                        "failed to read Pi config at {}: {e}",
                        agent_config.display()
                    ))
                })?;
                plan_pi_changes_from_registry(&reg, &config, ownership)
            }
            _ => unreachable!("sync_agent_kind filters to opencode/pi"),
        };
        let plan = umr_adapters::sync::plan_sync_plan(&changes, ownership);
        Ok((kind, reg, plan))
    }

    fn sync_plan(&self, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        let agent = required_str(&body, "agent")?;
        let agent_config = required_str(&body, "agent_config")?;
        let ownership = ownership_from_body(&body)?;
        let config_path = expand_home_path(&agent_config, &self.home);
        let (_kind, _reg, plan) = self.compute_sync_plan(&agent, &config_path, ownership)?;
        Ok(sync_plan_json(
            &agent,
            &self.registry_path,
            &config_path,
            ownership,
            &plan,
        ))
    }

    fn sync_apply(&self, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        let agent = required_str(&body, "agent")?;
        let agent_config = required_str(&body, "agent_config")?;
        let ownership = ownership_from_body(&body)?;
        require_confirm(&body)?;

        let _guard = self.lock_write();
        let config_path = expand_home_path(&agent_config, &self.home);
        let (kind, reg, plan) = self.compute_sync_plan(&agent, &config_path, ownership)?;
        if !plan.conflicts.is_empty() {
            return Err(ApiError::conflict(format!(
                "unresolved sync conflicts; nothing written: {}",
                plan.conflicts.join("; ")
            )));
        }
        let result = match kind {
            AgentKind::OpenCode => {
                umr_adapters::opencode_sync::sync_opencode(&config_path, &reg, ownership)
            }
            AgentKind::Pi => umr_adapters::sync_pi(&config_path, &reg, ownership),
            _ => unreachable!("sync_agent_kind filters to opencode/pi"),
        }
        .map_err(|e| ApiError::internal(format!("sync failed: {e}")))?;

        let backup_ids: Vec<String> = result.backups.iter().map(|b| b.id.clone()).collect();
        self.record_run(
            "sync_apply",
            json!({
                "agent": agent,
                "config": agent_config,
                "applied": result.applied,
                "changes": result.changes.len(),
                "backups": backup_ids,
            }),
        );
        Ok(json!({
            "agent": agent,
            "registry": self.registry_path.display().to_string(),
            "config": agent_config,
            "ownership": ownership,
            "applied": result.applied,
            "changes": result.changes,
            "backups": result.backups,
            "warnings": result.warnings,
        }))
    }

    fn sync_rollback(&self, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        let agent = required_str(&body, "agent")?;
        let agent_config = required_str(&body, "agent_config")?;
        let backup_id = required_str(&body, "backup_id")?;
        require_confirm(&body)?;

        let _guard = self.lock_write();
        let config_path = expand_home_path(&agent_config, &self.home);
        let kind = sync_agent_kind(&agent)?;
        let backup = locate_agent_backup(&config_path, &backup_id)?;
        match kind {
            AgentKind::OpenCode => umr_adapters::rollback_opencode(&config_path, &backup),
            AgentKind::Pi => umr_adapters::rollback_pi(&config_path, &backup),
            _ => unreachable!("sync_agent_kind filters to opencode/pi"),
        }
        .map_err(|e| ApiError::internal(format!("rollback failed: {e}")))?;

        self.record_run(
            "sync_rollback",
            json!({
                "agent": agent,
                "config": agent_config,
                "backup_id": backup.id,
            }),
        );
        Ok(json!({
            "agent": agent,
            "config": agent_config,
            "backup_id": backup.id,
            "backup_path": backup.path,
            "rolled_back": true,
        }))
    }

    fn sync_history(&self, query: &str) -> Value {
        let params = query_params(query);
        let agent_config = params
            .iter()
            .find(|(k, _)| k == "agent_config")
            .map(|(_, v)| v.clone())
            .filter(|v| !v.is_empty())
            .map(|p| expand_home_path(&p, &self.home));
        let backups: Vec<Value> = match agent_config {
            Some(path) => list_agent_backups(&path)
                .into_iter()
                .map(|(id, files)| {
                    json!({
                        "id": id,
                        "files": files.iter().map(|f| f.display().to_string()).collect::<Vec<_>>(),
                    })
                })
                .collect(),
            None => Vec::new(),
        };
        let runs = self.history.lock().map(|h| h.clone()).unwrap_or_default();
        json!({ "runs": runs, "backups": backups })
    }

    // -- Settings -----------------------------------------------------------

    fn desktop_pref_path(&self) -> PathBuf {
        self.home.join(".config").join("umr").join("desktop.json")
    }

    fn get_settings(&self) -> Result<Value, ApiError> {
        let reg = self.load_or_new()?;
        Ok(json!({
            "registry": self.registry_path.display().to_string(),
            "settings": settings_json(&reg),
        }))
    }

    /// Update registry settings from a partial JSON body.
    ///
    /// Requires `confirm: true`. Only the fields present in the body are
    /// changed. At least one settings field must be supplied; unknown keys are
    /// ignored for forward compatibility. `default_profile: null` clears the
    /// default and a string value must name an existing profile. The registry
    /// is backed up (when the file already exists) before the atomic save.
    fn update_settings(&self, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        const FIELDS: [&str; 10] = [
            "default_profile",
            "auto_sync",
            "backup_before_sync",
            "background_discovery",
            "default_generation",
            "log_level",
            "save_logs_to_disk",
            "record_usage_history",
            "usage",
            "arcadedb",
        ];
        if !FIELDS.iter().any(|field| body.get(*field).is_some()) {
            return Err(ApiError::bad_request(
                "no settings fields supplied; expected at least one of: default_profile, auto_sync, backup_before_sync, background_discovery, default_generation, log_level, save_logs_to_disk, record_usage_history, usage, arcadedb",
            ));
        }

        let _guard = self.lock_write();
        let mut reg = self.load_or_new()?;
        let mut next = reg.settings.clone();

        merge_bool(&mut next.auto_sync, &body, "auto_sync")?;
        merge_bool(
            &mut next.background_discovery,
            &body,
            "background_discovery",
        )?;
        merge_bool(&mut next.backup_before_sync, &body, "backup_before_sync")?;
        merge_bool(&mut next.save_logs_to_disk, &body, "save_logs_to_disk")?;
        merge_bool(
            &mut next.record_usage_history,
            &body,
            "record_usage_history",
        )?;
        merge_usage_settings(&mut next.usage, &body)?;
        merge_arcadedb_settings(&mut next.arcadedb, &body)?;
        match body.get("log_level") {
            None => {}
            Some(Value::String(level)) if umr_core::LOG_LEVELS.contains(&level.as_str()) => {
                next.log_level = level.clone();
            }
            Some(Value::String(_)) => {
                return Err(ApiError::bad_request(
                    "field 'log_level' must be one of: error, warn, info, debug, trace",
                ));
            }
            Some(_) => {
                return Err(ApiError::bad_request(
                    "field 'log_level' must be a string (one of: error, warn, info, debug, trace)",
                ));
            }
        }
        match body.get("default_generation") {
            None => {}
            Some(Value::Null) => {
                next.default_generation = umr_core::DefaultGeneration::default();
            }
            Some(Value::Object(obj)) => {
                apply_default_generation_update(&mut next.default_generation, obj)?;
            }
            Some(_) => {
                return Err(ApiError::bad_request(
                    "field 'default_generation' must be an object or null",
                ));
            }
        }
        match body.get("default_profile") {
            None => {}
            Some(Value::Null) => next.default_profile = None,
            Some(Value::String(id)) => {
                if !reg.profiles.contains_key(id.as_str()) {
                    return Err(ApiError::bad_request(format!(
                        "default_profile '{id}' does not exist; define the profile first or pass null to clear it"
                    )));
                }
                next.default_profile = Some(id.clone());
            }
            Some(_) => {
                return Err(ApiError::bad_request(
                    "field 'default_profile' must be a string or null",
                ));
            }
        }

        let backup = self.backup_registry()?;
        reg.settings = next;
        self.save_registry(&reg)?;
        let summary = self.current_summary(&reg);
        self.record_run("settings_update", json!({ "backup": backup }));
        Ok(json!({
            "updated": true,
            "settings": settings_json(&reg),
            "backup": backup,
            "summary": summary,
        }))
    }

    /// Read the on-disk desktop preference object, falling back to an empty
    /// map when the file is missing, unreadable, malformed, or not an object.
    fn read_desktop_prefs(&self) -> serde_json::Map<String, Value> {
        let path = self.desktop_pref_path();
        let Ok(raw) = fs::read_to_string(&path) else {
            return serde_json::Map::new();
        };
        match serde_json::from_str::<Value>(&raw) {
            Ok(Value::Object(map)) => map,
            _ => serde_json::Map::new(),
        }
    }

    fn desktop_preferences_json(&self) -> Value {
        Value::Object(effective_desktop_prefs(&self.read_desktop_prefs()))
    }

    /// `GET /api/v1/desktop/preferences` — read-only view of
    /// `~/.config/umr/desktop.json` with documented defaults filled in for any
    /// missing or invalid known keys. Unknown keys are preserved.
    fn get_desktop_preferences(&self) -> Result<Value, ApiError> {
        Ok(json!({
            "preferences": self.desktop_preferences_json(),
            "path": self.desktop_pref_path().display().to_string(),
            "platform": std::env::consts::OS,
        }))
    }

    /// `PUT /api/v1/desktop/preferences` — validate and merge any subset of
    /// the desktop preference keys onto the existing JSON object (preserving
    /// unknown keys and a malformed file's absence of keys), then write
    /// atomically via a same-dir temp file + rename. Never touches the registry
    /// file.
    fn update_desktop_preferences(&self, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        const ALLOWED: [&str; 7] = [
            "confirm",
            "show_in_dock",
            "auto_start_gateway",
            "refresh_interval_secs",
            "number_scale",
            "tray_items",
            "enhanced_readability",
        ];
        if let Some(obj) = body.as_object() {
            for key in obj.keys() {
                if !ALLOWED.contains(&key.as_str()) {
                    return Err(ApiError::bad_request(format!(
                        "unknown field '{key}'; allowed fields: confirm, show_in_dock, auto_start_gateway, refresh_interval_secs, number_scale, tray_items, enhanced_readability"
                    )));
                }
            }
            if !obj.keys().any(|key| key != "confirm") {
                return Err(ApiError::bad_request(
                    "no desktop preference fields supplied; expected at least one of: show_in_dock, auto_start_gateway, refresh_interval_secs, number_scale, tray_items, enhanced_readability",
                ));
            }
        }

        // Validate every supplied field before mutating anything.
        let show_in_dock = parse_pref_bool(&body, "show_in_dock")?;
        let auto_start_gateway = parse_pref_bool(&body, "auto_start_gateway")?;
        let enhanced_readability = parse_pref_bool(&body, "enhanced_readability")?;
        let refresh_interval_secs = match body.get("refresh_interval_secs") {
            None => None,
            Some(Value::Number(n)) => match n.as_u64() {
                Some(v) if (1..=60).contains(&v) => Some(v),
                _ => {
                    return Err(ApiError::bad_request(
                        "field 'refresh_interval_secs' must be an integer between 1 and 60",
                    ));
                }
            },
            Some(_) => {
                return Err(ApiError::bad_request(
                    "field 'refresh_interval_secs' must be an integer between 1 and 60",
                ));
            }
        };
        let number_scale = match body.get("number_scale") {
            None => None,
            Some(Value::String(s)) if s == "higher" || s == "exact" => Some(s.clone()),
            Some(_) => {
                return Err(ApiError::bad_request(
                    "field 'number_scale' must be one of: higher, exact",
                ));
            }
        };
        let tray_items = match body.get("tray_items") {
            None => None,
            Some(Value::Object(obj)) => {
                let mut merged: Vec<(String, bool)> = Vec::new();
                for (key, value) in obj {
                    if !["cpu", "gpu", "memory", "serving"].contains(&key.as_str()) {
                        return Err(ApiError::bad_request(format!(
                            "unknown field 'tray_items.{key}'; allowed fields: cpu, gpu, memory, serving"
                        )));
                    }
                    let Some(flag) = value.as_bool() else {
                        return Err(ApiError::bad_request(format!(
                            "field 'tray_items.{key}' must be a boolean"
                        )));
                    };
                    merged.push((key.clone(), flag));
                }
                Some(merged)
            }
            Some(_) => {
                return Err(ApiError::bad_request(
                    "field 'tray_items' must be an object with boolean keys cpu, gpu, memory, serving",
                ));
            }
        };

        let _guard = self.lock_write();
        let mut prefs = self.read_desktop_prefs();
        if let Some(v) = show_in_dock {
            prefs.insert("show_in_dock".to_string(), json!(v));
        }
        if let Some(v) = auto_start_gateway {
            prefs.insert("auto_start_gateway".to_string(), json!(v));
        }
        if let Some(v) = refresh_interval_secs {
            prefs.insert("refresh_interval_secs".to_string(), json!(v));
        }
        if let Some(v) = number_scale {
            prefs.insert("number_scale".to_string(), json!(v));
        }
        if let Some(v) = enhanced_readability {
            prefs.insert("enhanced_readability".to_string(), json!(v));
        }
        if let Some(items) = tray_items {
            let mut tray = match prefs.get("tray_items") {
                Some(Value::Object(map)) => map.clone(),
                _ => serde_json::Map::new(),
            };
            for (key, value) in items {
                tray.insert(key, json!(value));
            }
            prefs.insert("tray_items".to_string(), Value::Object(tray));
        }

        let path = self.desktop_pref_path();
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        fs::create_dir_all(&dir)
            .map_err(|e| ApiError::internal(format!("could not create config directory: {e}")))?;
        let _ = restrict_dir(&dir);

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let counter = BACKUP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp = dir.join(format!(
            ".desktop.json.tmp-{}-{nanos}-{counter}",
            std::process::id()
        ));
        let contents = format!(
            "{}\n",
            serde_json::to_string_pretty(&Value::Object(prefs.clone()))
                .map_err(|e| ApiError::internal(format!("could not encode preferences: {e}")))?
        );
        if let Err(e) = fs::write(&tmp, contents) {
            let _ = fs::remove_file(&tmp);
            return Err(ApiError::internal(format!(
                "could not write preferences temp file: {e}"
            )));
        }
        let _ = restrict_file(&tmp);
        if let Err(e) = fs::rename(&tmp, &path) {
            let _ = fs::remove_file(&tmp);
            return Err(ApiError::internal(format!(
                "could not replace preferences file: {e}"
            )));
        }
        let _ = restrict_file(&path);

        Ok(json!({
            "updated": true,
            "preferences": Value::Object(effective_desktop_prefs(&prefs)),
            "path": path.display().to_string(),
        }))
    }

    fn validate_settings(&self, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        let target = optional_str(&body, "file")?
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| self.registry_path.clone());

        if !target.exists() {
            return Ok(json!({
                "file": target.display().to_string(),
                "valid": false,
                "errors": [format!("registry not found: {}", target.display())],
            }));
        }
        let text = match fs::read_to_string(&target) {
            Ok(t) => t,
            Err(e) => {
                return Ok(json!({
                    "file": target.display().to_string(),
                    "valid": false,
                    "errors": [format!("failed to read file: {e}")],
                }));
            }
        };
        match umr_config::validate_registry_text_errors(&text) {
            Ok((_reg, problems)) => Ok(json!({
                "file": target.display().to_string(),
                "valid": problems.is_empty(),
                "errors": problems,
            })),
            Err(e) => Ok(json!({
                "file": target.display().to_string(),
                "valid": false,
                "errors": [e.to_string()],
            })),
        }
    }

    // -- Providers CRUD -----------------------------------------------------

    fn get_provider(&self, id: &str) -> Result<Value, ApiError> {
        let reg = self.load_or_new()?;
        let provider = reg
            .providers
            .get(id)
            .ok_or_else(|| ApiError::not_found(format!("provider '{id}' not found")))?;
        Ok(json!({ "provider": provider_json(id, provider) }))
    }

    fn create_provider(&self, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let id = required_str(&body, "id")?;
        validate_resource_id(&id)?;
        let name = required_str(&body, "name")?;
        let protocol = ProtocolId::from(required_str(&body, "protocol")?);
        let base_url = required_str(&body, "base_url")?;
        let kind = match body.get("kind") {
            None | Some(Value::Null) => ProviderKind::default(),
            Some(v) => parse_provider_kind(v)?,
        };
        let authentication = match body.get("authentication") {
            None | Some(Value::Null) => Authentication::default(),
            Some(v) => parse_auth_value(v)?,
        };
        let mut enabled = true;
        merge_bool(&mut enabled, &body, "enabled")?;
        let options = body.get("options").cloned().unwrap_or(Value::Null);
        let provider = Provider {
            name,
            kind,
            protocol,
            base_url,
            authentication,
            enabled,
            options,
            created_at: None,
        };
        let errors = provider.validate();
        if !errors.is_empty() {
            return Err(ApiError::bad_request(format!(
                "invalid provider: {}",
                errors.join("; ")
            )));
        }

        let _guard = self.lock_write();
        let mut reg = self.load_or_new()?;
        if reg.providers.contains_key(&id) {
            return Err(ApiError::conflict(format!(
                "provider '{id}' already exists"
            )));
        }
        let backup = self.backup_registry()?;
        reg.providers.insert(id.clone(), provider.clone());
        self.save_registry(&reg)?;
        let summary = self.current_summary(&reg);
        self.record_run("provider_create", json!({ "id": id, "backup": backup }));
        Ok(json!({
            "created": id,
            "provider": provider_json(&id, &provider),
            "backup": backup,
            "summary": summary,
        }))
    }

    fn update_provider(&self, id: &str, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let _guard = self.lock_write();
        let mut reg = self.load_or_new()?;
        let mut provider = reg
            .providers
            .get(id)
            .cloned()
            .ok_or_else(|| ApiError::not_found(format!("provider '{id}' not found")))?;

        merge_nonempty_string(&mut provider.name, &body, "name")?;
        if let Some(v) = body.get("kind") {
            provider.kind = parse_provider_kind(v)?;
        }
        if let Some(v) = body.get("protocol") {
            let s = v.as_str().filter(|s| !s.trim().is_empty()).ok_or_else(|| {
                ApiError::bad_request("field 'protocol' must be a non-empty string")
            })?;
            provider.protocol = ProtocolId::from(s);
        }
        merge_nonempty_string(&mut provider.base_url, &body, "base_url")?;
        if let Some(v) = body.get("authentication") {
            provider.authentication = if v.is_null() {
                Authentication::None
            } else {
                parse_auth_value(v)?
            };
        }
        merge_bool(&mut provider.enabled, &body, "enabled")?;
        if let Some(v) = body.get("options") {
            provider.options = v.clone();
        }
        merge_opt_string(&mut provider.created_at, &body, "created_at")?;

        let errors = provider.validate();
        if !errors.is_empty() {
            return Err(ApiError::bad_request(format!(
                "invalid provider: {}",
                errors.join("; ")
            )));
        }
        let backup = self.backup_registry()?;
        reg.providers.insert(id.to_string(), provider.clone());
        self.save_registry(&reg)?;
        let summary = self.current_summary(&reg);
        self.record_run("provider_update", json!({ "id": id, "backup": backup }));
        Ok(json!({
            "updated": id,
            "provider": provider_json(id, &provider),
            "backup": backup,
            "summary": summary,
        }))
    }

    fn delete_provider(&self, id: &str, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let _guard = self.lock_write();
        let mut reg = self.load_or_new()?;
        if !reg.providers.contains_key(id) {
            return Err(ApiError::not_found(format!("provider '{id}' not found")));
        }
        let referencing: Vec<String> = reg
            .deployments
            .iter()
            .filter(|(_, d)| d.provider == id)
            .map(|(dep_id, _)| dep_id.clone())
            .collect();
        if !referencing.is_empty() {
            return Err(ApiError::conflict(format!(
                "provider '{id}' is referenced by deployments: {}",
                referencing.join(", ")
            )));
        }
        let backup = self.backup_registry()?;
        reg.providers.remove(id);
        self.save_registry(&reg)?;
        let summary = self.current_summary(&reg);
        self.record_run("provider_delete", json!({ "id": id, "backup": backup }));
        Ok(json!({
            "deleted": id,
            "backup": backup,
            "summary": summary,
        }))
    }

    // -- Models CRUD --------------------------------------------------------

    fn get_model(&self, id: &str) -> Result<Value, ApiError> {
        let reg = self.load_or_new()?;
        let model = reg
            .models
            .get(id)
            .ok_or_else(|| ApiError::not_found(format!("model '{id}' not found")))?;
        Ok(json!({ "model": with_id(id, model) }))
    }

    fn create_model(&self, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let id = required_str(&body, "id")?;
        validate_resource_id(&id)?;
        let name = required_str(&body, "name")?;
        let mut model = Model::new(name, Vec::<String>::new());
        apply_model_fields(&mut model, &body)?;

        let _guard = self.lock_write();
        let mut reg = self.load_or_new()?;
        if reg.models.contains_key(&id) {
            return Err(ApiError::conflict(format!("model '{id}' already exists")));
        }
        let backup = self.backup_registry()?;
        reg.models.insert(id.clone(), model.clone());
        self.save_registry(&reg)?;
        let summary = self.current_summary(&reg);
        self.record_run("model_create", json!({ "id": id, "backup": backup }));
        Ok(json!({
            "created": id,
            "model": with_id(&id, &model),
            "backup": backup,
            "summary": summary,
        }))
    }

    fn update_model(&self, id: &str, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let _guard = self.lock_write();
        let mut reg = self.load_or_new()?;
        let mut model = reg
            .models
            .get(id)
            .cloned()
            .ok_or_else(|| ApiError::not_found(format!("model '{id}' not found")))?;
        apply_model_fields(&mut model, &body)?;
        let backup = self.backup_registry()?;
        reg.models.insert(id.to_string(), model.clone());
        self.save_registry(&reg)?;
        let summary = self.current_summary(&reg);
        self.record_run("model_update", json!({ "id": id, "backup": backup }));
        Ok(json!({
            "updated": id,
            "model": with_id(id, &model),
            "backup": backup,
            "summary": summary,
        }))
    }

    fn delete_model(&self, id: &str, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let _guard = self.lock_write();
        let mut reg = self.load_or_new()?;
        if !reg.models.contains_key(id) {
            return Err(ApiError::not_found(format!("model '{id}' not found")));
        }
        let referencing: Vec<String> = reg
            .deployments
            .iter()
            .filter(|(_, d)| d.model == id)
            .map(|(dep_id, _)| dep_id.clone())
            .collect();
        if !referencing.is_empty() {
            return Err(ApiError::conflict(format!(
                "model '{id}' is referenced by deployments: {}",
                referencing.join(", ")
            )));
        }
        let backup = self.backup_registry()?;
        reg.models.remove(id);
        self.save_registry(&reg)?;
        let summary = self.current_summary(&reg);
        self.record_run("model_delete", json!({ "id": id, "backup": backup }));
        Ok(json!({
            "deleted": id,
            "backup": backup,
            "summary": summary,
        }))
    }

    // -- Deployments CRUD ---------------------------------------------------

    fn get_deployment(&self, id: &str) -> Result<Value, ApiError> {
        let reg = self.load_or_new()?;
        let deployment = reg
            .deployments
            .get(id)
            .ok_or_else(|| ApiError::not_found(format!("deployment '{id}' not found")))?;
        Ok(json!({ "deployment": with_id(id, deployment) }))
    }

    fn create_deployment(&self, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let id = required_str(&body, "id")?;
        validate_resource_id(&id)?;
        let model = required_str(&body, "model")?;
        let provider = required_str(&body, "provider")?;
        let model_id = required_str(&body, "model_id")?;
        let mut deployment = Deployment::new(model, provider, model_id);
        apply_deployment_fields(&mut deployment, &body)?;

        let _guard = self.lock_write();
        let mut reg = self.load_or_new()?;
        if reg.deployments.contains_key(&id) {
            return Err(ApiError::conflict(format!(
                "deployment '{id}' already exists"
            )));
        }
        validate_deployment_refs(&reg, &deployment)?;
        let backup = self.backup_registry()?;
        reg.deployments.insert(id.clone(), deployment.clone());
        self.save_registry(&reg)?;
        let summary = self.current_summary(&reg);
        self.record_run("deployment_create", json!({ "id": id, "backup": backup }));
        Ok(json!({
            "created": id,
            "deployment": with_id(&id, &deployment),
            "backup": backup,
            "summary": summary,
        }))
    }

    fn update_deployment(&self, id: &str, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let _guard = self.lock_write();
        let mut reg = self.load_or_new()?;
        let mut deployment = reg
            .deployments
            .get(id)
            .cloned()
            .ok_or_else(|| ApiError::not_found(format!("deployment '{id}' not found")))?;
        apply_deployment_fields(&mut deployment, &body)?;
        validate_deployment_refs(&reg, &deployment)?;
        let backup = self.backup_registry()?;
        reg.deployments.insert(id.to_string(), deployment.clone());
        self.save_registry(&reg)?;
        let summary = self.current_summary(&reg);
        self.record_run("deployment_update", json!({ "id": id, "backup": backup }));
        Ok(json!({
            "updated": id,
            "deployment": with_id(id, &deployment),
            "backup": backup,
            "summary": summary,
        }))
    }

    fn delete_deployment(&self, id: &str, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let _guard = self.lock_write();
        let mut reg = self.load_or_new()?;
        if !reg.deployments.contains_key(id) {
            return Err(ApiError::not_found(format!("deployment '{id}' not found")));
        }
        let backup = self.backup_registry()?;
        reg.deployments.remove(id);
        self.save_registry(&reg)?;
        let summary = self.current_summary(&reg);
        self.record_run("deployment_delete", json!({ "id": id, "backup": backup }));
        Ok(json!({
            "deleted": id,
            "backup": backup,
            "summary": summary,
        }))
    }

    // -- Agents registry CRUD -----------------------------------------------

    fn get_agent(&self, id: &str) -> Result<Value, ApiError> {
        let reg = self.load_or_new()?;
        let agent = reg
            .agents
            .get(id)
            .ok_or_else(|| ApiError::not_found(format!("agent '{id}' not found")))?;
        Ok(json!({ "agent": with_id(id, agent) }))
    }

    fn create_agent(&self, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let id = required_str(&body, "id")?;
        validate_resource_id(&id)?;
        let kind = match body.get("kind") {
            None | Some(Value::Null) => id.clone(),
            Some(Value::String(s)) => s.clone(),
            Some(_) => {
                return Err(ApiError::bad_request("field 'kind' must be a string"));
            }
        };
        if AgentKind::try_from_id(&kind).is_none() {
            return Err(ApiError::bad_request(format!(
                "unknown agent kind '{kind}'; known: opencode, pi, aider, codex, claude, gemini"
            )));
        }

        let _guard = self.lock_write();
        let mut reg = self.load_or_new()?;
        if reg.agents.contains_key(&id) {
            return Err(ApiError::conflict(format!("agent '{id}' already exists")));
        }
        let mut agent = Agent::native();
        apply_agent_fields(&mut agent, &body, &reg)?;
        let backup = self.backup_registry()?;
        reg.agents.insert(id.clone(), agent.clone());
        self.save_registry(&reg)?;
        let summary = self.current_summary(&reg);
        self.record_run("agent_create", json!({ "id": id, "backup": backup }));
        Ok(json!({
            "created": id,
            "agent": with_id(&id, &agent),
            "backup": backup,
            "summary": summary,
        }))
    }

    fn update_agent(&self, id: &str, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let _guard = self.lock_write();
        let mut reg = self.load_or_new()?;
        let mut agent = reg
            .agents
            .get(id)
            .cloned()
            .ok_or_else(|| ApiError::not_found(format!("agent '{id}' not found")))?;
        apply_agent_fields(&mut agent, &body, &reg)?;
        let backup = self.backup_registry()?;
        reg.agents.insert(id.to_string(), agent.clone());
        self.save_registry(&reg)?;
        let summary = self.current_summary(&reg);
        self.record_run("agent_update", json!({ "id": id, "backup": backup }));
        Ok(json!({
            "updated": id,
            "agent": with_id(id, &agent),
            "backup": backup,
            "summary": summary,
        }))
    }

    fn delete_agent(&self, id: &str, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let _guard = self.lock_write();
        let mut reg = self.load_or_new()?;
        if !reg.agents.contains_key(id) {
            return Err(ApiError::not_found(format!("agent '{id}' not found")));
        }
        let backup = self.backup_registry()?;
        reg.agents.remove(id);
        self.save_registry(&reg)?;
        let summary = self.current_summary(&reg);
        self.record_run("agent_delete", json!({ "id": id, "backup": backup }));
        Ok(json!({
            "deleted": id,
            "backup": backup,
            "summary": summary,
        }))
    }

    // -- Profiles -----------------------------------------------------------

    fn get_profile(&self, id: &str) -> Result<Value, ApiError> {
        let reg = self.load_or_new()?;
        let profile = reg
            .profiles
            .get(id)
            .ok_or_else(|| ApiError::not_found(format!("profile '{id}' not found")))?;
        Ok(json!({ "profile": with_id(id, profile) }))
    }

    fn create_profile(&self, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let id = required_str(&body, "id")?;
        validate_resource_id(&id)?;
        let name = required_str(&body, "name")?;

        let _guard = self.lock_write();
        let mut reg = self.load_or_new()?;
        if reg.profiles.contains_key(&id) {
            return Err(ApiError::conflict(format!("profile '{id}' already exists")));
        }
        let deployment = match selector_from_body(&body)? {
            Some(selector) => resolve_deployment(&reg, &selector)?,
            None => default_deployment_for_profile(&reg)?,
        };

        let mut profile = Profile::new(name, deployment);
        apply_profile_fields(&mut profile, &body, &reg)?;
        let backup = self.backup_registry()?;
        reg.profiles.insert(id.clone(), profile.clone());
        self.save_registry(&reg)?;
        let summary = self.current_summary(&reg);
        self.record_run(
            "profile_create",
            json!({ "id": id, "deployment": profile.deployment, "backup": backup }),
        );
        Ok(json!({
            "created": id,
            "profile": with_id(&id, &profile),
            "backup": backup,
            "summary": summary,
        }))
    }

    fn update_profile(&self, id: &str, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let _guard = self.lock_write();
        let mut reg = self.load_or_new()?;
        let mut profile = reg
            .profiles
            .get(id)
            .cloned()
            .ok_or_else(|| ApiError::not_found(format!("profile '{id}' not found")))?;
        apply_profile_fields(&mut profile, &body, &reg)?;
        let backup = self.backup_registry()?;
        reg.profiles.insert(id.to_string(), profile.clone());
        self.save_registry(&reg)?;
        let summary = self.current_summary(&reg);
        self.record_run("profile_update", json!({ "id": id, "backup": backup }));
        Ok(json!({
            "updated": id,
            "profile": with_id(id, &profile),
            "backup": backup,
            "summary": summary,
        }))
    }

    fn delete_profile(&self, id: &str, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let _guard = self.lock_write();
        let mut reg = self.load_or_new()?;
        if !reg.profiles.contains_key(id) {
            return Err(ApiError::not_found(format!("profile '{id}' not found")));
        }
        let referencing: Vec<String> = reg
            .agents
            .iter()
            .filter(|(_, a)| a.profile.as_deref() == Some(id))
            .map(|(agent_id, _)| agent_id.clone())
            .collect();
        if !referencing.is_empty() {
            return Err(ApiError::conflict(format!(
                "profile '{id}' is referenced by agents: {}",
                referencing.join(", ")
            )));
        }
        let backup = self.backup_registry()?;
        reg.profiles.remove(id);
        let default_cleared = reg.settings.default_profile.as_deref() == Some(id);
        if default_cleared {
            reg.settings.default_profile = None;
        }
        self.save_registry(&reg)?;
        let summary = self.current_summary(&reg);
        self.record_run(
            "profile_delete",
            json!({ "id": id, "default_cleared": default_cleared, "backup": backup }),
        );
        Ok(json!({
            "deleted": id,
            "default_profile_cleared": default_cleared,
            "backup": backup,
            "summary": summary,
        }))
    }

    fn use_profile(&self, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        let id = required_str(&body, "id")?;
        require_confirm(&body)?;

        let _guard = self.lock_write();
        let mut reg = self.load_or_new()?;
        if !reg.profiles.contains_key(&id) {
            return Err(ApiError::bad_request(format!("profile '{id}' not found")));
        }
        let backup = self.backup_registry()?;
        reg.settings.default_profile = Some(id.clone());
        self.save_registry(&reg)?;
        let summary = self.current_summary(&reg);
        self.record_run("profile_use", json!({ "id": id, "backup": backup }));
        Ok(json!({
            "default_profile": id,
            "backup": backup,
            "summary": summary,
        }))
    }

    // -- Stats / telemetry --------------------------------------------------

    fn get_stats(&self) -> Result<Value, ApiError> {
        let reg = self.load_or_new()?;
        let gateway = self.gateway_stats_value();

        let (recent, counts) = {
            let runs = self.history.lock().map(|h| h.clone()).unwrap_or_default();
            let total = runs.len();
            let mut by_kind = std::collections::BTreeMap::new();
            for run in &runs {
                if let Some(kind) = run.get("kind").and_then(Value::as_str) {
                    *by_kind.entry(kind.to_string()).or_insert(0usize) += 1;
                }
            }
            // Newest-first, bounded to the most recent 20 entries.
            let recent: Vec<Value> = runs.iter().rev().take(20).cloned().collect();
            (recent, (total, by_kind))
        };

        Ok(json!({
            "registry": {
                "providers": reg.providers.len(),
                "models": reg.models.len(),
                "deployments": reg.deployments.len(),
                "profiles": reg.profiles.len(),
                "agents": reg.agents.len(),
                "default_profile": reg.settings.default_profile,
            },
            "gateway": gateway,
            "activity": {
                "sync_history": recent,
                "counts": {
                    "total": counts.0,
                    "by_kind": counts.1,
                },
            },
            "server": {
                "version": env!("CARGO_PKG_VERSION"),
                "os": std::env::consts::OS,
                "registry_path": self.registry_path.display().to_string(),
            },
        }))
    }

    /// Snapshot the gateway running state and (when running) its in-memory
    /// usage aggregate. Fast: never probes the network.
    fn gateway_stats_value(&self) -> Value {
        let mut guard = self.lock_gateway();
        if let Some(handle) = guard.as_ref() {
            if handle.is_running() {
                let usage = handle.usage_stats();
                return json!({
                    "running": true,
                    "url": handle.url(),
                    "port": handle.local_addr().port(),
                    "usage": serde_json::to_value(&usage).unwrap_or(Value::Null),
                });
            }
        }
        // Drop any stale handle whose accept loop already exited.
        if let Some(mut stale) = guard.take() {
            stale.stop();
        }
        drop(guard);
        if let Some((port, usage)) = self.external_gateway_status() {
            return json!({
                "running": true,
                "url": format!("http://127.0.0.1:{port}"),
                "port": port,
                "managed": "external",
                "usage": usage,
            });
        }
        json!({
            "running": false,
            "url": Value::Null,
            "port": Value::Null,
            "usage": Value::Null,
        })
    }

    // -- Local server discovery ---------------------------------------------

    fn get_discovery_local(&self, query: &str) -> Result<Value, ApiError> {
        let urls = parse_discovery_urls_from_query(query)?;
        let prober = ConnectorProbe;
        self.discovery_local_with_prober(&urls, &prober)
    }

    #[cfg(test)]
    fn get_discovery_local_with_prober(
        &self,
        query: &str,
        prober: &dyn LocalProbe,
    ) -> Result<Value, ApiError> {
        let urls = parse_discovery_urls_from_query(query)?;
        self.discovery_local_with_prober(&urls, prober)
    }

    fn discovery_local_with_prober(
        &self,
        urls: &[String],
        prober: &dyn LocalProbe,
    ) -> Result<Value, ApiError> {
        let reg = self.load_or_new()?;
        let probes = probe_local_urls(prober, urls);
        let servers: Vec<Value> = probes
            .into_iter()
            .map(|(url, result)| discovery_server_value(&url, result, &reg))
            .collect();
        Ok(json!({ "servers": servers }))
    }

    fn apply_discovery_local(&self, req: &HttpRequest) -> Result<Value, ApiError> {
        let prober = ConnectorProbe;
        self.apply_discovery_local_with_prober(req, &prober)
    }

    fn apply_discovery_local_with_prober(
        &self,
        req: &HttpRequest,
        prober: &dyn LocalProbe,
    ) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let urls = parse_discovery_urls_from_body(&body)?;

        // Probe outside the write lock so slow/unreachable servers never block
        // unrelated registry writes for longer than necessary.
        let probes = probe_local_urls(prober, &urls);
        let reachable = probes.iter().filter(|(_, r)| r.is_ok()).count();
        let servers: Vec<LocalServer> = probes
            .into_iter()
            .filter_map(|(_, result)| result.ok())
            .map(|status| LocalServer {
                url: status.url,
                models: status.models,
            })
            .collect();

        let _guard = self.lock_write();
        let mut reg = self.load_or_new()?;
        let outcome = apply_local_probe_plans(&servers, &mut reg);

        if !outcome.changed() {
            let summary = local_apply_summary(&outcome, &reg, urls.len(), reachable);
            return Ok(json!({
                "applied": false,
                "added_providers": [],
                "updated_providers": [],
                "removed": [],
                "backup": Value::Null,
                "summary": summary,
                "note": LOCAL_REMOVAL_NOTE,
            }));
        }

        // Always back up an existing registry before writing; a missing file
        // needs no backup (there is nothing to restore).
        let backup = self.backup_registry()?;
        self.save_registry(&reg)?;
        let summary = local_apply_summary(&outcome, &reg, urls.len(), reachable);
        self.record_run(
            "local_apply",
            json!({
                "added_providers": outcome.added_providers.clone(),
                "updated_providers": outcome.updated_providers.clone(),
                "added_models": outcome.added_models.clone(),
                "updated_models": outcome.updated_models.clone(),
                "backup": backup,
            }),
        );
        Ok(json!({
            "applied": true,
            "added_providers": outcome.added_providers,
            "updated_providers": outcome.updated_providers,
            "removed": [],
            "backup": backup,
            "summary": summary,
            "note": LOCAL_REMOVAL_NOTE,
        }))
    }

    // -- In-interface gateway control ---------------------------------------

    fn gateway_status_value(&self) -> Value {
        let mut guard = self.lock_gateway();
        if let Some(handle) = guard.as_ref() {
            if handle.is_running() {
                let port = handle.local_addr().port();
                return json!({
                    "running": true,
                    "url": handle.url(),
                    "port": port,
                    "note": "The inference gateway is running on loopback.",
                });
            }
        }
        // Drop any stale handle whose accept loop already exited.
        if let Some(mut stale) = guard.take() {
            stale.stop();
        }
        drop(guard);
        if let Some((port, _usage)) = self.external_gateway_status() {
            return json!({
                "running": true,
                "url": format!("http://127.0.0.1:{port}"),
                "port": port,
                "managed": "external",
                "note": "The inference gateway is running as a background service on loopback (not managed by this app).",
            });
        }
        json!({
            "running": false,
            "url": Value::Null,
            "port": Value::Null,
            "note": format!(
                "The inference gateway is stopped. Start it on 127.0.0.1 (default port {DEFAULT_GATEWAY_PORT}) to serve /v1/models and /v1/chat/completions."
            ),
        })
    }

    /// Probe the configured external gateway port (if enabled) and return the
    /// port + `/v1/usage` JSON when a UMR gateway answers.
    fn external_gateway_status(&self) -> Option<(u16, Value)> {
        let port = self.external_gateway_port?;
        probe_external_gateway(port).map(|usage| (port, usage))
    }

    fn get_gateway_status(&self) -> Result<Value, ApiError> {
        Ok(self.gateway_status_value())
    }

    fn start_gateway(&self, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let port = match body.get("port") {
            None | Some(Value::Null) => DEFAULT_GATEWAY_PORT,
            Some(v) => match v.as_u64() {
                Some(n) if n <= u16::MAX as u64 => n as u16,
                _ => {
                    return Err(ApiError::bad_request(
                        "field 'port' must be an integer between 0 and 65535",
                    ))
                }
            },
        };

        let opt_bool = |name: &str| -> Result<bool, ApiError> {
            match body.get(name) {
                None | Some(Value::Null) => Ok(false),
                Some(Value::Bool(b)) => Ok(*b),
                Some(_) => Err(ApiError::bad_request(format!(
                    "field '{name}' must be a boolean"
                ))),
            }
        };
        let cache = opt_bool("cache")?;
        let batch = opt_bool("batch")?;

        let mut guard = self.lock_gateway();
        if let Some(handle) = guard.as_ref() {
            if handle.is_running() {
                return Ok(json!({
                    "running": true,
                    "url": handle.url(),
                    "port": handle.local_addr().port(),
                    "already_running": true,
                }));
            }
        }
        if let Some(mut stale) = guard.take() {
            stale.stop();
        }

        // If the requested port already serves an externally-managed UMR
        // gateway (standalone `umr serve` service), treat it as already running
        // instead of fighting it for the socket.
        if self.external_gateway_port.is_some()
            && port != 0
            && probe_external_gateway(port).is_some()
        {
            return Ok(json!({
                "running": true,
                "url": format!("http://127.0.0.1:{port}"),
                "port": port,
                "already_running": true,
                "managed": "external",
            }));
        }

        let registry = self.load_or_new()?;
        let listener = match TcpListener::bind(("127.0.0.1", port)) {
            Ok(l) => l,
            Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
                return Err(ApiError::conflict(format!(
                    "port {port} is already in use; stop the other `umr serve` or pass another port"
                )))
            }
            Err(e) => {
                return Err(ApiError::internal(format!(
                    "failed to bind gateway on 127.0.0.1:{port}: {e}"
                )))
            }
        };
        let registry_path = self.registry_path.clone();
        let sink_bridge = usage_sink_bridge::UsageSinkBridge::new(Arc::clone(&self.usage_store))
            .with_settings_provider(move || {
                if registry_path.exists() {
                    match umr_config::load_registry(&registry_path) {
                        Ok(reg) => usage_sink_bridge::BridgeSettings::from_registry(&reg),
                        Err(_) => usage_sink_bridge::BridgeSettings::default(),
                    }
                } else {
                    usage_sink_bridge::BridgeSettings::default()
                }
            });
        let handle = umr_gateway::server::spawn_with_sink_and_options(
            listener,
            registry,
            Arc::new(ReqwestTransport::default()),
            Arc::clone(&self.secrets_backend),
            Arc::new(sink_bridge),
            umr_gateway::GatewayOptions {
                remote_auth: None,
                cache: cache.then(umr_gateway::CacheConfig::default),
                batch,
            },
        )
        .map_err(|e| ApiError::internal(format!("failed to start gateway: {e}")))?;
        let url = handle.url();
        let bound_port = handle.local_addr().port();
        *guard = Some(handle);
        drop(guard);
        self.record_run("gateway_start", json!({ "port": bound_port }));
        Ok(json!({
            "running": true,
            "url": url,
            "port": bound_port,
        }))
    }

    fn stop_gateway(&self, req: &HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let mut guard = self.lock_gateway();
        let stopped = if let Some(mut handle) = guard.take() {
            let was_running = handle.is_running();
            handle.stop();
            was_running
        } else {
            false
        };
        drop(guard);
        if stopped {
            self.record_run("gateway_stop", json!({}));
            return Ok(json!({ "running": false }));
        }
        if let Some((port, _usage)) = self.external_gateway_status() {
            return Err(ApiError::conflict(format!(
                "the inference gateway on 127.0.0.1:{port} is managed by an external background service; stop that service instead (launchctl/systemctl)"
            )));
        }
        Ok(json!({ "running": false }))
    }
}

impl Drop for Api {
    fn drop(&mut self) {
        let mut guard = match self.gateway.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if let Some(mut handle) = guard.take() {
            handle.stop();
        }
    }
}

/// Best-effort probe of an externally-managed loopback UMR gateway: sends
/// `GET /v1/usage` over a short-timeout `TcpStream` and returns the parsed
/// usage JSON only when a UMR gateway answers 200 with the expected shape.
fn probe_external_gateway(port: u16) -> Option<Value> {
    use std::io::{Read, Write};
    let socket_addr = format!("127.0.0.1:{port}")
        .parse::<std::net::SocketAddr>()
        .ok()?;
    let mut stream = TcpStream::connect_timeout(&socket_addr, Duration::from_millis(200)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
    let request = format!(
        "GET /v1/usage HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).ok()?;
    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if raw.len() > 512 * 1024 {
                    break;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&raw);
    let (head, body) = text.split_once("\r\n\r\n")?;
    let status = head.lines().next()?.split_whitespace().nth(1)?;
    if status != "200" {
        return None;
    }
    let value: Value = serde_json::from_str(body.trim()).ok()?;
    // Confirm this is a UMR gateway usage payload, not an arbitrary server.
    if value.get("requests").is_some() && value.get("total_tokens").is_some() {
        Some(value)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Local discovery helpers
// ---------------------------------------------------------------------------

/// Injectable probe transport so discovery/apply orchestration is testable
/// without touching the network.
trait LocalProbe: Sync {
    fn probe(&self, url: &str) -> Result<LocalServerStatus, String>;
}

/// Real probe using the blocking `umr-providers` connector with a short
/// per-endpoint timeout (so unreachable servers cannot hang a request).
struct ConnectorProbe;

impl LocalProbe for ConnectorProbe {
    fn probe(&self, url: &str) -> Result<LocalServerStatus, String> {
        let connector = LocalServerConnector::new(url.to_string(), LOCAL_PROBE_TIMEOUT);
        discover_with_status(url, &connector, &connector).map_err(|e| e.to_string())
    }
}

/// Probe every URL in parallel threads (bounded by the connector timeout per
/// endpoint), preserving input order and treating a panicked probe as
/// unreachable rather than aborting the whole call.
fn probe_local_urls(
    prober: &dyn LocalProbe,
    urls: &[String],
) -> Vec<(String, Result<LocalServerStatus, String>)> {
    std::thread::scope(|scope| {
        let handles: Vec<(
            &String,
            std::thread::ScopedJoinHandle<'_, Result<LocalServerStatus, String>>,
        )> = urls
            .iter()
            .map(|url| {
                let url_ref = url.as_str();
                (url, scope.spawn(move || prober.probe(url_ref)))
            })
            .collect();
        handles
            .into_iter()
            .map(|(url, handle)| match handle.join() {
                Ok(result) => (url.clone(), result),
                Err(_) => (url.clone(), Err("probe thread panicked".to_string())),
            })
            .collect()
    })
}

fn well_known_local_urls() -> Vec<String> {
    WELL_KNOWN_LOCAL_URLS
        .iter()
        .map(|s| s.to_string())
        .collect()
}

/// Reject non-HTTP schemes, userinfo, and non-loopback hosts so discovery can
/// never connect off the local machine.
fn validate_local_url(url: &str) -> Result<(), ApiError> {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .ok_or_else(|| {
            ApiError::bad_request(format!(
                "local server url must start with http:// or https://: {url}"
            ))
        })?;
    let authority = rest.split('/').next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return Err(ApiError::bad_request(format!(
            "invalid local server url: {url}"
        )));
    }
    let host = if let Some(after_bracket) = authority.strip_prefix('[') {
        after_bracket.split(']').next().unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    if !is_loopback_host(host) {
        return Err(ApiError::bad_request(format!(
            "local discovery only probes loopback hosts (localhost, 127.0.0.1, ::1): {url}"
        )));
    }
    Ok(())
}

fn parse_discovery_urls_from_query(query: &str) -> Result<Vec<String>, ApiError> {
    let mut urls: Vec<String> = Vec::new();
    for (key, value) in query_params(query) {
        if key != "urls" {
            continue;
        }
        for part in value.split(',') {
            let part = part.trim();
            if !part.is_empty() && !urls.iter().any(|u| u == part) {
                urls.push(part.to_string());
            }
        }
    }
    if urls.is_empty() {
        return Ok(well_known_local_urls());
    }
    for url in &urls {
        validate_local_url(url)?;
    }
    Ok(urls)
}

fn parse_discovery_urls_from_body(body: &Value) -> Result<Vec<String>, ApiError> {
    let mut urls: Vec<String> = Vec::new();
    match body.get("urls") {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for item in items {
                let raw = item.as_str().ok_or_else(|| {
                    ApiError::bad_request("field 'urls' must be an array of strings")
                })?;
                let trimmed = raw.trim();
                if !trimmed.is_empty() && !urls.iter().any(|u| u == trimmed) {
                    urls.push(trimmed.to_string());
                }
            }
        }
        Some(_) => {
            return Err(ApiError::bad_request(
                "field 'urls' must be an array of strings",
            ))
        }
    }
    if urls.is_empty() {
        return Ok(well_known_local_urls());
    }
    for url in &urls {
        validate_local_url(url)?;
    }
    Ok(urls)
}

fn server_stats_json(stats: &ServerStats) -> Value {
    json!({
        "model_count": stats.model_count,
        "loaded_models": stats.loaded_models,
        "busy_tokens": stats.busy_tokens,
        "memory_used": stats.memory_used,
        "memory_total": stats.memory_total,
        "cpu": stats.cpu_info,
        "load_duration_ms": stats.load_duration_ms,
    })
}

fn local_drift_json(server: &LocalServer, reg: &Registry) -> Value {
    let plan = plan_local_sync(server, reg);
    let added: Vec<String> = plan.added.iter().map(|m| m.id.clone()).collect();
    let in_sync = added.is_empty() && plan.updated.is_empty() && plan.removed.is_empty();
    json!({
        "added": added,
        "updated": plan.updated,
        "removed": plan.removed,
        "in_sync": in_sync,
    })
}

fn discovery_server_value(
    url: &str,
    result: Result<LocalServerStatus, String>,
    reg: &Registry,
) -> Value {
    match result {
        Ok(status) => {
            let server = LocalServer {
                url: status.url.clone(),
                models: status.models.clone(),
            };
            let drift = local_drift_json(&server, reg);
            json!({
                "url": url,
                "reachable": true,
                "models": status.models,
                "stats": status.stats.as_ref().map(server_stats_json),
                "drift": drift,
            })
        }
        Err(_) => json!({
            "url": url,
            "reachable": false,
            "models": [],
            "stats": Value::Null,
            "drift": Value::Null,
        }),
    }
}

/// The non-destructive outcome of applying local discovery: additions and
/// quantization updates only (removals are reported but never applied here).
#[derive(Debug, Default)]
struct LocalApplyOutcome {
    added_providers: Vec<String>,
    updated_providers: Vec<String>,
    added_models: Vec<String>,
    updated_models: Vec<String>,
    removed_models: Vec<String>,
}

impl LocalApplyOutcome {
    fn changed(&self) -> bool {
        !self.added_providers.is_empty() || !self.updated_providers.is_empty()
    }
}

/// Pure planning/apply step for local discovery. Re-imports only servers that
/// have additions or quantization updates via `import_local_servers` (which
/// inserts new deployments and overwrites existing ones with current
/// quantization). Removals are recorded for the caller's note but left alone.
fn apply_local_probe_plans(servers: &[LocalServer], registry: &mut Registry) -> LocalApplyOutcome {
    let mut outcome = LocalApplyOutcome::default();
    for server in servers {
        let plan = plan_local_sync(server, registry);
        outcome.removed_models.extend(plan.removed.iter().cloned());
        if plan.added.is_empty() && plan.updated.is_empty() {
            continue;
        }
        if !plan.added.is_empty() {
            outcome.added_providers.push(server.url.clone());
            outcome
                .added_models
                .extend(plan.added.iter().map(|m| m.id.clone()));
            // `import_local_servers` inserts deployments that reference the
            // model id as their conceptual model key; ensure a matching model
            // identity exists so the saved registry stays referentially valid
            // and loadable on the next API call.
            for model in &plan.added {
                registry.models.entry(model.id.clone()).or_insert_with(|| {
                    let mut identity = Model::new(model.id.clone(), ["local"]);
                    identity.publisher = model.owned_by.clone();
                    identity.provenance = Some(MetadataSource::ProviderReported);
                    identity
                });
            }
        }
        if !plan.updated.is_empty() {
            outcome.updated_providers.push(server.url.clone());
            outcome.updated_models.extend(plan.updated.iter().cloned());
        }
        import_local_servers(registry, std::slice::from_ref(server));
    }
    outcome
}

fn local_apply_summary(
    outcome: &LocalApplyOutcome,
    reg: &Registry,
    probed: usize,
    reachable: usize,
) -> Value {
    json!({
        "servers_probed": probed,
        "reachable": reachable,
        "added_providers": outcome.added_providers.len(),
        "updated_providers": outcome.updated_providers.len(),
        "added_models": outcome.added_models,
        "updated_models": outcome.updated_models,
        "removed_models_not_applied": outcome.removed_models,
        "registry": {
            "providers": reg.providers.len(),
            "models": reg.models.len(),
            "deployments": reg.deployments.len(),
            "profiles": reg.profiles.len(),
            "agents": reg.agents.len(),
        },
    })
}

// ---------------------------------------------------------------------------
// Request parsing helpers
// ---------------------------------------------------------------------------

fn merge_nonempty_string(target: &mut String, body: &Value, field: &str) -> Result<(), ApiError> {
    match body.get(field) {
        None => Ok(()),
        Some(Value::String(s)) if !s.trim().is_empty() => {
            *target = s.clone();
            Ok(())
        }
        Some(_) => Err(ApiError::bad_request(format!(
            "field '{field}' must be a non-empty string"
        ))),
    }
}

fn merge_opt_string(
    target: &mut Option<String>,
    body: &Value,
    field: &str,
) -> Result<(), ApiError> {
    match body.get(field) {
        None => Ok(()),
        Some(Value::Null) => {
            *target = None;
            Ok(())
        }
        Some(Value::String(s)) => {
            *target = Some(s.clone());
            Ok(())
        }
        Some(_) => Err(ApiError::bad_request(format!(
            "field '{field}' must be a string or null"
        ))),
    }
}

fn merge_bool(target: &mut bool, body: &Value, field: &str) -> Result<(), ApiError> {
    match body.get(field) {
        None => Ok(()),
        Some(Value::Bool(b)) => {
            *target = *b;
            Ok(())
        }
        Some(_) => Err(ApiError::bad_request(format!(
            "field '{field}' must be a boolean"
        ))),
    }
}

fn parse_provider_kind(value: &Value) -> Result<ProviderKind, ApiError> {
    serde_json::from_value(value.clone())
        .map_err(|_| ApiError::bad_request("field 'kind' must be one of: hosted, network, local"))
}

/// Parse an `authentication` value, accepting only secret *references* for
/// bearer/basic auth. Plaintext secret values are rejected without echoing.
fn parse_auth_value(value: &Value) -> Result<Authentication, ApiError> {
    let obj = value.as_object().ok_or_else(|| {
        ApiError::bad_request("field 'authentication' must be an object with a 'type' field")
    })?;
    let auth_type = obj
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad_request("field 'authentication.type' is required"))?;
    match auth_type {
        "none" => Ok(Authentication::None),
        "bearer" | "basic" => {
            let raw = match obj.get("secret_ref") {
                Some(Value::String(s)) => s,
                _ => {
                    return Err(ApiError::bad_request(format!(
                        "authentication.type '{auth_type}' requires a 'secret_ref' reference string (e.g. 'keychain:umr/name' or 'environment:VAR_NAME')"
                    )));
                }
            };
            let secret_ref = parse_secret_ref(raw).ok_or_else(|| {
                ApiError::bad_request(
                    "authentication.secret_ref must be a secret reference (`store:key` using keychain:, environment: or external_helper:); raw secret values are not accepted",
                )
            })?;
            if auth_type == "bearer" {
                Ok(Authentication::Bearer { secret_ref })
            } else {
                Ok(Authentication::Basic { secret_ref })
            }
        }
        "other" => serde_json::from_value::<Authentication>(value.clone()).map_err(|e| {
            ApiError::bad_request(format!("invalid 'other' authentication object: {e}"))
        }),
        other => Err(ApiError::bad_request(format!(
            "unknown authentication type '{other}'; expected none, bearer, basic or other"
        ))),
    }
}

fn apply_model_fields(model: &mut Model, body: &Value) -> Result<(), ApiError> {
    merge_nonempty_string(&mut model.name, body, "name")?;
    merge_opt_string(&mut model.publisher, body, "publisher")?;
    merge_opt_string(&mut model.description, body, "description")?;
    if let Some(v) = body.get("modalities") {
        model.modalities = serde_json::from_value::<Vec<Modality>>(v.clone()).map_err(|_| {
            ApiError::bad_request(
                "field 'modalities' must be an array containing text, image, audio or video",
            )
        })?;
    }
    if let Some(v) = body.get("tags") {
        model.tags = serde_json::from_value::<Vec<String>>(v.clone())
            .map_err(|_| ApiError::bad_request("field 'tags' must be an array of strings"))?;
    }
    merge_opt_string(&mut model.local_path, body, "local_path")?;
    merge_opt_string(&mut model.quantisation, body, "quantisation")?;
    merge_opt_string(&mut model.tokenizer, body, "tokenizer")?;
    merge_opt_string(&mut model.architecture, body, "architecture")?;
    if let Some(v) = body.get("provenance") {
        model.provenance = if v.is_null() {
            None
        } else {
            Some(serde_json::from_value::<MetadataSource>(v.clone()).map_err(|_| {
                ApiError::bad_request(
                    "field 'provenance' must be one of: verified, provider_reported, imported, user_configured",
                )
            })?)
        };
    }
    merge_bool(&mut model.enabled, body, "enabled")?;
    Ok(())
}

fn apply_deployment_fields(deployment: &mut Deployment, body: &Value) -> Result<(), ApiError> {
    merge_nonempty_string(&mut deployment.model, body, "model")?;
    merge_nonempty_string(&mut deployment.provider, body, "provider")?;
    merge_nonempty_string(&mut deployment.model_id, body, "model_id")?;
    if let Some(v) = body.get("protocol") {
        if v.is_null() {
            deployment.protocol = None;
        } else {
            let s = v.as_str().filter(|s| !s.trim().is_empty()).ok_or_else(|| {
                ApiError::bad_request("field 'protocol' must be a non-empty string or null")
            })?;
            let protocol = ProtocolId::from(s);
            if !protocol.is_known() {
                let known: Vec<String> = ProtocolId::all().iter().map(|p| p.0.clone()).collect();
                return Err(ApiError::bad_request(format!(
                    "protocol '{s}' is not recognised; known protocols: {}",
                    known.join(", ")
                )));
            }
            deployment.protocol = Some(protocol);
        }
    }
    merge_opt_string(&mut deployment.endpoint_override, body, "endpoint_override")?;
    merge_bool(&mut deployment.available, body, "available")?;
    if let Some(v) = body.get("limits") {
        deployment.limits = if v.is_null() {
            Limits::default()
        } else {
            serde_json::from_value::<Limits>(v.clone()).map_err(|_| {
                ApiError::bad_request(
                    "field 'limits' must be an object with optional integer context_window and max_output_tokens",
                )
            })?
        };
    }
    if let Some(v) = body.get("capabilities") {
        deployment.capabilities = if v.is_null() {
            Capabilities::default()
        } else {
            serde_json::from_value::<Capabilities>(v.clone()).map_err(|_| {
                ApiError::bad_request(
                    "field 'capabilities' must be an object of tri-state flags (supported|unsupported|unknown)",
                )
            })?
        };
    }
    if let Some(v) = body.get("pricing") {
        deployment.pricing = if v.is_null() {
            None
        } else {
            Some(serde_json::from_value::<Pricing>(v.clone()).map_err(|_| {
                ApiError::bad_request(
                    "field 'pricing' must be an object with optional numeric input_per_million, output_per_million, cache_read_per_million and string currency",
                )
            })?)
        };
    }
    if let Some(v) = body.get("options") {
        deployment.options = v.clone();
    }
    if let Some(v) = body.get("metadata_source") {
        deployment.metadata_source = if v.is_null() {
            None
        } else {
            Some(serde_json::from_value::<MetadataSource>(v.clone()).map_err(|_| {
                ApiError::bad_request(
                    "field 'metadata_source' must be one of: verified, provider_reported, imported, user_configured",
                )
            })?)
        };
    }
    merge_opt_string(&mut deployment.verified_at, body, "verified_at")?;
    Ok(())
}

fn validate_deployment_refs(reg: &Registry, deployment: &Deployment) -> Result<(), ApiError> {
    if !reg.models.contains_key(&deployment.model) {
        return Err(ApiError::bad_request(format!(
            "deployment references unknown model '{}'",
            deployment.model
        )));
    }
    if !reg.providers.contains_key(&deployment.provider) {
        return Err(ApiError::bad_request(format!(
            "deployment references unknown provider '{}'",
            deployment.provider
        )));
    }
    Ok(())
}

fn selector_from_body(body: &Value) -> Result<Option<String>, ApiError> {
    let mut selector = match body.get("deployment") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
        Some(Value::String(_)) => None,
        Some(_) => {
            return Err(ApiError::bad_request(
                "field 'deployment' must be a non-empty string",
            ));
        }
    };
    if selector.is_none() {
        selector = match body.get("model") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if !s.trim().is_empty() => Some(s.clone()),
            Some(Value::String(_)) => None,
            Some(_) => {
                return Err(ApiError::bad_request(
                    "field 'model' must be a non-empty string",
                ));
            }
        };
    }
    Ok(selector)
}

fn resolve_deployment(reg: &Registry, selector: &str) -> Result<String, ApiError> {
    if reg.deployments.contains_key(selector) {
        Ok(selector.to_string())
    } else if reg.models.contains_key(selector) {
        reg.deployments
            .iter()
            .find(|(_, d)| d.model == selector)
            .map(|(k, _)| k.clone())
            .ok_or_else(|| {
                ApiError::bad_request(format!("model '{selector}' has no deployment to reference"))
            })
    } else {
        Err(ApiError::bad_request(format!(
            "unknown deployment or model '{selector}'"
        )))
    }
}

fn default_deployment_for_profile(reg: &Registry) -> Result<String, ApiError> {
    if let Some(default_id) = &reg.settings.default_profile {
        if let Some(profile) = reg.profiles.get(default_id) {
            if reg.deployments.contains_key(&profile.deployment) {
                return Ok(profile.deployment.clone());
            }
        }
    }
    if reg.deployments.len() == 1 {
        if let Some((id, _)) = reg.deployments.iter().next() {
            return Ok(id.clone());
        }
    }
    Err(ApiError::bad_request(
        "field 'deployment' (or 'model') is required: cannot infer a deployment from the current defaults",
    ))
}

fn apply_profile_fields(
    profile: &mut Profile,
    body: &Value,
    reg: &Registry,
) -> Result<(), ApiError> {
    merge_nonempty_string(&mut profile.name, body, "name")?;
    if let Some(selector) = selector_from_body(body)? {
        profile.deployment = resolve_deployment(reg, &selector)?;
    }
    if let Some(v) = body.get("fallbacks") {
        let fallbacks = serde_json::from_value::<Vec<String>>(v.clone()).map_err(|_| {
            ApiError::bad_request("field 'fallbacks' must be an array of deployment ids")
        })?;
        for fallback in &fallbacks {
            if !reg.deployments.contains_key(fallback) {
                return Err(ApiError::bad_request(format!(
                    "profile fallback references unknown deployment '{fallback}'"
                )));
            }
        }
        profile.fallbacks = fallbacks;
    }
    if let Some(v) = body.get("generation") {
        profile.generation = if v.is_null() {
            Generation::default()
        } else {
            serde_json::from_value::<Generation>(v.clone())
                .map_err(|e| ApiError::bad_request(format!("invalid 'generation' defaults: {e}")))?
        };
    }
    merge_opt_string(&mut profile.requirement, body, "requirement")?;
    if let Some(v) = body.get("preference") {
        profile.preference = if v.is_null() {
            None
        } else {
            Some(
                serde_json::from_value::<GenerationPreference>(v.clone()).map_err(|_| {
                    ApiError::bad_request(
                        "field 'preference' must be one of: cheap, fast, balanced, quality",
                    )
                })?,
            )
        };
    }
    merge_opt_string(&mut profile.description, body, "description")?;
    Ok(())
}

fn apply_agent_fields(agent: &mut Agent, body: &Value, reg: &Registry) -> Result<(), ApiError> {
    if let Some(v) = body.get("kind") {
        let kind = v
            .as_str()
            .ok_or_else(|| ApiError::bad_request("field 'kind' must be a string"))?;
        if AgentKind::try_from_id(kind).is_none() {
            return Err(ApiError::bad_request(format!(
                "unknown agent kind '{kind}'; known: opencode, pi, aider, codex, claude, gemini"
            )));
        }
    }
    merge_bool(&mut agent.enabled, body, "enabled")?;
    if body.get("profile").is_some() {
        merge_opt_string(&mut agent.profile, body, "profile")?;
        if let Some(profile_id) = &agent.profile {
            if !reg.profiles.contains_key(profile_id) {
                return Err(ApiError::bad_request(format!(
                    "agent references unknown profile '{profile_id}'"
                )));
            }
        }
    }
    if let Some(v) = body.get("sync_mode") {
        agent.sync_mode = if v.is_null() {
            SyncMode::default()
        } else {
            serde_json::from_value::<SyncMode>(v.clone()).map_err(|_| {
                ApiError::bad_request("field 'sync_mode' must be one of: native, direct, gateway")
            })?
        };
    }
    merge_opt_string(&mut agent.baseline, body, "baseline")?;
    Ok(())
}

fn require_method(method: &str, expected: &str) -> Result<(), ApiError> {
    if method == expected {
        Ok(())
    } else {
        Err(method_not_allowed(expected))
    }
}

fn parse_json_body(req: &HttpRequest) -> Result<Value, ApiError> {
    let content_type = req.header("content-type").unwrap_or("");
    let media = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if media != "application/json" {
        return Err(ApiError::new(
            415,
            "unsupported_media_type",
            "Content-Type must be application/json",
        ));
    }
    if req.body.len() > MAX_BODY_BYTES {
        return Err(ApiError::new(
            413,
            "payload_too_large",
            format!("request body exceeds limit of {MAX_BODY_BYTES} bytes"),
        ));
    }
    if req.body.is_empty() {
        return Err(ApiError::bad_request("request body must be a JSON object"));
    }
    let value: Value = serde_json::from_slice(&req.body)
        .map_err(|e| ApiError::bad_request(format!("malformed JSON body: {e}")))?;
    if !value.is_object() {
        return Err(ApiError::bad_request("request body must be a JSON object"));
    }
    Ok(value)
}

fn required_str(body: &Value, field: &str) -> Result<String, ApiError> {
    match body.get(field).and_then(Value::as_str) {
        Some(s) if !s.trim().is_empty() => Ok(s.to_string()),
        _ => Err(ApiError::bad_request(format!(
            "missing or empty string field '{field}'"
        ))),
    }
}

fn optional_str(body: &Value, field: &str) -> Result<Option<String>, ApiError> {
    match body.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(ApiError::bad_request(format!(
            "field '{field}' must be a string"
        ))),
    }
}

fn require_confirm(body: &Value) -> Result<(), ApiError> {
    match body.get("confirm") {
        Some(Value::Bool(true)) => Ok(()),
        _ => Err(ApiError::new(
            400,
            "confirmation_required",
            "this operation requires {\"confirm\": true} in the request body",
        )),
    }
}

fn error_response(err: ApiError) -> HttpResponse {
    HttpResponse::error(err.status, err.message, err.kind)
}

// ---------------------------------------------------------------------------
// JSON rendering helpers
// ---------------------------------------------------------------------------

fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

/// Render the registry settings block (plus the registry schema version) used
/// by `GET`/`PUT /api/v1/settings`.
fn settings_json(reg: &Registry) -> Value {
    let dg = &reg.settings.default_generation;
    json!({
        "version": reg.version,
        "default_profile": reg.settings.default_profile,
        "auto_sync": reg.settings.auto_sync,
        "backup_before_sync": reg.settings.backup_before_sync,
        "background_discovery": reg.settings.background_discovery,
        "default_generation": {
            "temperature": dg.temperature,
            "top_p": dg.top_p,
            "top_k": dg.top_k,
            "repetition_penalty": dg.repetition_penalty,
            "max_tokens": dg.max_tokens,
        },
        "log_level": reg.settings.log_level,
        "save_logs_to_disk": reg.settings.save_logs_to_disk,
        "record_usage_history": reg.settings.record_usage_history,
        "usage": {
            "retention_days": reg.settings.usage.retention_days,
            "snapshot_retention_days": reg.settings.usage.snapshot_retention_days,
            "keep_raw_metadata": reg.settings.usage.keep_raw_metadata,
            "import_agent_sessions": reg.settings.usage.import_agent_sessions,
            "capture_provider_cost_metadata": reg.settings.usage.capture_provider_cost_metadata,
        },
        "arcadedb": {
            "enabled": reg.settings.arcadedb.enabled,
            "base_url": reg.settings.arcadedb.base_url,
            "database": reg.settings.arcadedb.database,
            "username": reg.settings.arcadedb.username,
            "password_ref": reg.settings.arcadedb.password_ref.to_ref_string(),
            "timeouts": {
                "health_ms": reg.settings.arcadedb.timeouts.health_ms,
                "query_ms": reg.settings.arcadedb.timeouts.query_ms,
                "batch_ms": reg.settings.arcadedb.timeouts.batch_ms,
            },
            "max_connections": reg.settings.arcadedb.max_connections,
        },
    })
}

/// Merge a partial `usage` settings object onto `target` (null resets to
/// defaults; unknown keys are rejected).
fn merge_usage_settings(
    target: &mut umr_core::UsageSettings,
    body: &Value,
) -> Result<(), ApiError> {
    let Some(value) = body.get("usage") else {
        return Ok(());
    };
    match value {
        Value::Null => {
            *target = umr_core::UsageSettings::default();
            Ok(())
        }
        Value::Object(obj) => {
            for (key, val) in obj {
                match key.as_str() {
                    "retention_days" => {
                        target.retention_days = parse_usage_days("retention_days", val)?;
                    }
                    "snapshot_retention_days" => {
                        target.snapshot_retention_days =
                            parse_usage_days("snapshot_retention_days", val)?;
                    }
                    "keep_raw_metadata" => {
                        target.keep_raw_metadata = parse_usage_bool(key, val)?;
                    }
                    "import_agent_sessions" => {
                        target.import_agent_sessions = parse_usage_bool(key, val)?;
                    }
                    "capture_provider_cost_metadata" => {
                        target.capture_provider_cost_metadata = parse_usage_bool(key, val)?;
                    }
                    other => {
                        return Err(ApiError::bad_request(format!(
                            "unknown field 'usage.{other}'; allowed fields: retention_days, snapshot_retention_days, keep_raw_metadata, import_agent_sessions, capture_provider_cost_metadata"
                        )));
                    }
                }
            }
            Ok(())
        }
        _ => Err(ApiError::bad_request(
            "field 'usage' must be an object or null",
        )),
    }
}

fn merge_arcadedb_settings(
    target: &mut umr_core::registry::ArcadedbSettings,
    body: &Value,
) -> Result<(), ApiError> {
    let Some(value) = body.get("arcadedb") else {
        return Ok(());
    };
    match value {
        Value::Null => {
            *target = umr_core::registry::ArcadedbSettings::default();
            Ok(())
        }
        Value::Object(obj) => {
            let mut candidate = target.clone();
            for (key, val) in obj {
                match key.as_str() {
                    "enabled" => {
                        candidate.enabled = val.as_bool().ok_or_else(|| {
                            ApiError::bad_request("field 'arcadedb.enabled' must be a boolean")
                        })?;
                    }
                    "base_url" => {
                        candidate.base_url = val
                            .as_str()
                            .ok_or_else(|| {
                                ApiError::bad_request("field 'arcadedb.base_url' must be a string")
                            })?
                            .to_string();
                    }
                    "database" => {
                        candidate.database = val
                            .as_str()
                            .ok_or_else(|| {
                                ApiError::bad_request("field 'arcadedb.database' must be a string")
                            })?
                            .to_string();
                    }
                    "username" => {
                        candidate.username = val
                            .as_str()
                            .ok_or_else(|| {
                                ApiError::bad_request("field 'arcadedb.username' must be a string")
                            })?
                            .to_string();
                    }
                    "password_ref" => {
                        let raw = val.as_str().ok_or_else(|| {
                            ApiError::bad_request(
                                "field 'arcadedb.password_ref' must be a SecretRef string",
                            )
                        })?;
                        candidate.password_ref =
                            umr_core::secret::parse_secret_ref(raw).ok_or_else(|| {
                                ApiError::bad_request(
                                    "field 'arcadedb.password_ref' must be a SecretRef (`keychain:key` or `environment:VAR`)",
                                )
                            })?;
                    }
                    "timeouts" => {
                        let Some(tobj) = val.as_object() else {
                            return Err(ApiError::bad_request(
                                "field 'arcadedb.timeouts' must be an object",
                            ));
                        };
                        for (tkey, tval) in tobj {
                            let n = tval.as_u64().ok_or_else(|| {
                                ApiError::bad_request(format!(
                                    "field 'arcadedb.timeouts.{tkey}' must be a non-negative integer"
                                ))
                            })?;
                            if n > u32::MAX as u64 {
                                return Err(ApiError::bad_request(format!(
                                    "field 'arcadedb.timeouts.{tkey}' is too large"
                                )));
                            }
                            match tkey.as_str() {
                                "health_ms" => candidate.timeouts.health_ms = n as u32,
                                "query_ms" => candidate.timeouts.query_ms = n as u32,
                                "batch_ms" => candidate.timeouts.batch_ms = n as u32,
                                other => {
                                    return Err(ApiError::bad_request(format!(
                                        "unknown field 'arcadedb.timeouts.{other}'"
                                    )))
                                }
                            }
                        }
                    }
                    "max_connections" => {
                        let n = val.as_u64().ok_or_else(|| {
                            ApiError::bad_request(
                                "field 'arcadedb.max_connections' must be an integer",
                            )
                        })?;
                        if n > u32::MAX as u64 {
                            return Err(ApiError::bad_request(
                                "field 'arcadedb.max_connections' is too large",
                            ));
                        }
                        candidate.max_connections = n as u32;
                    }
                    other => {
                        return Err(ApiError::bad_request(format!(
                            "unknown field 'arcadedb.{other}'; literal credentials are not accepted"
                        )))
                    }
                }
            }
            let problems = candidate.validate();
            if !problems.is_empty() {
                return Err(ApiError::bad_request(format!(
                    "invalid arcadedb settings: {}",
                    problems.join("; ")
                )));
            }
            *target = candidate;
            Ok(())
        }
        _ => Err(ApiError::bad_request(
            "field 'arcadedb' must be an object or null",
        )),
    }
}

fn parse_usage_days(field: &str, value: &Value) -> Result<Option<u32>, ApiError> {
    match value {
        Value::Null => Ok(None),
        Value::Number(n) => match n.as_u64() {
            Some(v) if v > 0 && v <= u64::from(u32::MAX) => Ok(Some(v as u32)),
            _ => Err(ApiError::bad_request(format!(
                "field 'usage.{field}' must be a positive integer or null"
            ))),
        },
        _ => Err(ApiError::bad_request(format!(
            "field 'usage.{field}' must be a positive integer or null"
        ))),
    }
}

fn parse_usage_bool(field: &str, value: &Value) -> Result<bool, ApiError> {
    match value {
        Value::Bool(b) => Ok(*b),
        _ => Err(ApiError::bad_request(format!(
            "field 'usage.{field}' must be a boolean"
        ))),
    }
}

/// Apply a partial `default_generation` object update onto `target`.
///
/// Allowed keys: `temperature`, `top_p`, `top_k`, `repetition_penalty`,
/// `max_tokens`. Each accepts a numeric value or `null` to clear it.
/// Validation ranges: `temperature >= 0`, `top_p` in `0..=1`,
/// `top_k > 0`, `repetition_penalty > 0`, `max_tokens > 0`. Unknown keys are
/// rejected.
fn apply_default_generation_update(
    target: &mut umr_core::DefaultGeneration,
    obj: &serde_json::Map<String, Value>,
) -> Result<(), ApiError> {
    for (key, value) in obj {
        match key.as_str() {
            "temperature" => {
                target.temperature = parse_optional_f64(key, value, |v| v >= 0.0)?;
            }
            "top_p" => {
                target.top_p = parse_optional_f64(key, value, |v| (0.0..=1.0).contains(&v))?;
            }
            "top_k" => {
                target.top_k = parse_optional_u32(key, value)?;
            }
            "repetition_penalty" => {
                target.repetition_penalty = parse_optional_f64(key, value, |v| v > 0.0)?;
            }
            "max_tokens" => {
                target.max_tokens = parse_optional_u32(key, value)?;
            }
            other => {
                return Err(ApiError::bad_request(format!(
                    "unknown field 'default_generation.{other}'; allowed fields: temperature, top_p, top_k, repetition_penalty, max_tokens"
                )));
            }
        }
    }
    Ok(())
}

fn parse_optional_f64(
    field: &str,
    value: &Value,
    check: impl Fn(f64) -> bool,
) -> Result<Option<f64>, ApiError> {
    match value {
        Value::Null => Ok(None),
        Value::Number(n) => {
            let Some(v) = n.as_f64() else {
                return Err(ApiError::bad_request(format!(
                    "field 'default_generation.{field}' must be a number or null"
                )));
            };
            if !v.is_finite() || !check(v) {
                return Err(ApiError::bad_request(format!(
                    "field 'default_generation.{field}' has an out-of-range value"
                )));
            }
            Ok(Some(v))
        }
        _ => Err(ApiError::bad_request(format!(
            "field 'default_generation.{field}' must be a number or null"
        ))),
    }
}

/// Parse a positive `u32` for `default_generation`; `null` clears the value.
fn parse_optional_u32(field: &str, value: &Value) -> Result<Option<u32>, ApiError> {
    match value {
        Value::Null => Ok(None),
        Value::Number(n) => match n.as_u64() {
            Some(v) if v > 0 && v <= u64::from(u32::MAX) => Ok(Some(v as u32)),
            _ => Err(ApiError::bad_request(format!(
                "field 'default_generation.{field}' must be a positive integer or null"
            ))),
        },
        _ => Err(ApiError::bad_request(format!(
            "field 'default_generation.{field}' must be a positive integer or null"
        ))),
    }
}

/// Parse an optional boolean preference field from a PUT body.
fn parse_pref_bool(body: &Value, field: &str) -> Result<Option<bool>, ApiError> {
    match body.get(field) {
        None => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(ApiError::bad_request(format!(
            "field '{field}' must be a boolean"
        ))),
    }
}

/// Merge on-disk desktop preferences with documented defaults. Unknown keys
/// (top-level and inside `tray_items`) are preserved; missing or wrongly-typed
/// known keys are replaced by their defaults.
fn effective_desktop_prefs(
    prefs: &serde_json::Map<String, Value>,
) -> serde_json::Map<String, Value> {
    let mut out = prefs.clone();
    if !matches!(prefs.get("show_in_dock"), Some(Value::Bool(_))) {
        out.insert("show_in_dock".to_string(), json!(true));
    }
    if !matches!(prefs.get("auto_start_gateway"), Some(Value::Bool(_))) {
        out.insert("auto_start_gateway".to_string(), json!(false));
    }
    let refresh_valid = prefs
        .get("refresh_interval_secs")
        .and_then(Value::as_u64)
        .filter(|v| (1..=60).contains(v));
    match refresh_valid {
        Some(v) => {
            out.insert("refresh_interval_secs".to_string(), json!(v));
        }
        None => {
            out.insert("refresh_interval_secs".to_string(), json!(2));
        }
    }
    let scale_valid = matches!(
        prefs.get("number_scale").and_then(Value::as_str),
        Some("higher") | Some("exact")
    );
    if !scale_valid {
        out.insert("number_scale".to_string(), json!("higher"));
    }
    let mut tray = match prefs.get("tray_items") {
        Some(Value::Object(map)) => map.clone(),
        _ => serde_json::Map::new(),
    };
    for key in ["cpu", "gpu", "memory", "serving"] {
        if !matches!(tray.get(key), Some(Value::Bool(_))) {
            tray.insert(key.to_string(), json!(true));
        }
    }
    out.insert("tray_items".to_string(), Value::Object(tray));
    if !matches!(prefs.get("enhanced_readability"), Some(Value::Bool(_))) {
        out.insert("enhanced_readability".to_string(), json!(false));
    }
    out
}

fn with_id(id: &str, value: &impl serde::Serialize) -> Value {
    let mut v = serde_json::to_value(value).unwrap_or(Value::Null);
    if let Some(obj) = v.as_object_mut() {
        obj.insert("id".to_string(), json!(id));
    }
    v
}

fn auth_json(auth: &Authentication) -> Value {
    match auth {
        Authentication::None => json!({"type": "none"}),
        Authentication::Bearer { secret_ref } => json!({
            "type": "bearer",
            "secret_ref": secret_ref.to_ref_string(),
        }),
        Authentication::Basic { secret_ref } => json!({
            "type": "basic",
            "secret_ref": secret_ref.to_ref_string(),
        }),
        // Never echo opaque auth values: they might contain secret material.
        Authentication::Other(_) => json!({"type": "other"}),
    }
}

fn provider_json(id: &str, provider: &Provider) -> Value {
    json!({
        "id": id,
        "name": provider.name,
        "kind": provider.kind,
        "protocol": provider.protocol,
        "base_url": provider.base_url,
        "enabled": provider.enabled,
        "authentication": auth_json(&provider.authentication),
        "options": provider.options,
        "created_at": provider.created_at,
    })
}

fn decode_path_id(raw: &str) -> Result<String, ApiError> {
    let id = percent_decode(raw);
    if id.trim().is_empty() {
        return Err(ApiError::bad_request("resource id must not be empty"));
    }
    if id.contains('/') {
        return Err(ApiError::bad_request("resource id must not contain '/'"));
    }
    Ok(id)
}

fn validate_resource_id(id: &str) -> Result<(), ApiError> {
    if id.trim().is_empty()
        || id.contains('/')
        || id.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(ApiError::bad_request(
            "id must be a non-empty string without whitespace or '/'",
        ));
    }
    Ok(())
}

fn proposed_ownership_str(o: ProposedOwnership) -> &'static str {
    match o {
        ProposedOwnership::UmrManaged => "umr_managed",
        ProposedOwnership::Shared => "shared",
        ProposedOwnership::Unknown => "unknown",
    }
}

fn lookup_ownership(ownerships: &[(String, ProposedOwnership)], id: &str) -> &'static str {
    ownerships
        .iter()
        .find(|(pid, _)| pid == id)
        .map(|(_, o)| proposed_ownership_str(*o))
        .unwrap_or("unknown")
}

fn agent_entry(
    id: &str,
    display_name: &str,
    detected: Result<Vec<AgentInstallation>, umr_adapters::AdapterError>,
) -> Value {
    match detected {
        Ok(list) => json!({
            "id": id,
            "display_name": display_name,
            "detected": !list.is_empty(),
            "installations": list,
            "note": Value::Null,
        }),
        Err(umr_adapters::AdapterError::NotInstalled) => json!({
            "id": id,
            "display_name": display_name,
            "detected": false,
            "installations": [],
            "note": "not detected",
        }),
        Err(e) => json!({
            "id": id,
            "display_name": display_name,
            "detected": false,
            "installations": [],
            "note": format!("detection error: {e}"),
        }),
    }
}

fn proposal_json(
    proposal: &ImportProposal,
    ownerships: &[(String, ProposedOwnership)],
    parsed: &ParsedAgentConfig,
) -> Value {
    let providers: Vec<Value> = proposal
        .providers
        .iter()
        .map(|p| {
            let models = parsed
                .providers
                .iter()
                .find(|sp| sp.id == p.id)
                .map(|sp| sp.models.clone())
                .unwrap_or_default();
            json!({
                "id": p.id,
                "display_name": p.display_name,
                "models": models,
                "credential_importable": p.credential_importable,
                "ownership": lookup_ownership(ownerships, &p.id),
            })
        })
        .collect();
    let credentials: Vec<Value> = proposal
        .credentials
        .iter()
        .map(|c| {
            json!({
                "provider": c.provider,
                "label": c.label,
                "status": c.status,
            })
        })
        .collect();
    json!({
        "installation": proposal.installation,
        "providers": providers,
        "credentials": credentials,
        "notes": {
            "conflicts": proposal.notes.conflicts,
            "unsupported": proposal.notes.unsupported,
        },
    })
}

fn sync_plan_json(
    agent: &str,
    registry: &Path,
    agent_config: &Path,
    ownership: Ownership,
    plan: &umr_adapters::SyncPlan,
) -> Value {
    json!({
        "agent": agent,
        "registry": registry.display().to_string(),
        "config": agent_config.display().to_string(),
        "ownership": ownership,
        "changes": plan.changes,
        "conflicts": plan.conflicts,
        "warnings": plan.warnings,
        "has_conflicts": !plan.conflicts.is_empty(),
    })
}

// ---------------------------------------------------------------------------
// Import planning (mirrors the CLI's credential mapping + apply planner)
// ---------------------------------------------------------------------------

/// Parsed agent config + read-only import proposal + per-provider ownership.
type ImportContext = (
    ParsedAgentConfig,
    ImportProposal,
    Vec<(String, ProposedOwnership)>,
);

/// Expand a leading `~` or `~/` in a user-supplied path against `home`.
///
/// UI and API callers paste shell-style paths (`~/.config/opencode/opencode.jsonc`)
/// that no shell has expanded, so every path taken from a JSON body or query
/// string goes through this before touching the filesystem. Anything else is
/// returned unchanged.
/// Gateway-served model ids: the unique `deployment.model_id`s of available
/// deployments whose provider and model are both enabled (same selection the
/// gateway uses for `GET /v1/models` and the Add-UMR-gateway model picker).
fn gateway_model_ids(reg: &Registry) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for d in reg.deployments.values() {
        if !d.available {
            continue;
        }
        let Some(provider) = reg.providers.get(&d.provider) else {
            continue;
        };
        if !provider.enabled {
            continue;
        }
        if reg
            .models
            .get(&d.model)
            .map(|m| !m.enabled)
            .unwrap_or(false)
        {
            continue;
        }
        let mid = if d.model_id.trim().is_empty() {
            d.model.clone()
        } else {
            d.model_id.clone()
        };
        if !mid.is_empty() && !out.iter().any(|m| m == &mid) {
            out.push(mid);
        }
    }
    out
}

fn expand_home_path(raw: &str, home: &Path) -> PathBuf {
    if raw == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

fn build_import(agent: &str, config_file: &Path, home: &Path) -> Result<ImportContext, ApiError> {
    let adapter = adapter_for(agent).ok_or_else(|| {
        ApiError::bad_request(format!(
            "unknown or unsupported agent '{agent}'; known agents: opencode, pi, aider, codex, claude, gemini"
        ))
    })?;
    let text = fs::read_to_string(config_file).map_err(|e| {
        ApiError::bad_request(format!(
            "failed to read config file {}: {e}",
            config_file.display()
        ))
    })?;
    let kind = adapter.agent();
    let installation = AgentInstallation {
        id: agent.to_string(),
        display_name: kind.display_name().to_string(),
        config_paths: vec![config_file.display().to_string()],
        env_vars: Vec::new(),
    };
    let detected = adapter.agent() == AgentKind::Pi && detect_opencode_go_in(home);
    let parsed = parse_config_with_opencode_go(adapter.as_ref(), &text, detected).map_err(|e| {
        ApiError::bad_request(format!(
            "failed to parse config file {}: {e}",
            config_file.display()
        ))
    })?;
    let proposal =
        plan_import_from_text_with_opencode_go(adapter.as_ref(), &text, &installation, detected)
            .map_err(|e| {
                ApiError::bad_request(format!(
                    "import plan failed for {}: {e}",
                    config_file.display()
                ))
            })?;
    let ownerships: Vec<(String, ProposedOwnership)> = adapter
        .import_providers(&parsed)
        .into_iter()
        .map(|(p, o)| (p.id, o))
        .collect();
    Ok((parsed, proposal, ownerships))
}

#[derive(Debug, Default)]
struct ImportApplyPlan {
    add_providers: Vec<(String, Provider)>,
    add_deployments: Vec<(String, Deployment)>,
    add_models: Vec<(String, Model)>,
    already_present: Vec<String>,
    conflicts: Vec<String>,
}

/// Credential-expression → registry authentication.
///
/// Environment references become `SecretRef`s; literal secrets are rejected
/// with a conflict message that never includes the value (spec §13).
fn credential_expression_to_auth(
    provider_id: &str,
    expr: &CredentialExpression,
) -> Result<Authentication, String> {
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

fn normalise_env_name(raw: &str) -> String {
    let s = raw.trim();
    let s = s.strip_prefix('$').unwrap_or(s);
    s.strip_prefix('{')
        .and_then(|inner| inner.strip_suffix('}'))
        .unwrap_or(s)
        .trim()
        .to_string()
}

fn slug(text: &str) -> String {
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

/// Parse the optional `"providers"` selection field on `POST /api/v1/import/apply`.
///
/// Omitted or `null` means "all providers". An array must be a non-empty list of
/// provider ids; an empty array returns 400 `no providers selected`.
fn parse_provider_selection(body: &Value) -> Result<Option<Vec<String>>, ApiError> {
    match body.get("providers") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => {
            let mut ids: Vec<String> = Vec::new();
            for item in items {
                let Some(id) = item.as_str() else {
                    return Err(ApiError::bad_request(
                        "field 'providers' must be an array of provider ids",
                    ));
                };
                let id = id.trim();
                if id.is_empty() {
                    return Err(ApiError::bad_request(
                        "field 'providers' must not contain empty ids",
                    ));
                }
                if !ids.iter().any(|existing| existing == id) {
                    ids.push(id.to_string());
                }
            }
            if ids.is_empty() {
                return Err(ApiError::bad_request(
                    "no providers selected; omit 'providers' to import all",
                ));
            }
            Ok(Some(ids))
        }
        Some(_) => Err(ApiError::bad_request(
            "field 'providers' must be an array of provider ids",
        )),
    }
}

/// Restrict an import proposal to the requested provider ids (models and
/// deployments follow their provider). Unknown ids are a 400 listing what the
/// proposal actually offers.
fn filter_import_proposal(
    mut proposal: ImportProposal,
    selected: &[String],
) -> Result<ImportProposal, ApiError> {
    let available: Vec<String> = proposal.providers.iter().map(|p| p.id.clone()).collect();
    let unknown: Vec<&str> = selected
        .iter()
        .filter(|id| !available.iter().any(|a| a == *id))
        .map(String::as_str)
        .collect();
    if !unknown.is_empty() {
        return Err(ApiError::bad_request(format!(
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

fn plan_import_apply(
    proposal: &ImportProposal,
    parsed: &ParsedAgentConfig,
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
        let desired = Provider::hosted(name, ProtocolId::openai_chat(), base_url, authentication);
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
            let deployment_key = format!("{}-{}", slug(&source.id), slug(&model_id));
            let deployment = Deployment::new(model_id.clone(), source.id.clone(), model_id.clone());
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
                let mut model = Model::new(model_id.clone(), Vec::<String>::new());
                model.provenance = Some(MetadataSource::Imported);
                if !plan.add_models.iter().any(|(k, _)| k == &model_id) {
                    plan.add_models.push((model_id.clone(), model));
                }
            }
            plan.add_deployments.push((deployment_key, deployment));
        }
    }

    plan
}

// ---------------------------------------------------------------------------
// Sync helpers
// ---------------------------------------------------------------------------

fn ownership_from_str(s: &str) -> Option<Ownership> {
    match s.trim().to_ascii_lowercase().as_str() {
        "umr" | "umrmanaged" | "umr_managed" => Some(Ownership::UmrManaged),
        "shared" => Some(Ownership::Shared),
        "user" | "usermanaged" | "user_managed" => Some(Ownership::UserManaged),
        "" | "unknown" => Some(Ownership::Unknown),
        _ => None,
    }
}

fn ownership_from_body(body: &Value) -> Result<Ownership, ApiError> {
    let raw = match body.get("ownership") {
        None | Some(Value::Null) => "unknown",
        Some(Value::String(s)) => s.as_str(),
        Some(_) => {
            return Err(ApiError::bad_request("field 'ownership' must be a string"));
        }
    };
    ownership_from_str(raw).ok_or_else(|| {
        ApiError::bad_request(format!(
            "invalid ownership '{raw}'; expected one of: umr, shared, user, unknown"
        ))
    })
}

fn sync_agent_kind(agent: &str) -> Result<AgentKind, ApiError> {
    let kind = AgentKind::try_from_id(agent).ok_or_else(|| {
        ApiError::bad_request(format!(
            "unknown agent '{agent}'; supported for sync: opencode, pi"
        ))
    })?;
    match kind {
        AgentKind::OpenCode | AgentKind::Pi => Ok(kind),
        other => Err(ApiError::bad_request(format!(
            "sync is not supported for agent '{}'; supported: opencode, pi",
            other.display_name().to_lowercase()
        ))),
    }
}

fn agent_backups_root(agent_config: &Path) -> PathBuf {
    match agent_config.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.join(".umr-backups"),
        _ => PathBuf::from(".").join(".umr-backups"),
    }
}

fn list_agent_backups(agent_config: &Path) -> Vec<(String, Vec<PathBuf>)> {
    let root = agent_backups_root(agent_config);
    let mut out: Vec<(String, Vec<PathBuf>)> = Vec::new();
    let Ok(entries) = fs::read_dir(&root) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let id = entry.file_name().to_string_lossy().into_owned();
        let mut files: Vec<PathBuf> = match fs::read_dir(&path) {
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

fn locate_agent_backup(
    agent_config: &Path,
    backup_id: &str,
) -> Result<umr_adapters::Backup, ApiError> {
    if backup_id.is_empty()
        || backup_id.contains('/')
        || backup_id.contains('\\')
        || backup_id == "."
        || backup_id == ".."
    {
        return Err(ApiError::bad_request(format!(
            "invalid backup id '{backup_id}'"
        )));
    }
    let backups = list_agent_backups(agent_config);
    let (id, files) = backups
        .into_iter()
        .find(|(id, _)| id == backup_id)
        .ok_or_else(|| {
            ApiError::not_found(format!(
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
        .ok_or_else(|| ApiError::internal(format!("backup '{id}' contains no files to restore")))?;
    Ok(umr_adapters::Backup {
        id,
        path: file.to_string_lossy().into_owned(),
        created_at: String::new(),
    })
}

fn query_params(query: &str) -> Vec<(String, String)> {
    query
        .split('&')
        .filter(|s| !s.is_empty())
        .map(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect()
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ---------------------------------------------------------------------------
// Permissions
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn restrict_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path)?.permissions();
    perms.set_mode(0o700);
    fs::set_permissions(path, perms)
}

#[cfg(not(unix))]
fn restrict_dir(_path: &Path) -> io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn restrict_file(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mut perms = fs::metadata(path)?.permissions();
    perms.set_mode(0o600);
    fs::set_permissions(path, perms)
}

#[cfg(not(unix))]
fn restrict_file(_path: &Path) -> io::Result<()> {
    Ok(())
}

// ---------------------------------------------------------------------------
// Server + loopback guard
// ---------------------------------------------------------------------------

/// Return `true` only for loopback hosts: `localhost`, `::1`, `[::1]`, or any
/// loopback IP literal (`127.0.0.0/8`, `::1`).
/// Platform secret backend for the API binaries and the in-process gateway.
///
/// On macOS this is the real Keychain backend (`keychain:` refs resolve via the
/// `security` CLI); elsewhere the in-memory store is used. `environment:` refs
/// always resolve directly from the process environment and never touch a
/// backend.
pub fn platform_secret_backend() -> Arc<dyn umr_secrets::SecretStoreBackend> {
    umr_secrets::platform_secret_backend()
}

pub fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim();
    if trimmed.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    unbracketed
        .parse::<IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false)
}

/// Build the socket address string for binding, bracketing IPv6 literals.
pub fn bind_address(host: &str, port: u16) -> String {
    let trimmed = host.trim();
    if trimmed.contains(':') && !trimmed.starts_with('[') {
        format!("[{trimmed}]:{port}")
    } else {
        format!("{trimmed}:{port}")
    }
}

/// Format the `http://host:port` base URL for display.
pub fn display_url(host: &str, port: u16) -> String {
    let trimmed = host.trim();
    if trimmed.contains(':') && !trimmed.starts_with('[') {
        format!("http://[{trimmed}]:{port}")
    } else {
        format!("http://{trimmed}:{port}")
    }
}

/// Accept loop: one thread per connection, blocking I/O, no async runtime.
pub fn serve(listener: TcpListener, api: Arc<Api>) -> io::Result<()> {
    for incoming in listener.incoming() {
        let stream = match incoming {
            Ok(s) => s,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        let api = Arc::clone(&api);
        std::thread::spawn(move || {
            let _ = handle_connection(stream, &api);
        });
    }
    Ok(())
}

fn handle_connection(mut stream: TcpStream, api: &Api) -> io::Result<()> {
    let _ = stream.set_read_timeout(Some(CONNECTION_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CONNECTION_TIMEOUT));
    let response = match parse_http_request(&mut stream) {
        Ok(req) => api.handle(&req),
        Err(err) => HttpResponse::error(err.status, err.message, "invalid_request_error"),
    };
    write_http_response(&mut stream, &response)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpStream as StdTcpStream;

    // -- Temp-dir fixture ---------------------------------------------------

    static DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default();
            let n = DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "umr-api-{label}-{}-{nanos}-{n}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn sample_registry() -> Registry {
        let mut reg = Registry::new();
        reg.settings.default_profile = Some("coding".to_string());
        reg.providers.insert(
            "openrouter".into(),
            Provider::hosted(
                "OpenRouter",
                ProtocolId::openai_chat(),
                "https://openrouter.ai/api/v1",
                Authentication::Bearer {
                    secret_ref: SecretRef::keychain("openrouter"),
                },
            ),
        );
        reg.models.insert(
            "glm-53-flash".into(),
            Model::new("GLM 5.3 Flash", ["coding", "reasoning"]),
        );
        let mut dep = Deployment::new("glm-53-flash", "openrouter", "z-ai/glm-5.3-flash:floor");
        dep.limits.context_window = Some(200_000);
        reg.deployments.insert("glm-flash".into(), dep);
        reg.profiles
            .insert("coding".into(), Profile::new("Coding", "glm-flash"));
        reg
    }

    fn setup(label: &str) -> (TempDir, Api) {
        let dir = TempDir::new(label);
        let reg_path = dir.path.join("registry.jsonc");
        let reg = sample_registry();
        umr_config::save_registry(&reg_path, &reg, "  ").expect("save fixture registry");
        let api = Api::with_home(&reg_path, &dir.path);
        (dir, api)
    }

    fn get(api: &Api, path: &str) -> HttpResponse {
        api.handle(&HttpRequest {
            method: "GET".to_string(),
            path: path.to_string(),
            headers: Vec::new(),
            body: Vec::new(),
        })
    }

    fn post(api: &Api, path: &str, body: Value) -> HttpResponse {
        post_raw(
            api,
            path,
            body.to_string().as_bytes(),
            Some("application/json"),
        )
    }

    fn post_raw(api: &Api, path: &str, body: &[u8], content_type: Option<&str>) -> HttpResponse {
        let mut headers = vec![("content-length".to_string(), body.len().to_string())];
        if let Some(ct) = content_type {
            headers.push(("content-type".to_string(), ct.to_string()));
        }
        api.handle(&HttpRequest {
            method: "POST".to_string(),
            path: path.to_string(),
            headers,
            body: body.to_vec(),
        })
    }

    fn body_json(resp: &HttpResponse) -> Value {
        serde_json::from_slice(&resp.body).expect("response body is JSON")
    }

    fn send(api: &Api, method: &str, path: &str, body: Option<Value>) -> HttpResponse {
        let (bytes, headers) = match body {
            Some(b) => {
                let bytes = b.to_string().into_bytes();
                let headers = vec![
                    ("content-length".to_string(), bytes.len().to_string()),
                    ("content-type".to_string(), "application/json".to_string()),
                ];
                (bytes, headers)
            }
            None => (
                Vec::new(),
                vec![("content-length".to_string(), "0".to_string())],
            ),
        };
        api.handle(&HttpRequest {
            method: method.to_string(),
            path: path.to_string(),
            headers,
            body: bytes,
        })
    }

    fn put(api: &Api, path: &str, body: Value) -> HttpResponse {
        send(api, "PUT", path, Some(body))
    }

    fn delete(api: &Api, path: &str, body: Value) -> HttpResponse {
        send(api, "DELETE", path, Some(body))
    }

    const OPENCODE_FIXTURE: &str = r#"{
        "providers": [
            {
                "id": "groq",
                "display_name": "Groq",
                "apiBase": "https://api.groq.com/openai/v1",
                "apiKey": "${GROQ_API_KEY}"
            },
            {
                "id": "literal-co",
                "display_name": "Literal Co",
                "apiBase": "https://literal.example/v1",
                "apiKey": "sk-very-secret-literal-value"
            }
        ]
    }"#;

    // -- Read-only route tests ---------------------------------------------

    #[test]
    fn summary_returns_counts_and_settings() {
        let (_dir, api) = setup("summary");
        let resp = get(&api, "/api/v1/summary");
        assert_eq!(resp.status, 200);
        let v = body_json(&resp);
        assert_eq!(v["providers"], 1);
        assert_eq!(v["models"], 1);
        assert_eq!(v["deployments"], 1);
        assert_eq!(v["profiles"], 1);
        assert_eq!(v["agents"], 0);
        assert_eq!(v["settings"]["default_profile"], "coding");
        assert_eq!(v["errors"], json!([]));
    }

    #[test]
    fn providers_and_models_have_expected_shape_and_no_secret_values() {
        let (_dir, api) = setup("lists");
        let resp = get(&api, "/api/v1/providers");
        assert_eq!(resp.status, 200);
        let v = body_json(&resp);
        let providers = v["providers"].as_array().expect("providers array");
        assert_eq!(providers.len(), 1);
        let p = &providers[0];
        assert_eq!(p["id"], "openrouter");
        assert_eq!(p["authentication"]["type"], "bearer");
        assert_eq!(p["authentication"]["secret_ref"], "keychain:umr/openrouter");
        let text = resp.body_string();
        assert!(!text.contains("sk-"));

        let resp = get(&api, "/api/v1/models");
        assert_eq!(resp.status, 200);
        let v = body_json(&resp);
        let models = v["models"].as_array().expect("models array");
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["id"], "glm-53-flash");
        assert_eq!(models[0]["name"], "GLM 5.3 Flash");

        let resp = get(&api, "/api/v1/deployments");
        assert_eq!(resp.status, 200);
        assert_eq!(body_json(&resp)["deployments"].as_array().unwrap().len(), 1);

        let resp = get(&api, "/api/v1/profiles");
        assert_eq!(resp.status, 200);
        let v = body_json(&resp);
        assert_eq!(v["default_profile"], "coding");
        assert_eq!(v["profiles"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn agents_reports_unmounted_agents_not_detected() {
        let (_dir, api) = setup("agents");
        let resp = get(&api, "/api/v1/agents");
        assert_eq!(resp.status, 200);
        let v = body_json(&resp);
        let agents = v["agents"].as_array().unwrap();
        assert_eq!(agents.len(), 6);
        for a in agents {
            assert_eq!(
                a["detected"], false,
                "agent {:?} should be undetected",
                a["id"]
            );
        }
    }

    #[test]
    fn agents_reports_new_agent_detectors_and_inspects_them() {
        let (dir, api) = setup("agents-new-detectors");

        let claude_cfg = dir.path.join(".claude").join("settings.json");
        fs::create_dir_all(claude_cfg.parent().unwrap()).unwrap();
        fs::write(
            &claude_cfg,
            r#"{"env":{"ANTHROPIC_API_KEY":"sk-fixture"},"additionalModels":[{"id":"anthropic/claude-3-5-sonnet"}]}"#,
        )
        .unwrap();
        let gemini_cfg = dir.path.join(".gemini").join("config.json");
        fs::create_dir_all(gemini_cfg.parent().unwrap()).unwrap();
        fs::write(
            &gemini_cfg,
            r#"{"env":{"GEMINI_API_KEY":"sk-fixture"},"chatModel":"gemini-1.5-pro"}"#,
        )
        .unwrap();
        let codex_cfg = dir.path.join(".codex").join("config.toml");
        fs::create_dir_all(codex_cfg.parent().unwrap()).unwrap();
        fs::write(
            &codex_cfg,
            "[models]\n\"gpt-4o\" = {}\n[api_key]\nenv_key = \"OPENAI_API_KEY\"\n",
        )
        .unwrap();
        fs::write(
            dir.path.join(".aider.conf.json"),
            r#"{"model_provider_base_urls":{"anthropic":{"api_key_env":"ANTHROPIC_API_KEY"}}}"#,
        )
        .unwrap();

        let resp = get(&api, "/api/v1/agents");
        assert_eq!(resp.status, 200);
        let v = body_json(&resp);
        let agents = v["agents"].as_array().unwrap();
        for id in ["aider", "codex", "claude", "gemini"] {
            let agent = agents
                .iter()
                .find(|a| a["id"] == id)
                .unwrap_or_else(|| panic!("{id} present"));
            assert_eq!(agent["detected"], true, "{id} detected");
            assert_ne!(agent["note"], json!("no detector available yet"));
        }
        let text = resp.body_string();
        assert!(!text.contains("no detector available yet"));
        assert!(!text.contains("sk-fixture"));

        // Inspect uses the detected default config path for each agent.
        for id in ["aider", "codex", "claude", "gemini"] {
            let resp = post(&api, &format!("/api/v1/agents/{id}/inspect"), json!({}));
            assert_eq!(resp.status, 200, "{id} inspect");
            let v = body_json(&resp);
            assert_eq!(v["agent"], id);
            assert!(!v["providers"].as_array().unwrap().is_empty());
        }
    }

    #[test]
    fn agents_reports_opencode_go_detection_metadata() {
        let (_dir, api) = setup("agents-opencode-go");
        let resp = get(&api, "/api/v1/agents");
        assert_eq!(resp.status, 200);
        let v = body_json(&resp);
        assert_eq!(v["opencode_go"]["provider_id"], "opencode-go");
        assert_eq!(
            v["opencode_go"]["base_url"],
            "https://opencode.ai/inference/go/openai/v1"
        );
        assert_eq!(v["opencode_go"]["env_var"], "OPENCODE_API_KEY");
        assert_eq!(v["opencode_go"]["detected"], false);
    }

    #[test]
    fn register_opencode_go_requires_confirm_backs_up_and_is_idempotent() {
        let (dir, api) = setup("register-opencode-go");
        let before = fs::read_to_string(api.registry_path()).unwrap();

        let resp = post(&api, "/api/v1/providers/opencode-go/register", json!({}));
        assert_eq!(resp.status, 400);
        assert_eq!(body_json(&resp)["error"]["type"], "confirmation_required");
        assert_eq!(fs::read_to_string(api.registry_path()).unwrap(), before);

        let resp = post(
            &api,
            "/api/v1/providers/opencode-go/register",
            json!({"confirm": false}),
        );
        assert_eq!(resp.status, 400);
        assert_eq!(fs::read_to_string(api.registry_path()).unwrap(), before);

        let resp = post(
            &api,
            "/api/v1/providers/opencode-go/register",
            json!({"confirm": true}),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let v = body_json(&resp);
        assert_eq!(v["applied"], true);
        assert_eq!(v["added_providers"], 1);
        assert!(v["added_deployments"].as_u64().unwrap() > 0);
        assert!(v["backup"].as_str().is_some(), "expected a backup path");
        let backup_dir = PathBuf::from(v["backup"].as_str().unwrap());
        assert!(backup_dir.join("registry.json").exists());

        let reg = umr_config::load_registry(api.registry_path()).unwrap();
        let provider = reg.providers.get("opencode-go").expect("provider added");
        assert_eq!(provider.protocol, ProtocolId::openai_chat());
        assert_eq!(provider.base_url, umr_adapters::OPENCODE_GO_BASE_URL);
        match &provider.authentication {
            Authentication::Bearer { secret_ref } => {
                assert_eq!(secret_ref.to_ref_string(), "environment:OPENCODE_API_KEY");
            }
            other => panic!("expected bearer auth, got {other:?}"),
        }
        assert!(reg.models.contains_key("deepseek-v4.1-flash"));
        assert!(reg
            .deployments
            .contains_key(&umr_adapters::opencode_go_deployment_key(
                "deepseek-v4.1-flash"
            )));
        assert_eq!(reg.validate_references(), Vec::<String>::new());
        let text = fs::read_to_string(api.registry_path()).unwrap();
        assert!(!text.contains("oc_sk_"));

        let after_first = fs::read_to_string(api.registry_path()).unwrap();
        let resp = post(
            &api,
            "/api/v1/providers/opencode-go/register",
            json!({"confirm": true}),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let v = body_json(&resp);
        assert_eq!(v["applied"], false);
        assert_eq!(v["added_providers"], 0);
        assert!(v["backup"].is_null());
        assert_eq!(
            fs::read_to_string(api.registry_path()).unwrap(),
            after_first
        );
        let _ = dir;
    }

    #[test]
    fn import_plan_pi_includes_opencode_go_when_console_marker_present() {
        let (dir, api) = setup("import-pi-ocgo");
        let settings = dir.path.join(".pi").join("agent").join("settings.json");
        fs::create_dir_all(settings.parent().unwrap()).unwrap();
        fs::write(
            &settings,
            r#"{"models":[{"id":"pi/anthropic","provider":"anthropic","api_base":"https://api.anthropic.com","api_key":"${ANTHROPIC_API_KEY}"}]}"#,
        )
        .unwrap();

        let resp = post(
            &api,
            "/api/v1/import/plan",
            json!({"agent": "pi", "config_file": settings.display().to_string()}),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let v = body_json(&resp);
        assert!(v["providers"]
            .as_array()
            .unwrap()
            .iter()
            .all(|p| p["id"] != "opencode-go"));

        let console = dir
            .path
            .join(".local")
            .join("share")
            .join("opencode-console");
        fs::create_dir_all(&console).unwrap();
        fs::write(console.join("pi.json"), r#"{"paths":{}}"#).unwrap();

        let resp = post(
            &api,
            "/api/v1/import/plan",
            json!({"agent": "pi", "config_file": settings.display().to_string()}),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let v = body_json(&resp);
        let providers = v["providers"].as_array().unwrap();
        let opencode_go = providers
            .iter()
            .find(|p| p["id"] == "opencode-go")
            .expect("opencode-go proposed");
        assert_eq!(opencode_go["ownership"], "umr_managed");
        assert!(opencode_go["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m == "deepseek-v4.1-flash"));
        let creds = v["credentials"].as_array().unwrap();
        let cred = creds
            .iter()
            .find(|c| c["provider"] == "opencode-go")
            .expect("credential status");
        assert_eq!(cred["status"], "environment_ref");
    }

    #[test]
    fn agent_default_model_sets_opencode_and_pi_settings() {
        let (dir, api) = setup("agent-default-model");
        let oc_dir = dir.path.join(".config").join("opencode");
        fs::create_dir_all(&oc_dir).unwrap();
        let oc_cfg = oc_dir.join("opencode.jsonc");
        fs::write(
            &oc_cfg,
            r#"{"model":"old/model","providers":{"umr-gateway":{"name":"UMR Gateway","models":{"old":{"name":"old"}}}}}"#,
        )
        .unwrap();

        let resp = post(
            &api,
            "/api/v1/agents/opencode/default-model",
            json!({
                "confirm": true,
                "provider": "umr-gateway",
                "model": "glm-5.3-flash",
                "models": ["glm-5.3-flash", "other-model"]
            }),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let v = body_json(&resp);
        assert_eq!(v["updated"], true);
        let text = fs::read_to_string(&oc_cfg).unwrap();
        let json: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(json["model"], "umr-gateway/glm-5.3-flash");
        let ug = &json["providers"]["umr-gateway"];
        assert_eq!(ug["discovery"]["format"], "openai");
        assert_eq!(ug["package"], "@opencode/ai/providers/openai-compatible");
        assert!(
            ug.get("models").is_none(),
            "static models map replaced by discovery"
        );

        let pi_dir = dir.path.join(".pi").join("agent");
        fs::create_dir_all(&pi_dir).unwrap();
        fs::write(
            pi_dir.join("models.json"),
            r#"{"providers":{"umr-gateway":{"models":[{"id":"umr-gateway"}]}}}"#,
        )
        .unwrap();
        fs::write(
            pi_dir.join("settings.json"),
            r#"{"defaultProvider":"old","defaultModel":"old-model","x":1}"#,
        )
        .unwrap();
        let resp = post(
            &api,
            "/api/v1/agents/pi/default-model",
            json!({
                "confirm": true,
                "provider": "umr-gateway",
                "model": "glm-5.3-flash",
                "models": ["glm-5.3-flash", "other-model"]
            }),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let text = fs::read_to_string(pi_dir.join("settings.json")).unwrap();
        let json: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(json["defaultProvider"], "umr-gateway");
        assert_eq!(json["defaultModel"], "glm-5.3-flash");
        assert_eq!(json["x"], 1);
        let mv: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(pi_dir.join("models.json")).unwrap()).unwrap();
        let ug_models = mv["providers"]["umr-gateway"]["models"].as_array().unwrap();
        assert_eq!(ug_models.len(), 2);
        assert_eq!(ug_models[0]["id"], "glm-5.3-flash");

        let resp = post(
            &api,
            "/api/v1/agents/aider/default-model",
            json!({"confirm": true, "provider": "umr-gateway", "model": "m"}),
        );
        assert_eq!(resp.status, 400);
        let resp = post(
            &api,
            "/api/v1/agents/opencode/default-model",
            json!({"provider": "umr-gateway", "model": "m"}),
        );
        assert_eq!(resp.status, 400);
    }

    #[test]
    fn refresh_agent_models_rewrites_gateway_model_lists() {
        let (dir, api) = setup("refresh-models");
        let oc_dir = dir.path.join(".config").join("opencode");
        fs::create_dir_all(&oc_dir).unwrap();
        let oc_cfg = oc_dir.join("opencode.jsonc");
        fs::write(
            &oc_cfg,
            r#"{"model":"umr-gateway/old","providers":{"umr-gateway":{"name":"UMR Gateway","models":{"old":{"name":"old"}}}}}"#,
        )
        .unwrap();
        let pi_dir = dir.path.join(".pi").join("agent");
        fs::create_dir_all(&pi_dir).unwrap();
        fs::write(
            pi_dir.join("models.json"),
            r#"{"providers":{"umr-gateway":{"models":[{"id":"old"}]}}}"#,
        )
        .unwrap();

        let resp = post(
            &api,
            "/api/v1/agents/refresh-models",
            json!({"confirm": true}),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let v = body_json(&resp);
        assert_eq!(v["refreshed"], true);
        let agents = v["agents"].as_array().unwrap();
        assert!(agents
            .iter()
            .any(|a| a["agent"] == "opencode" && a["updated"] == true));
        assert!(agents
            .iter()
            .any(|a| a["agent"] == "pi" && a["updated"] == true));

        let text = fs::read_to_string(&oc_cfg).unwrap();
        let json: serde_json::Value = serde_json::from_str(&text).unwrap();
        let ug = &json["providers"]["umr-gateway"];
        assert_eq!(ug["discovery"]["format"], "openai");
        assert_eq!(ug["package"], "@opencode/ai/providers/openai-compatible");
        assert!(
            ug.get("models").is_none(),
            "static models cleared for discovery"
        );
        assert_eq!(json["model"], "umr-gateway/old", "default model untouched");

        let ext = pi_dir.join("extensions").join("umr-gateway.ts");
        let ext_text = fs::read_to_string(&ext).expect("pi extension installed");
        assert!(ext_text.contains("umr-gateway"));
        assert!(ext_text.contains("refreshModels"));

        let resp = post(&api, "/api/v1/agents/refresh-models", json!({}));
        assert_eq!(resp.status, 400);
    }

    #[test]
    fn pi_extension_status_and_install_endpoints() {
        let (dir, api) = setup("pi-extension");
        // not detected initially
        let resp = get(&api, "/api/v1/agents/pi/extension");
        assert_eq!(resp.status, 200);
        let v = body_json(&resp);
        assert_eq!(v["detected"], false);
        assert_eq!(v["installed"], false);
        assert_eq!(v["up_to_date"], false);

        // make pi detectable
        let pi_dir = dir.path.join(".pi").join("agent");
        fs::create_dir_all(&pi_dir).unwrap();
        fs::write(pi_dir.join("models.json"), r#"{"providers":{}}"#).unwrap();
        let v = body_json(&get(&api, "/api/v1/agents/pi/extension"));
        assert_eq!(v["detected"], true);
        assert_eq!(v["installed"], false);

        // confirm required
        let resp = post(&api, "/api/v1/agents/pi/extension", json!({}));
        assert_eq!(resp.status, 400);

        let resp = post(
            &api,
            "/api/v1/agents/pi/extension",
            json!({"confirm": true}),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let v = body_json(&resp);
        assert_eq!(v["installed"], true);
        assert_eq!(v["updated"], true);

        let v = body_json(&get(&api, "/api/v1/agents/pi/extension"));
        assert_eq!(v["installed"], true);
        assert_eq!(v["up_to_date"], true);

        // idempotent second install: nothing rewritten
        let v = body_json(&post(
            &api,
            "/api/v1/agents/pi/extension",
            json!({"confirm": true}),
        ));
        assert_eq!(v["updated"], false);

        // other methods rejected
        let resp = api.handle(&HttpRequest {
            method: "DELETE".into(),
            path: "/api/v1/agents/pi/extension".into(),
            headers: vec![],
            body: vec![],
        });
        assert_eq!(resp.status, 405);
    }

    #[test]
    fn remote_keys_crud_and_scope() {
        let (_dir, api) = setup("remote-keys");
        let resp = post(
            &api,
            "/api/v1/remote-keys",
            json!({"confirm": true, "label": "laptop", "scope": "gateway", "allow": ["d1", "d1", "d2"]}),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let v = body_json(&resp);
        let token = v["token"].as_str().unwrap().to_string();
        assert!(token.starts_with("umr_"));
        let id = v["key"]["id"].as_str().unwrap().to_string();
        assert_eq!(v["key"]["scope"], "gateway");
        assert_eq!(v["key"]["allow"], json!(["d1", "d2"]));

        let list = get(&api, "/api/v1/remote-keys").body_string();
        assert!(list.contains("laptop"));
        assert!(!list.contains(&token), "list must never reveal the token");
        assert!(!list.contains("token_hash"));

        let resp = post(
            &api,
            "/api/v1/remote-keys",
            json!({"confirm": true, "label": "adm", "scope": "admin", "allow": ["d1"]}),
        );
        assert_eq!(resp.status, 400);
        let resp = post(
            &api,
            "/api/v1/remote-keys",
            json!({"confirm": true, "label": "x", "scope": "root"}),
        );
        assert_eq!(resp.status, 400);

        let del = |body: &'static [u8]| HttpRequest {
            method: "DELETE".into(),
            path: format!("/api/v1/remote-keys/{id}"),
            headers: vec![("content-type".into(), "application/json".into())],
            body: body.to_vec(),
        };
        assert_eq!(api.handle(&del(b"{}")).status, 400);
        assert_eq!(api.handle(&del(br#"{"confirm":true}"#)).status, 200);
        assert_eq!(api.handle(&del(br#"{"confirm":true}"#)).status, 404);
    }

    #[test]
    fn require_auth_enforces_bearer_admin_scope_and_headers() {
        let (dir, api0) = setup("remote-auth");
        let reg_path = api0.registry_path().to_path_buf();
        let api = Api::with_home(&reg_path, &dir.path).with_require_auth(true);

        assert_eq!(get(&api, "/api/v1/summary").status, 401);

        let keys_path = umr_secrets::remote_keys::default_remote_keys_path(&dir.path);
        let mut store = umr_secrets::remote_keys::RemoteKeyStore::default();
        let admin = store.create("adm", umr_secrets::remote_keys::KeyScope::Admin, None);
        let gw = store.create("gw", umr_secrets::remote_keys::KeyScope::Gateway, None);
        store.save(&keys_path).unwrap();

        let req = |token: Option<&str>| HttpRequest {
            method: "GET".into(),
            path: "/api/v1/summary".into(),
            headers: token
                .map(|t| vec![("authorization".to_string(), format!("Bearer {t}"))])
                .unwrap_or_default(),
            body: vec![],
        };
        assert_eq!(api.handle(&req(Some("bogus"))).status, 401);
        assert_eq!(api.handle(&req(Some(&gw.token))).status, 403);
        assert_eq!(api.handle(&req(Some(&admin.token))).status, 200);

        // static assets remain reachable (UI login screen) without a token
        let ui_req = HttpRequest {
            method: "GET".into(),
            path: "/".into(),
            headers: vec![],
            body: vec![],
        };
        assert_eq!(api.handle(&ui_req).status, 200);

        // foreign Host rejected even with a valid admin token
        let mut host_req = req(Some(&admin.token));
        host_req
            .headers
            .push(("host".into(), "evil.example.com".into()));
        assert_eq!(api.handle(&host_req).status, 403);

        // foreign Origin on a mutation rejected
        let req_bad_origin = HttpRequest {
            method: "POST".into(),
            path: "/api/v1/remote-keys".into(),
            headers: vec![
                ("content-type".into(), "application/json".into()),
                ("authorization".into(), format!("Bearer {}", admin.token)),
                ("origin".into(), "https://evil.example.com".into()),
            ],
            body: br#"{"confirm":true,"label":"x","scope":"gateway"}"#.to_vec(),
        };
        assert_eq!(api.handle(&req_bad_origin).status, 403);
    }

    #[test]
    fn import_plan_expands_tilde_config_path() {
        let (dir, api) = setup("import-tilde");
        let cfg_dir = dir.path.join(".config").join("opencode");
        fs::create_dir_all(&cfg_dir).unwrap();
        fs::write(cfg_dir.join("opencode.jsonc"), OPENCODE_FIXTURE).unwrap();

        let resp = post(
            &api,
            "/api/v1/import/plan",
            json!({"agent": "opencode", "config_file": "~/.config/opencode/opencode.jsonc"}),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let v = body_json(&resp);
        assert!(
            v["providers"]
                .as_array()
                .unwrap()
                .iter()
                .any(|p| p["id"] == "groq"),
            "tilde path should resolve against the API home"
        );
    }

    #[test]
    fn import_plan_is_read_only_and_redacts_credentials() {
        let (dir, api) = setup("import-plan");
        let fixture = dir.path.join("opencode.jsonc");
        fs::write(&fixture, OPENCODE_FIXTURE).unwrap();
        let before = fs::read_to_string(api.registry_path()).unwrap();

        let resp = post(
            &api,
            "/api/v1/import/plan",
            json!({"agent": "opencode", "config_file": fixture.display().to_string()}),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let v = body_json(&resp);
        let ids: Vec<&str> = v["providers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["id"].as_str().unwrap())
            .collect();
        assert!(ids.contains(&"groq"));
        assert!(ids.contains(&"literal-co"));
        assert!(
            v["providers"]
                .as_array()
                .unwrap()
                .iter()
                .all(|p| p["models"].is_array()),
            "each proposed provider should include a models array"
        );
        let creds = v["credentials"].as_array().unwrap();
        let groq = creds.iter().find(|c| c["provider"] == "groq").unwrap();
        assert_eq!(groq["status"], "environment_ref");
        let literal = creds
            .iter()
            .find(|c| c["provider"] == "literal-co")
            .unwrap();
        assert_eq!(literal["status"], "present");

        let text = resp.body_string();
        assert!(
            !text.contains("sk-very-secret-literal-value"),
            "plan leaked a literal secret"
        );
        let after = fs::read_to_string(api.registry_path()).unwrap();
        assert_eq!(before, after, "import plan must not modify the registry");
    }

    #[test]
    fn import_apply_requires_confirm_and_writes_nothing() {
        let (dir, api) = setup("import-noconfirm");
        let fixture = dir.path.join("opencode.jsonc");
        fs::write(&fixture, OPENCODE_FIXTURE).unwrap();
        let before = fs::read_to_string(api.registry_path()).unwrap();

        let resp = post(
            &api,
            "/api/v1/import/apply",
            json!({"agent": "opencode", "config_file": fixture.display().to_string()}),
        );
        assert_eq!(resp.status, 400);
        let v = body_json(&resp);
        assert_eq!(v["error"]["type"], "confirmation_required");
        let after = fs::read_to_string(api.registry_path()).unwrap();
        assert_eq!(before, after, "missing confirm must not write");

        let resp = post(
            &api,
            "/api/v1/import/apply",
            json!({
                "agent": "opencode",
                "config_file": fixture.display().to_string(),
                "confirm": false
            }),
        );
        assert_eq!(resp.status, 400);
        assert_eq!(fs::read_to_string(api.registry_path()).unwrap(), before);
    }

    #[test]
    fn import_apply_adds_provider_backs_up_and_never_persists_literals() {
        let (dir, api) = setup("import-apply");
        let fixture = dir.path.join("opencode.jsonc");
        fs::write(&fixture, OPENCODE_FIXTURE).unwrap();

        let resp = post(
            &api,
            "/api/v1/import/apply",
            json!({
                "agent": "opencode",
                "config_file": fixture.display().to_string(),
                "confirm": true
            }),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let v = body_json(&resp);
        assert_eq!(v["applied"], true);
        assert_eq!(v["added_providers"], 1);
        assert!(v["backup"].as_str().is_some(), "expected a backup path");
        let backup_dir = PathBuf::from(v["backup"].as_str().unwrap());
        assert!(backup_dir.join("registry.json").exists());

        let reg_text = fs::read_to_string(api.registry_path()).unwrap();
        assert!(reg_text.contains("groq"));
        assert!(
            reg_text.contains("environment:GROQ_API_KEY"),
            "env reference should be persisted as a SecretRef"
        );
        assert!(
            !reg_text.contains("sk-very-secret-literal-value"),
            "literal credential must never be persisted"
        );
        let reg = umr_config::load_registry(api.registry_path()).unwrap();
        assert!(reg.providers.contains_key("groq"));
        assert!(!reg.providers.contains_key("literal-co"));
        let conflicts = v["conflicts"].as_array().unwrap();
        assert!(conflicts
            .iter()
            .any(|c| c.as_str().unwrap().contains("literal-co")));
        assert!(
            !v["conflicts"]
                .to_string()
                .contains("sk-very-secret-literal-value"),
            "conflict message must not echo the literal value"
        );
    }

    #[test]
    fn import_apply_with_selected_providers_only_adds_selected() {
        let (dir, api) = setup("import-select");
        let fixture = dir.path.join("opencode.jsonc");
        fs::write(&fixture, OPENCODE_FIXTURE).unwrap();

        let resp = post(
            &api,
            "/api/v1/import/apply",
            json!({
                "agent": "opencode",
                "config_file": fixture.display().to_string(),
                "confirm": true,
                "providers": ["groq"]
            }),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let v = body_json(&resp);
        assert_eq!(v["applied"], true);
        assert_eq!(v["added_providers"], 1);
        assert_eq!(v["selected_providers"], json!(["groq"]));
        assert_eq!(v["conflicts"], json!([]));
        let reg = umr_config::load_registry(api.registry_path()).unwrap();
        assert!(reg.providers.contains_key("groq"));
        assert!(!reg.providers.contains_key("literal-co"));

        // Selecting only the literal-credential provider considers just that
        // provider (conflict reported), leaving the registry untouched.
        let before = fs::read_to_string(api.registry_path()).unwrap();
        let resp = post(
            &api,
            "/api/v1/import/apply",
            json!({
                "agent": "opencode",
                "config_file": fixture.display().to_string(),
                "confirm": true,
                "providers": ["literal-co"]
            }),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let v = body_json(&resp);
        assert_eq!(v["applied"], false);
        assert_eq!(v["selected_providers"], json!(["literal-co"]));
        assert!(v["conflicts"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c.as_str().unwrap().contains("literal-co")));
        assert_eq!(
            fs::read_to_string(api.registry_path()).unwrap(),
            before,
            "conflicting selection must not modify the registry"
        );
    }

    #[test]
    fn import_apply_same_endpoint_existing_provider_is_already_present() {
        let (dir, api) = setup("import-same-endpoint");
        // OpenRouter entry with only models: built-in defaults give it the same
        // endpoint/protocol as the sample registry's openrouter provider (which
        // uses a keychain credential). Importing must not conflict or overwrite.
        let fixture = dir.path.join("opencode.jsonc");
        fs::write(
            &fixture,
            r#"{"providers":{"openrouter":{"models":{"z-ai/glm-5.3-flash:floor":{"name":"GLM 5.3 Flash"}}}}}"#,
        )
        .unwrap();
        let before = fs::read_to_string(api.registry_path()).unwrap();

        let resp = post(
            &api,
            "/api/v1/import/apply",
            json!({
                "agent": "opencode",
                "config_file": fixture.display().to_string(),
                "confirm": true,
                "providers": ["openrouter"]
            }),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let v = body_json(&resp);
        assert_eq!(v["applied"], false);
        assert_eq!(v["conflicts"], json!([]));
        assert!(
            v["already_present"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s.as_str().unwrap().contains("openrouter")),
            "openrouter should be reported already present, got: {}",
            v["already_present"]
        );
        let reg = umr_config::load_registry(api.registry_path()).unwrap();
        let existing = reg.providers.get("openrouter").expect("openrouter kept");
        assert!(
            matches!(
                existing.authentication,
                umr_core::provider::Authentication::Bearer { .. }
            ),
            "existing credential choice must not be overwritten"
        );
        assert_eq!(
            fs::read_to_string(api.registry_path()).unwrap(),
            before,
            "no write when everything is already present"
        );
    }

    #[test]
    fn import_apply_rejects_unknown_and_empty_provider_selection() {
        let (dir, api) = setup("import-select-invalid");
        let fixture = dir.path.join("opencode.jsonc");
        fs::write(&fixture, OPENCODE_FIXTURE).unwrap();
        let before = fs::read_to_string(api.registry_path()).unwrap();

        let resp = post(
            &api,
            "/api/v1/import/apply",
            json!({
                "agent": "opencode",
                "config_file": fixture.display().to_string(),
                "confirm": true,
                "providers": ["nope"]
            }),
        );
        assert_eq!(resp.status, 400, "body: {}", resp.body_string());
        let v = body_json(&resp);
        let msg = v["error"]["message"].as_str().unwrap();
        assert!(msg.contains("nope"), "message: {msg}");
        assert!(
            msg.contains("groq") && msg.contains("literal-co"),
            "message: {msg}"
        );
        assert_eq!(fs::read_to_string(api.registry_path()).unwrap(), before);

        let resp = post(
            &api,
            "/api/v1/import/apply",
            json!({
                "agent": "opencode",
                "config_file": fixture.display().to_string(),
                "confirm": true,
                "providers": []
            }),
        );
        assert_eq!(resp.status, 400, "body: {}", resp.body_string());
        assert!(body_json(&resp)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("no providers selected"));
        assert_eq!(fs::read_to_string(api.registry_path()).unwrap(), before);

        let resp = post(
            &api,
            "/api/v1/import/apply",
            json!({
                "agent": "opencode",
                "config_file": fixture.display().to_string(),
                "confirm": true,
                "providers": "groq"
            }),
        );
        assert_eq!(resp.status, 400, "body: {}", resp.body_string());
        assert_eq!(fs::read_to_string(api.registry_path()).unwrap(), before);
    }

    #[test]
    fn import_apply_unix_backup_permissions_are_owner_only() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let (dir, api) = setup("import-perms");
            let fixture = dir.path.join("opencode.jsonc");
            fs::write(&fixture, OPENCODE_FIXTURE).unwrap();
            let resp = post(
                &api,
                "/api/v1/import/apply",
                json!({
                    "agent": "opencode",
                    "config_file": fixture.display().to_string(),
                    "confirm": true
                }),
            );
            assert_eq!(resp.status, 200);
            let v = body_json(&resp);
            let backup_dir = PathBuf::from(v["backup"].as_str().unwrap());
            let dir_mode = fs::metadata(&backup_dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            let file_mode = fs::metadata(backup_dir.join("registry.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600);
        }
    }

    // -- Sync -----------------------------------------------------------------

    #[test]
    fn sync_plan_returns_read_only_plan() {
        let (dir, api) = setup("sync-plan");
        let config = dir.path.join("opencode.jsonc");
        // Empty OpenCode config: registry provider should be planned as Create.
        fs::write(&config, r#"{"providers": []}"#).unwrap();
        let before = fs::read_to_string(&config).unwrap();

        let resp = post(
            &api,
            "/api/v1/sync/plan",
            json!({
                "agent": "opencode",
                "agent_config": config.display().to_string(),
                "ownership": "umr"
            }),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let v = body_json(&resp);
        assert_eq!(v["agent"], "opencode");
        assert_eq!(v["ownership"], "umr_managed");
        assert_eq!(v["has_conflicts"], false);
        let changes = v["changes"].as_array().unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0]["kind"], "create");
        assert_eq!(changes[0]["target"], "openrouter");
        assert_eq!(fs::read_to_string(&config).unwrap(), before);
    }

    #[test]
    fn sync_apply_requires_confirm_then_applies_and_rolls_back() {
        let (dir, api) = setup("sync-apply");
        let config = dir.path.join("opencode.jsonc");
        let original = r#"{"providers": []}"#;
        fs::write(&config, original).unwrap();

        let body = json!({
            "agent": "opencode",
            "agent_config": config.display().to_string(),
            "ownership": "umr"
        });
        let resp = post(&api, "/api/v1/sync/apply", body.clone());
        assert_eq!(resp.status, 400);
        assert_eq!(body_json(&resp)["error"]["type"], "confirmation_required");
        assert_eq!(fs::read_to_string(&config).unwrap(), original);

        let mut confirmed = body.clone();
        confirmed["confirm"] = json!(true);
        let resp = post(&api, "/api/v1/sync/apply", confirmed);
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let v = body_json(&resp);
        assert_eq!(v["applied"], true);
        let backups = v["backups"].as_array().unwrap();
        assert_eq!(backups.len(), 1);
        let backup_id = backups[0]["id"].as_str().unwrap().to_string();
        let applied_text = fs::read_to_string(&config).unwrap();
        assert!(
            applied_text.contains("openrouter"),
            "sync should create the provider entry: {applied_text}"
        );

        // History lists the backup for the config path.
        let history_path = format!(
            "/api/v1/sync/history?agent_config={}",
            config.display().to_string().replace('/', "%2F")
        );
        let resp = get(&api, &history_path);
        assert_eq!(resp.status, 200);
        let hv = body_json(&resp);
        let ids: Vec<String> = hv["backups"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| b["id"].as_str().unwrap().to_string())
            .collect();
        assert!(ids.contains(&backup_id), "backups listed: {ids:?}");

        // Rollback requires confirm.
        let rollback_body = json!({
            "agent": "opencode",
            "agent_config": config.display().to_string(),
            "backup_id": backup_id
        });
        let resp = post(&api, "/api/v1/sync/rollback", rollback_body.clone());
        assert_eq!(resp.status, 400);
        assert_eq!(fs::read_to_string(&config).unwrap(), applied_text);

        let mut confirmed_rb = rollback_body;
        confirmed_rb["confirm"] = json!(true);
        let resp = post(&api, "/api/v1/sync/rollback", confirmed_rb);
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        assert_eq!(body_json(&resp)["rolled_back"], true);

        let restored = fs::read_to_string(&config).unwrap();
        let restored_value: Value = serde_json::from_str(&restored).unwrap();
        assert_eq!(
            restored_value["providers"].as_array().unwrap().len(),
            0,
            "rollback should restore the original empty provider list"
        );
    }

    #[test]
    fn rollback_rejects_path_traversal_backup_id() {
        let (dir, api) = setup("rollback-traversal");
        let config = dir.path.join("opencode.jsonc");
        fs::write(&config, r#"{"providers": []}"#).unwrap();
        let resp = post(
            &api,
            "/api/v1/sync/rollback",
            json!({
                "agent": "opencode",
                "agent_config": config.display().to_string(),
                "backup_id": "../etc",
                "confirm": true
            }),
        );
        assert_eq!(resp.status, 400);
    }

    // -- Settings / profiles --------------------------------------------------

    #[test]
    fn settings_get_and_validate_are_read_only() {
        let (_dir, api) = setup("settings");
        let before = fs::read_to_string(api.registry_path()).unwrap();
        let resp = get(&api, "/api/v1/settings");
        assert_eq!(resp.status, 200);
        let v = body_json(&resp);
        assert_eq!(v["settings"]["default_profile"], "coding");
        assert!(v["settings"].get("version").is_some());

        let resp = post(&api, "/api/v1/settings/validate", json!({}));
        assert_eq!(resp.status, 200);
        let v = body_json(&resp);
        assert_eq!(v["valid"], true);
        assert_eq!(v["errors"], json!([]));
        assert_eq!(fs::read_to_string(api.registry_path()).unwrap(), before);
    }

    #[test]
    fn settings_validate_reports_invalid_registry_file() {
        let (dir, api) = setup("settings-invalid");
        let bad = dir.path.join("bad.jsonc");
        fs::write(&bad, r#"{"version": "nope", "providers": {}}"#).unwrap();
        let resp = post(
            &api,
            "/api/v1/settings/validate",
            json!({"file": bad.display().to_string()}),
        );
        assert_eq!(resp.status, 200);
        let v = body_json(&resp);
        assert_eq!(v["valid"], false);
        assert!(!v["errors"].as_array().unwrap().is_empty());
    }

    #[test]
    fn settings_get_exposes_all_fields_and_put_requires_confirm() {
        let (_dir, api) = setup("settings-put-confirm");
        let resp = get(&api, "/api/v1/settings");
        assert_eq!(resp.status, 200);
        let v = body_json(&resp);
        assert_eq!(v["settings"]["default_profile"], "coding");
        assert_eq!(v["settings"]["auto_sync"], false);
        assert_eq!(v["settings"]["backup_before_sync"], true);
        assert_eq!(v["settings"]["background_discovery"], false);
        assert!(v["settings"].get("version").is_some());

        let before = fs::read_to_string(api.registry_path()).unwrap();
        let resp = put(&api, "/api/v1/settings", json!({"auto_sync": true}));
        assert_eq!(resp.status, 400);
        assert_eq!(body_json(&resp)["error"]["type"], "confirmation_required");
        assert_eq!(fs::read_to_string(api.registry_path()).unwrap(), before);

        let resp = put(&api, "/api/v1/settings", json!({"confirm": true}));
        assert_eq!(resp.status, 400);
        assert_eq!(fs::read_to_string(api.registry_path()).unwrap(), before);

        let resp = put(
            &api,
            "/api/v1/settings",
            json!({"confirm": true, "auto_sync": "yes"}),
        );
        assert_eq!(resp.status, 400);
        assert_eq!(fs::read_to_string(api.registry_path()).unwrap(), before);
    }

    #[test]
    fn settings_put_updates_booleans_persists_and_backs_up() {
        let (_dir, api) = setup("settings-put");
        let resp = put(
            &api,
            "/api/v1/settings",
            json!({
                "confirm": true,
                "auto_sync": true,
                "background_discovery": true,
                "backup_before_sync": false,
            }),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let v = body_json(&resp);
        assert_eq!(v["updated"], true);
        assert_eq!(v["settings"]["auto_sync"], true);
        assert_eq!(v["settings"]["background_discovery"], true);
        assert_eq!(v["settings"]["backup_before_sync"], false);
        assert_eq!(v["summary"]["settings"]["auto_sync"], true);
        assert!(v["backup"].as_str().is_some(), "expected a backup path");
        let backup_dir = PathBuf::from(v["backup"].as_str().unwrap());
        assert!(backup_dir.join("registry.json").exists());

        let reg = umr_config::load_registry(api.registry_path()).unwrap();
        assert!(reg.settings.auto_sync);
        assert!(reg.settings.background_discovery);
        assert!(!reg.settings.backup_before_sync);

        let resp = get(&api, "/api/v1/settings");
        let v = body_json(&resp);
        assert_eq!(v["settings"]["auto_sync"], true);
        assert_eq!(v["settings"]["background_discovery"], true);
        assert_eq!(v["settings"]["backup_before_sync"], false);
    }

    #[test]
    fn settings_put_validates_default_profile_and_clears() {
        let (_dir, api) = setup("settings-default-profile");
        let before = fs::read_to_string(api.registry_path()).unwrap();
        let resp = put(
            &api,
            "/api/v1/settings",
            json!({"confirm": true, "default_profile": "ghost"}),
        );
        assert_eq!(resp.status, 400);
        assert_eq!(fs::read_to_string(api.registry_path()).unwrap(), before);

        let resp = put(
            &api,
            "/api/v1/settings",
            json!({"confirm": true, "default_profile": 7}),
        );
        assert_eq!(resp.status, 400);
        assert_eq!(fs::read_to_string(api.registry_path()).unwrap(), before);

        let resp = put(
            &api,
            "/api/v1/settings",
            json!({"confirm": true, "default_profile": null}),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let v = body_json(&resp);
        assert!(v["settings"]["default_profile"].is_null());
        assert!(v["summary"]["settings"]["default_profile"].is_null());
        assert!(v["backup"].as_str().is_some());
        let reg = umr_config::load_registry(api.registry_path()).unwrap();
        assert!(reg.settings.default_profile.is_none());
    }

    #[test]
    fn settings_get_exposes_new_defaults_for_old_registry() {
        let (_dir, api) = setup("settings-new-defaults");
        let v = body_json(&get(&api, "/api/v1/settings"));
        assert_eq!(v["settings"]["log_level"], "info");
        assert_eq!(v["settings"]["save_logs_to_disk"], false);
        assert_eq!(v["settings"]["record_usage_history"], true);
        assert_eq!(
            v["settings"]["default_generation"],
            json!({
                "temperature": null,
                "top_p": null,
                "top_k": null,
                "repetition_penalty": null,
                "max_tokens": null
            })
        );
    }

    #[test]
    fn settings_put_updates_generation_logging_and_backs_up() {
        let (_dir, api) = setup("settings-generation");
        let resp = put(
            &api,
            "/api/v1/settings",
            json!({
                "confirm": true,
                "default_generation": {"temperature": 0.7, "top_p": 0.9},
                "log_level": "debug",
                "save_logs_to_disk": true,
                "record_usage_history": false,
            }),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let v = body_json(&resp);
        assert_eq!(v["settings"]["default_generation"]["temperature"], 0.7);
        assert_eq!(v["settings"]["default_generation"]["top_p"], 0.9);
        assert!(v["settings"]["default_generation"]["top_k"].is_null());
        assert_eq!(v["settings"]["log_level"], "debug");
        assert_eq!(v["settings"]["save_logs_to_disk"], true);
        assert_eq!(v["settings"]["record_usage_history"], false);
        assert!(v["backup"].as_str().is_some(), "expected a backup path");

        let reg = umr_config::load_registry(api.registry_path()).unwrap();
        let dg = &reg.settings.default_generation;
        assert_eq!(dg.temperature, Some(0.7));
        assert_eq!(dg.top_p, Some(0.9));
        assert_eq!(reg.settings.log_level, "debug");
        assert!(reg.settings.save_logs_to_disk);
        assert!(!reg.settings.record_usage_history);

        // Partial update merges onto existing default_generation and can clear.
        let resp = put(
            &api,
            "/api/v1/settings",
            json!({
                "confirm": true,
                "default_generation": {
                    "top_k": 40,
                    "repetition_penalty": 1.1,
                    "max_tokens": 512,
                    "temperature": null
                }
            }),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let v = body_json(&resp);
        assert!(v["settings"]["default_generation"]["temperature"].is_null());
        assert_eq!(v["settings"]["default_generation"]["top_p"], 0.9);
        assert_eq!(v["settings"]["default_generation"]["top_k"], 40);
        assert_eq!(
            v["settings"]["default_generation"]["repetition_penalty"],
            1.1
        );
        assert_eq!(v["settings"]["default_generation"]["max_tokens"], 512);
        // Unrelated fields survive the partial update.
        assert_eq!(v["settings"]["log_level"], "debug");
    }

    #[test]
    fn settings_put_rejects_invalid_new_fields_without_changing_registry() {
        let (_dir, api) = setup("settings-validation-new");
        let before = fs::read_to_string(api.registry_path()).unwrap();
        let bad_bodies = [
            json!({"confirm": true, "log_level": "verbose"}),
            json!({"confirm": true, "log_level": 3}),
            json!({"confirm": true, "default_generation": "fast"}),
            json!({"confirm": true, "default_generation": {"temperature": -0.1}}),
            json!({"confirm": true, "default_generation": {"top_p": 1.5}}),
            json!({"confirm": true, "default_generation": {"top_k": 0}}),
            json!({"confirm": true, "default_generation": {"repetition_penalty": 0.0}}),
            json!({"confirm": true, "default_generation": {"max_tokens": -5}}),
            json!({"confirm": true, "default_generation": {"nope": 1}}),
            json!({"confirm": true, "save_logs_to_disk": "yes"}),
            json!({"confirm": true, "record_usage_history": 1}),
        ];
        for body in bad_bodies {
            let resp = put(&api, "/api/v1/settings", body.clone());
            assert_eq!(
                resp.status,
                400,
                "body: {body}; response: {}",
                resp.body_string()
            );
            assert_eq!(fs::read_to_string(api.registry_path()).unwrap(), before);
        }
    }

    #[test]
    fn settings_put_default_profile_compatible_with_profile_use() {
        let (_dir, api) = setup("settings-profile-use");
        let resp = post(
            &api,
            "/api/v1/profiles",
            json!({
                "confirm": true,
                "id": "fast",
                "name": "Fast",
                "model": "glm-flash",
            }),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());

        let resp = put(
            &api,
            "/api/v1/settings",
            json!({"confirm": true, "default_profile": "fast"}),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        assert_eq!(body_json(&resp)["settings"]["default_profile"], "fast");
        assert_eq!(
            body_json(&get(&api, "/api/v1/profiles"))["default_profile"],
            "fast"
        );

        let resp = post(
            &api,
            "/api/v1/profiles/use",
            json!({"id": "coding", "confirm": true}),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        assert_eq!(body_json(&resp)["default_profile"], "coding");
        let reg = umr_config::load_registry(api.registry_path()).unwrap();
        assert_eq!(reg.settings.default_profile.as_deref(), Some("coding"));
        assert_eq!(reg.profiles.len(), 2);
    }

    // -- Desktop preferences --------------------------------------------------

    #[test]
    fn desktop_preferences_get_default_when_file_missing() {
        let (dir, api) = setup("desktop-prefs-missing");
        let resp = get(&api, "/api/v1/desktop/preferences");
        assert_eq!(resp.status, 200);
        let v = body_json(&resp);
        assert_eq!(v["preferences"]["show_in_dock"], true);
        assert_eq!(v["platform"], std::env::consts::OS);
        let expected = dir.path.join(".config").join("umr").join("desktop.json");
        assert_eq!(v["path"], expected.display().to_string());
        assert!(
            !expected.exists(),
            "GET must not create the preferences file"
        );
    }

    #[test]
    fn desktop_preferences_put_requires_confirm_and_merges_unknown_keys() {
        let (dir, api) = setup("desktop-prefs-put");
        let pref_path = dir.path.join(".config").join("umr").join("desktop.json");
        fs::create_dir_all(pref_path.parent().unwrap()).unwrap();
        fs::write(
            &pref_path,
            serde_json::to_string(&json!({"theme": "dark", "show_in_dock": true})).unwrap(),
        )
        .unwrap();
        let before = fs::read_to_string(&pref_path).unwrap();

        let resp = put(
            &api,
            "/api/v1/desktop/preferences",
            json!({"show_in_dock": false}),
        );
        assert_eq!(resp.status, 400);
        assert_eq!(body_json(&resp)["error"]["type"], "confirmation_required");
        assert_eq!(fs::read_to_string(&pref_path).unwrap(), before);

        let resp = put(
            &api,
            "/api/v1/desktop/preferences",
            json!({"confirm": true, "show_in_dock": false, "bogus": true}),
        );
        assert_eq!(resp.status, 400);
        assert_eq!(fs::read_to_string(&pref_path).unwrap(), before);

        let resp = put(
            &api,
            "/api/v1/desktop/preferences",
            json!({"confirm": true, "show_in_dock": false}),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let v = body_json(&resp);
        assert_eq!(v["updated"], true);
        assert_eq!(v["preferences"]["show_in_dock"], false);
        assert_eq!(v["preferences"]["theme"], "dark");
        assert_eq!(v["path"], pref_path.display().to_string());

        let on_disk: Value =
            serde_json::from_str(&fs::read_to_string(&pref_path).unwrap()).unwrap();
        assert_eq!(on_disk["show_in_dock"], false);
        assert_eq!(on_disk["theme"], "dark");
        assert!(on_disk.get("bogus").is_none());

        let resp = get(&api, "/api/v1/desktop/preferences");
        let v = body_json(&resp);
        assert_eq!(v["preferences"]["show_in_dock"], false);
        assert_eq!(v["preferences"]["theme"], "dark");

        // Preferences writes must never touch the registry file.
        let reg = umr_config::load_registry(api.registry_path()).unwrap();
        assert_eq!(reg.settings.default_profile.as_deref(), Some("coding"));
    }

    #[test]
    fn desktop_preferences_malformed_file_falls_back_and_put_repairs() {
        let (dir, api) = setup("desktop-prefs-malformed");
        let pref_path = dir.path.join(".config").join("umr").join("desktop.json");
        fs::create_dir_all(pref_path.parent().unwrap()).unwrap();
        fs::write(&pref_path, "{not valid json").unwrap();

        let resp = get(&api, "/api/v1/desktop/preferences");
        assert_eq!(resp.status, 200);
        assert_eq!(body_json(&resp)["preferences"]["show_in_dock"], true);

        let resp = put(
            &api,
            "/api/v1/desktop/preferences",
            json!({"confirm": true, "show_in_dock": false}),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let on_disk: Value =
            serde_json::from_str(&fs::read_to_string(&pref_path).unwrap()).unwrap();
        assert_eq!(on_disk, json!({"show_in_dock": false}));
        assert_eq!(
            body_json(&get(&api, "/api/v1/desktop/preferences"))["preferences"]["show_in_dock"],
            false
        );
    }

    #[test]
    fn desktop_preferences_get_fills_all_defaults() {
        let (_dir, api) = setup("desktop-prefs-all-defaults");
        let v = body_json(&get(&api, "/api/v1/desktop/preferences"));
        assert_eq!(
            v["preferences"],
            json!({
                "show_in_dock": true,
                "auto_start_gateway": false,
                "refresh_interval_secs": 2,
                "number_scale": "higher",
                "tray_items": {
                    "cpu": true,
                    "gpu": true,
                    "memory": true,
                    "serving": true
                },
                "enhanced_readability": false
            })
        );
    }

    #[test]
    fn desktop_preferences_put_round_trips_each_field_and_merges_tray_items() {
        let (dir, api) = setup("desktop-prefs-roundtrip");
        let pref_path = dir.path.join(".config").join("umr").join("desktop.json");
        fs::create_dir_all(pref_path.parent().unwrap()).unwrap();
        fs::write(
            &pref_path,
            serde_json::to_string(&json!({"theme": "dark"})).unwrap(),
        )
        .unwrap();

        let resp = put(
            &api,
            "/api/v1/desktop/preferences",
            json!({
                "confirm": true,
                "show_in_dock": false,
                "auto_start_gateway": true,
                "refresh_interval_secs": 5,
                "number_scale": "exact",
                "tray_items": {"cpu": false, "serving": false},
                "enhanced_readability": true,
            }),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let v = body_json(&resp);
        assert_eq!(v["preferences"]["show_in_dock"], false);
        assert_eq!(v["preferences"]["auto_start_gateway"], true);
        assert_eq!(v["preferences"]["refresh_interval_secs"], 5);
        assert_eq!(v["preferences"]["number_scale"], "exact");
        assert_eq!(v["preferences"]["enhanced_readability"], true);
        assert_eq!(
            v["preferences"]["tray_items"],
            json!({"cpu": false, "gpu": true, "memory": true, "serving": false})
        );
        assert_eq!(v["preferences"]["theme"], "dark");

        // Partial tray update merges onto the on-disk partial object.
        let resp = put(
            &api,
            "/api/v1/desktop/preferences",
            json!({"confirm": true, "tray_items": {"gpu": false}}),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let v = body_json(&resp);
        assert_eq!(
            v["preferences"]["tray_items"],
            json!({"cpu": false, "gpu": false, "memory": true, "serving": false})
        );

        let on_disk: Value =
            serde_json::from_str(&fs::read_to_string(&pref_path).unwrap()).unwrap();
        assert_eq!(on_disk["theme"], "dark");
        assert_eq!(on_disk["show_in_dock"], false);
        assert_eq!(on_disk["tray_items"]["cpu"], false);

        let v = body_json(&get(&api, "/api/v1/desktop/preferences"));
        assert_eq!(v["preferences"]["refresh_interval_secs"], 5);
        assert_eq!(v["preferences"]["number_scale"], "exact");
        assert_eq!(v["preferences"]["enhanced_readability"], true);
    }

    #[test]
    fn desktop_preferences_put_rejects_invalid_values_without_writing() {
        let (dir, api) = setup("desktop-prefs-validation");
        let pref_path = dir.path.join(".config").join("umr").join("desktop.json");
        fs::create_dir_all(pref_path.parent().unwrap()).unwrap();
        fs::write(&pref_path, "{\"show_in_dock\": true}").unwrap();
        let before = fs::read_to_string(&pref_path).unwrap();
        let bad_bodies = [
            json!({"confirm": true, "show_in_dock": "yes"}),
            json!({"confirm": true, "auto_start_gateway": 1}),
            json!({"confirm": true, "refresh_interval_secs": 0}),
            json!({"confirm": true, "refresh_interval_secs": 61}),
            json!({"confirm": true, "refresh_interval_secs": "5"}),
            json!({"confirm": true, "refresh_interval_secs": 2.5}),
            json!({"confirm": true, "number_scale": "lower"}),
            json!({"confirm": true, "enhanced_readability": "true"}),
            json!({"confirm": true, "tray_items": {"cpu": "no"}}),
            json!({"confirm": true, "tray_items": {"disk": true}}),
            json!({"confirm": true, "tray_items": true}),
        ];
        for body in bad_bodies {
            let resp = put(&api, "/api/v1/desktop/preferences", body.clone());
            assert_eq!(
                resp.status,
                400,
                "body: {body}; response: {}",
                resp.body_string()
            );
            assert_eq!(fs::read_to_string(&pref_path).unwrap(), before);
        }
        // Unknown top-level keys still rejected.
        let resp = put(
            &api,
            "/api/v1/desktop/preferences",
            json!({"confirm": true, "bogus": true}),
        );
        assert_eq!(resp.status, 400);
        // Only confirm is not enough.
        let resp = put(
            &api,
            "/api/v1/desktop/preferences",
            json!({"confirm": true}),
        );
        assert_eq!(resp.status, 400);
    }

    #[test]
    fn profile_create_and_use_require_confirm_and_write() {
        let (_dir, api) = setup("profiles");
        let body = json!({
            "id": "fast",
            "name": "Fast",
            "model": "glm-flash"
        });
        let resp = post(&api, "/api/v1/profiles", body.clone());
        assert_eq!(resp.status, 400);
        assert_eq!(body_json(&resp)["error"]["type"], "confirmation_required");

        let mut confirmed = body;
        confirmed["confirm"] = json!(true);
        let resp = post(&api, "/api/v1/profiles", confirmed);
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let v = body_json(&resp);
        assert_eq!(v["created"], "fast");
        assert!(v["backup"].as_str().is_some());
        assert_eq!(v["summary"]["profiles"], 2);

        let resp = post(
            &api,
            "/api/v1/profiles/use",
            json!({"id": "fast", "confirm": true}),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        assert_eq!(body_json(&resp)["default_profile"], "fast");
        let reg = umr_config::load_registry(api.registry_path()).unwrap();
        assert_eq!(reg.settings.default_profile.as_deref(), Some("fast"));
    }

    // -- Resource CRUD API tests --------------------------------------------

    #[test]
    fn providers_crud_lifecycle_and_guards() {
        let (_dir, api) = setup("crud-providers");
        let resp = get(&api, "/api/v1/providers/openrouter");
        assert_eq!(resp.status, 200);
        assert_eq!(body_json(&resp)["provider"]["id"], "openrouter");
        assert_eq!(get(&api, "/api/v1/providers/ghost").status, 404);

        let base = json!({
            "id": "new-prov",
            "name": "New Provider",
            "protocol": "openai-chat-completions",
            "base_url": "https://example.test/v1"
        });
        let before = fs::read_to_string(api.registry_path()).unwrap();
        let resp = post(&api, "/api/v1/providers", base.clone());
        assert_eq!(resp.status, 400);
        assert_eq!(body_json(&resp)["error"]["type"], "confirmation_required");
        assert_eq!(fs::read_to_string(api.registry_path()).unwrap(), before);

        let mut dup = base.clone();
        dup["id"] = json!("openrouter");
        dup["confirm"] = json!(true);
        let resp = post(&api, "/api/v1/providers", dup);
        assert_eq!(resp.status, 409);

        let resp = post(
            &api,
            "/api/v1/providers",
            json!({
                "confirm": true,
                "id": "bad-url",
                "name": "Bad",
                "protocol": "openai-chat-completions",
                "base_url": "not-a-url"
            }),
        );
        assert_eq!(resp.status, 400);
        assert_eq!(body_json(&resp)["error"]["type"], "invalid_request_error");

        let resp = post(
            &api,
            "/api/v1/providers",
            json!({
                "confirm": true,
                "id": "plain",
                "name": "Plain",
                "protocol": "openai-chat-completions",
                "base_url": "https://example.test/v1",
                "authentication": {"type": "bearer", "secret_ref": "sk-literal-secret"}
            }),
        );
        assert_eq!(resp.status, 400);
        assert!(!resp.body_string().contains("sk-literal-secret"));

        let mut create = base;
        create["confirm"] = json!(true);
        create["kind"] = json!("hosted");
        create["authentication"] = json!({"type": "bearer", "secret_ref": "environment:NEW_KEY"});
        let resp = post(&api, "/api/v1/providers", create);
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let v = body_json(&resp);
        assert_eq!(v["created"], "new-prov");
        assert!(v["backup"].as_str().is_some());
        assert_eq!(v["summary"]["providers"], 2);
        assert_eq!(
            v["provider"]["authentication"]["secret_ref"],
            "environment:NEW_KEY"
        );
        let reg = umr_config::load_registry(api.registry_path()).unwrap();
        let stored = reg.providers.get("new-prov").unwrap();
        assert!(matches!(
            &stored.authentication,
            Authentication::Bearer { secret_ref }
                if secret_ref.to_ref_string() == "environment:NEW_KEY"
        ));
        assert!(!fs::read_to_string(api.registry_path())
            .unwrap()
            .contains("sk-literal-secret"));
        let list = body_json(&get(&api, "/api/v1/providers"));
        assert!(list["providers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["id"] == "new-prov"));

        let resp = put(
            &api,
            "/api/v1/providers/new-prov",
            json!({"name": "Renamed"}),
        );
        assert_eq!(resp.status, 400);
        assert_eq!(body_json(&resp)["error"]["type"], "confirmation_required");

        let resp = put(
            &api,
            "/api/v1/providers/new-prov",
            json!({
                "confirm": true,
                "name": "Renamed",
                "enabled": false,
                "authentication": {"type": "basic", "secret_ref": "keychain:umr/new"}
            }),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        assert_eq!(body_json(&resp)["updated"], "new-prov");
        let reg = umr_config::load_registry(api.registry_path()).unwrap();
        let stored = reg.providers.get("new-prov").unwrap();
        assert_eq!(stored.name, "Renamed");
        assert!(!stored.enabled);
        assert_eq!(
            stored.authentication,
            Authentication::Basic {
                secret_ref: SecretRef::new(SecretStore::Keychain, "umr/new")
            }
        );

        let resp = put(
            &api,
            "/api/v1/providers/new-prov",
            json!({"confirm": true, "kind": "bogus"}),
        );
        assert_eq!(resp.status, 400);
        assert_eq!(
            put(&api, "/api/v1/providers/ghost", json!({"confirm": true})).status,
            404
        );

        let resp = delete(
            &api,
            "/api/v1/providers/openrouter",
            json!({"confirm": true}),
        );
        assert_eq!(resp.status, 409);
        assert!(body_json(&resp)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("glm-flash"));

        let resp = delete(&api, "/api/v1/providers/new-prov", json!({"confirm": true}));
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let v = body_json(&resp);
        assert_eq!(v["deleted"], "new-prov");
        assert_eq!(v["summary"]["providers"], 1);
        let reg = umr_config::load_registry(api.registry_path()).unwrap();
        assert!(!reg.providers.contains_key("new-prov"));
        assert_eq!(
            delete(&api, "/api/v1/providers/new-prov", json!({"confirm": true})).status,
            404
        );
    }

    #[test]
    fn models_crud_lifecycle_and_guards() {
        let (_dir, api) = setup("crud-models");
        assert_eq!(get(&api, "/api/v1/models/glm-53-flash").status, 200);
        assert_eq!(get(&api, "/api/v1/models/ghost").status, 404);

        let resp = post(
            &api,
            "/api/v1/models",
            json!({"id": "m2", "name": "Model Two"}),
        );
        assert_eq!(resp.status, 400);
        assert_eq!(body_json(&resp)["error"]["type"], "confirmation_required");

        let resp = post(
            &api,
            "/api/v1/models",
            json!({"confirm": true, "id": "glm-53-flash", "name": "Dup"}),
        );
        assert_eq!(resp.status, 409);

        let resp = post(
            &api,
            "/api/v1/models",
            json!({"confirm": true, "id": "bad", "name": "Bad", "modalities": ["smell"]}),
        );
        assert_eq!(resp.status, 400);

        let resp = post(
            &api,
            "/api/v1/models",
            json!({
                "confirm": true,
                "id": "m2",
                "name": "Model Two",
                "modalities": ["text", "image"],
                "tags": ["fast"],
                "local_path": "/models/m2.gguf"
            }),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let v = body_json(&resp);
        assert_eq!(v["created"], "m2");
        assert!(v["backup"].as_str().is_some());
        assert_eq!(v["summary"]["models"], 2);
        let reg = umr_config::load_registry(api.registry_path()).unwrap();
        let m = reg.models.get("m2").unwrap();
        assert_eq!(m.modalities.len(), 2);
        assert_eq!(m.tags, vec!["fast".to_string()]);
        assert_eq!(m.local_path.as_deref(), Some("/models/m2.gguf"));
        let list = body_json(&get(&api, "/api/v1/models"));
        assert!(list["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["id"] == "m2"));

        let resp = put(
            &api,
            "/api/v1/models/m2",
            json!({"confirm": true, "name": "Model 2b", "tags": ["vision"], "local_path": null}),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        assert_eq!(body_json(&resp)["updated"], "m2");
        let reg = umr_config::load_registry(api.registry_path()).unwrap();
        let m = reg.models.get("m2").unwrap();
        assert_eq!(m.name, "Model 2b");
        assert_eq!(m.tags, vec!["vision".to_string()]);
        assert!(m.local_path.is_none());
        assert_eq!(
            put(&api, "/api/v1/models/ghost", json!({"confirm": true})).status,
            404
        );

        let resp = delete(
            &api,
            "/api/v1/models/glm-53-flash",
            json!({"confirm": true}),
        );
        assert_eq!(resp.status, 409);
        assert!(body_json(&resp)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("glm-flash"));
        assert_eq!(delete(&api, "/api/v1/models/m2", json!({})).status, 400);
        let resp = delete(&api, "/api/v1/models/m2", json!({"confirm": true}));
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        assert_eq!(body_json(&resp)["deleted"], "m2");
        assert_eq!(
            delete(&api, "/api/v1/models/m2", json!({"confirm": true})).status,
            404
        );
    }

    #[test]
    fn deployments_crud_lifecycle_and_guards() {
        let (_dir, api) = setup("crud-deployments");
        assert_eq!(get(&api, "/api/v1/deployments/glm-flash").status, 200);
        assert_eq!(get(&api, "/api/v1/deployments/ghost").status, 404);

        let valid = json!({
            "id": "dep2",
            "model": "glm-53-flash",
            "provider": "openrouter",
            "model_id": "z-ai/glm-5.3-flash:turbo"
        });
        assert_eq!(post(&api, "/api/v1/deployments", valid.clone()).status, 400);

        let mut dup = valid.clone();
        dup["id"] = json!("glm-flash");
        dup["confirm"] = json!(true);
        assert_eq!(post(&api, "/api/v1/deployments", dup).status, 409);

        for (field, value) in [
            ("model", "ghost-model"),
            ("provider", "ghost-provider"),
            ("protocol", "made-up-protocol"),
        ] {
            let mut bad = valid.clone();
            bad["confirm"] = json!(true);
            bad[field] = json!(value);
            let resp = post(&api, "/api/v1/deployments", bad);
            assert_eq!(resp.status, 400, "field {field}: {}", resp.body_string());
        }

        let mut create = valid;
        create["confirm"] = json!(true);
        create["protocol"] = json!("openai-chat-completions");
        create["endpoint_override"] = json!("https://override.test/v1");
        create["available"] = json!(false);
        create["limits"] = json!({"context_window": 8000, "max_output_tokens": 1000});
        create["capabilities"] = json!({"tools": "supported", "vision": "unsupported"});
        create["pricing"] =
            json!({"input_per_million": 0.5, "output_per_million": 1.5, "currency": "USD"});
        let resp = post(&api, "/api/v1/deployments", create);
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let v = body_json(&resp);
        assert_eq!(v["created"], "dep2");
        assert!(v["backup"].as_str().is_some());
        assert_eq!(v["summary"]["deployments"], 2);
        let reg = umr_config::load_registry(api.registry_path()).unwrap();
        let dep = reg.deployments.get("dep2").unwrap();
        assert_eq!(dep.protocol, Some(ProtocolId::openai_chat()));
        assert_eq!(dep.limits.context_window, Some(8000));
        assert_eq!(dep.limits.max_output_tokens, Some(1000));
        assert!(dep.capabilities.tools.is_supported());
        assert!(dep.capabilities.vision.is_unsupported());
        assert!(!dep.available);
        assert_eq!(
            dep.pricing.as_ref().unwrap().currency.as_deref(),
            Some("USD")
        );
        let list = body_json(&get(&api, "/api/v1/deployments"));
        assert!(list["deployments"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["id"] == "dep2"));

        assert_eq!(
            put(&api, "/api/v1/deployments/dep2", json!({"available": true})).status,
            400
        );
        let resp = put(
            &api,
            "/api/v1/deployments/dep2",
            json!({
                "confirm": true,
                "available": true,
                "model_id": "z-ai/glm-5.3-flash:max",
                "limits": {"context_window": 16000},
                "pricing": null,
                "protocol": null
            }),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let reg = umr_config::load_registry(api.registry_path()).unwrap();
        let dep = reg.deployments.get("dep2").unwrap();
        assert!(dep.available);
        assert_eq!(dep.model_id, "z-ai/glm-5.3-flash:max");
        assert_eq!(dep.limits.context_window, Some(16000));
        assert!(dep.pricing.is_none());
        assert!(dep.protocol.is_none());

        let resp = put(
            &api,
            "/api/v1/deployments/dep2",
            json!({"confirm": true, "model": "ghost"}),
        );
        assert_eq!(resp.status, 400);
        assert_eq!(
            put(&api, "/api/v1/deployments/ghost", json!({"confirm": true})).status,
            404
        );

        assert_eq!(
            delete(&api, "/api/v1/deployments/dep2", json!({})).status,
            400
        );
        let resp = delete(&api, "/api/v1/deployments/dep2", json!({"confirm": true}));
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        assert_eq!(body_json(&resp)["summary"]["deployments"], 1);
        assert_eq!(
            delete(&api, "/api/v1/deployments/dep2", json!({"confirm": true})).status,
            404
        );
    }

    #[test]
    fn profiles_crud_lifecycle_and_guards() {
        let (_dir, api) = setup("crud-profiles");
        assert_eq!(get(&api, "/api/v1/profiles/coding").status, 200);
        assert_eq!(get(&api, "/api/v1/profiles/ghost").status, 404);

        let resp = post(
            &api,
            "/api/v1/profiles",
            json!({"id": "p2", "name": "P2", "model": "glm-flash"}),
        );
        assert_eq!(resp.status, 400);
        assert_eq!(body_json(&resp)["error"]["type"], "confirmation_required");
        assert_eq!(
            post(
                &api,
                "/api/v1/profiles",
                json!({"confirm": true, "id": "coding", "name": "Dup", "model": "glm-flash"})
            )
            .status,
            409
        );
        let resp = post(
            &api,
            "/api/v1/profiles",
            json!({"confirm": true, "id": "pbad", "name": "Bad", "model": "ghost"}),
        );
        assert_eq!(resp.status, 400);

        let resp = post(
            &api,
            "/api/v1/profiles",
            json!({
                "confirm": true,
                "id": "p2",
                "name": "P2",
                "model": "glm-flash",
                "fallbacks": ["glm-flash"],
                "generation": {"temperature": 0.2},
                "description": "second"
            }),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let v = body_json(&resp);
        assert_eq!(v["created"], "p2");
        assert!(v["backup"].as_str().is_some());
        assert_eq!(v["summary"]["profiles"], 2);
        let reg = umr_config::load_registry(api.registry_path()).unwrap();
        let p2 = reg.profiles.get("p2").unwrap();
        assert_eq!(p2.deployment, "glm-flash");
        assert_eq!(p2.fallbacks, vec!["glm-flash".to_string()]);
        assert_eq!(p2.generation.temperature, Some(0.2));

        // model omitted: inferred from the current default profile's deployment.
        let resp = post(
            &api,
            "/api/v1/profiles",
            json!({"confirm": true, "id": "p3", "name": "P3"}),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let reg = umr_config::load_registry(api.registry_path()).unwrap();
        assert_eq!(reg.profiles.get("p3").unwrap().deployment, "glm-flash");

        assert_eq!(
            put(&api, "/api/v1/profiles/p2", json!({"name": "X"})).status,
            400
        );
        let resp = put(
            &api,
            "/api/v1/profiles/p2",
            json!({
                "confirm": true,
                "name": "P2b",
                "fallbacks": [],
                "description": null,
                "preference": "fast"
            }),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let reg = umr_config::load_registry(api.registry_path()).unwrap();
        let p2 = reg.profiles.get("p2").unwrap();
        assert_eq!(p2.name, "P2b");
        assert!(p2.fallbacks.is_empty());
        assert!(p2.description.is_none());
        assert_eq!(p2.preference, Some(GenerationPreference::Fast));
        let resp = put(
            &api,
            "/api/v1/profiles/p2",
            json!({"confirm": true, "fallbacks": ["ghost"]}),
        );
        assert_eq!(resp.status, 400);
        assert_eq!(
            put(&api, "/api/v1/profiles/ghost", json!({"confirm": true})).status,
            404
        );

        assert_eq!(
            delete(&api, "/api/v1/profiles/coding", json!({})).status,
            400
        );
        let resp = delete(&api, "/api/v1/profiles/coding", json!({"confirm": true}));
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let v = body_json(&resp);
        assert_eq!(v["deleted"], "coding");
        assert_eq!(v["default_profile_cleared"], true);
        assert!(v["summary"]["settings"]["default_profile"].is_null());
        let reg = umr_config::load_registry(api.registry_path()).unwrap();
        assert!(reg.settings.default_profile.is_none());
        assert_eq!(
            delete(&api, "/api/v1/profiles/coding", json!({"confirm": true})).status,
            404
        );
    }

    #[test]
    fn agents_crud_and_existing_routes() {
        let (_dir, api) = setup("crud-agents");
        let resp = get(&api, "/api/v1/agents");
        assert_eq!(resp.status, 200);
        let v = body_json(&resp);
        assert_eq!(v["agents"].as_array().unwrap().len(), 6);
        assert_eq!(v["registry_agents"], json!([]));

        let resp = post(
            &api,
            "/api/v1/agents",
            json!({"id": "opencode", "kind": "opencode"}),
        );
        assert_eq!(resp.status, 400);
        assert_eq!(body_json(&resp)["error"]["type"], "confirmation_required");

        let resp = post(
            &api,
            "/api/v1/agents",
            json!({"confirm": true, "id": "bogus-agent"}),
        );
        assert_eq!(resp.status, 400);

        let resp = post(
            &api,
            "/api/v1/agents",
            json!({"confirm": true, "id": "pi", "profile": "ghost"}),
        );
        assert_eq!(resp.status, 400);

        let resp = post(
            &api,
            "/api/v1/agents",
            json!({
                "confirm": true,
                "id": "opencode",
                "kind": "opencode",
                "enabled": true,
                "profile": "coding",
                "sync_mode": "native"
            }),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let v = body_json(&resp);
        assert_eq!(v["created"], "opencode");
        assert!(v["backup"].as_str().is_some());
        assert_eq!(v["summary"]["agents"], 1);
        let reg = umr_config::load_registry(api.registry_path()).unwrap();
        let agent = reg.agents.get("opencode").unwrap();
        assert!(agent.enabled);
        assert_eq!(agent.profile.as_deref(), Some("coding"));
        assert_eq!(agent.sync_mode, SyncMode::Native);

        let resp = post(
            &api,
            "/api/v1/agents",
            json!({"confirm": true, "id": "opencode", "kind": "opencode"}),
        );
        assert_eq!(resp.status, 409);

        let resp = get(&api, "/api/v1/agents");
        assert_eq!(resp.status, 200);
        let v = body_json(&resp);
        assert_eq!(v["agents"].as_array().unwrap().len(), 6);
        assert_eq!(v["registry_agents"][0]["id"], "opencode");
        assert_eq!(get(&api, "/api/v1/agents/opencode").status, 200);
        assert_eq!(get(&api, "/api/v1/agents/ghost").status, 404);
        // Existing inspect route is preserved (method guard matches route).
        assert_eq!(get(&api, "/api/v1/agents/opencode/inspect").status, 405);

        assert_eq!(
            put(&api, "/api/v1/agents/opencode", json!({"enabled": false})).status,
            400
        );
        let resp = put(
            &api,
            "/api/v1/agents/opencode",
            json!({
                "confirm": true,
                "enabled": false,
                "profile": null,
                "sync_mode": "gateway"
            }),
        );
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        let reg = umr_config::load_registry(api.registry_path()).unwrap();
        let agent = reg.agents.get("opencode").unwrap();
        assert!(!agent.enabled);
        assert!(agent.profile.is_none());
        assert_eq!(agent.sync_mode, SyncMode::Gateway);
        assert_eq!(
            put(
                &api,
                "/api/v1/agents/opencode",
                json!({"confirm": true, "profile": "ghost"})
            )
            .status,
            400
        );
        assert_eq!(
            put(&api, "/api/v1/agents/ghost", json!({"confirm": true})).status,
            404
        );

        assert_eq!(
            delete(&api, "/api/v1/agents/opencode", json!({})).status,
            400
        );
        let resp = delete(&api, "/api/v1/agents/opencode", json!({"confirm": true}));
        assert_eq!(resp.status, 200, "body: {}", resp.body_string());
        assert_eq!(body_json(&resp)["summary"]["agents"], 0);
        assert_eq!(
            delete(&api, "/api/v1/agents/opencode", json!({"confirm": true})).status,
            404
        );
    }

    // -- Error handling / HTTP contract --------------------------------------

    #[test]
    fn unknown_route_wrong_method_and_malformed_json() {
        let (_dir, api) = setup("errors");

        let resp = get(&api, "/api/v1/does-not-exist");
        assert_eq!(resp.status, 404);
        assert_eq!(body_json(&resp)["error"]["type"], "not_found_error");

        let resp = post(&api, "/api/v1/summary", json!({}));
        assert_eq!(resp.status, 405);
        assert_eq!(body_json(&resp)["error"]["type"], "method_not_allowed");

        let resp = get(&api, "/api/v1/import/plan");
        assert_eq!(resp.status, 405);

        let resp = post_raw(
            &api,
            "/api/v1/settings/validate",
            b"{not json",
            Some("application/json"),
        );
        assert_eq!(resp.status, 400);
        assert_eq!(body_json(&resp)["error"]["type"], "invalid_request_error");

        // POST without application/json is refused (CSRF hardening).
        let resp = post_raw(&api, "/api/v1/settings/validate", b"{}", Some("text/plain"));
        assert_eq!(resp.status, 415);
        assert_eq!(body_json(&resp)["error"]["type"], "unsupported_media_type");

        // No CORS headers are ever emitted.
        let resp = get(&api, "/api/v1/summary");
        for (k, _) in &resp.headers {
            assert!(!k.to_ascii_lowercase().starts_with("access-control-"));
        }
    }

    #[test]
    fn loopback_host_validation() {
        for ok in ["127.0.0.1", "localhost", "::1", "[::1]", "127.0.0.2"] {
            assert!(is_loopback_host(ok), "{ok} should be accepted");
        }
        for bad in [
            "0.0.0.0",
            "::",
            "192.168.1.10",
            "example.com",
            "",
            "0.0.0.0:80",
        ] {
            assert!(!is_loopback_host(bad), "{bad} should be rejected");
        }
        assert_eq!(bind_address("127.0.0.1", 8787), "127.0.0.1:8787");
        assert_eq!(bind_address("::1", 8787), "[::1]:8787");
        assert_eq!(display_url("127.0.0.1", 8787), "http://127.0.0.1:8787");
    }

    #[test]
    fn static_assets_served_with_content_types() {
        let (_dir, api) = setup("assets");
        let resp = get(&api, "/");
        assert_eq!(resp.status, 200);
        assert_eq!(
            resp.header("content-type"),
            Some("text/html; charset=utf-8")
        );
        let html = resp.body_string();
        assert!(html.contains("<html"));
        assert!(html.contains("/app.js"));

        let resp = get(&api, "/app.css");
        assert_eq!(resp.status, 200);
        assert_eq!(resp.header("content-type"), Some("text/css; charset=utf-8"));
        let resp = get(&api, "/app.js");
        assert_eq!(resp.status, 200);
        assert_eq!(
            resp.header("content-type"),
            Some("application/javascript; charset=utf-8")
        );
        let resp = get(&api, "/app.js");
        let js = resp.body_string();
        assert!(js.contains("/api/v1/"));
    }

    // -- Socket smoke test ----------------------------------------------------

    #[test]
    fn socket_smoke_test_serves_api_and_ui() {
        let (_dir, api) = setup("socket");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback ephemeral port");
        let addr = listener.local_addr().expect("local addr");
        let api = Arc::new(api);
        let server_api = Arc::clone(&api);
        std::thread::spawn(move || {
            let _ = serve(listener, server_api);
        });

        let raw = |request: &str| -> String {
            let mut stream = StdTcpStream::connect(addr).expect("connect");
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            use std::io::Write;
            stream.write_all(request.as_bytes()).unwrap();
            stream.flush().unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).unwrap();
            response
        };

        let resp = raw("GET /api/v1/summary HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "resp: {resp}");
        assert!(resp.contains("\"providers\":1"), "resp: {resp}");
        assert!(resp.contains("application/json"), "resp: {resp}");

        let resp = raw("GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
        assert!(resp.starts_with("HTTP/1.1 200 OK"), "resp: {resp}");
        assert!(resp.contains("text/html"), "resp: {resp}");

        // POST over the socket with confirm refusal.
        let body = "{}";
        let req = format!(
            "POST /api/v1/import/apply HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        let resp = raw(&req);
        assert!(
            resp.starts_with("HTTP/1.1 400"),
            "expected 400 confirmation error, got: {resp}"
        );
    }

    // -- Gateway control tests ------------------------------------------------

    fn gateway_status(api: &Api) -> Value {
        let resp = get(api, "/api/v1/gateway/status");
        assert_eq!(resp.status, 200);
        body_json(&resp)
    }

    #[test]
    fn gateway_status_starts_stopped() {
        let (_dir, api) = setup("gateway-status");
        let v = gateway_status(&api);
        assert_eq!(v["running"], false);
        assert!(v["url"].is_null());
        assert!(v["port"].is_null());
        assert!(v["note"].is_string());
    }

    /// Minimal loopback HTTP server answering every request with `body`, used
    /// to exercise external-gateway detection without binding port 8765.
    struct FakeExternalGateway {
        port: u16,
        stop: Arc<std::sync::atomic::AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl FakeExternalGateway {
        fn usage(requests: u64) -> Self {
            let body = json!({
                "requests": requests,
                "prompt_tokens": 10,
                "completion_tokens": 5,
                "total_tokens": 15,
                "estimated_cost": 0.0,
                "currency": "USD",
                "last_latency_ms": 0.0,
                "providers": {},
                "models": {},
            })
            .to_string();
            Self::start(body)
        }

        fn start(body: String) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake gateway");
            listener.set_nonblocking(true).expect("nonblocking");
            let port = listener.local_addr().expect("addr").port();
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let thread_stop = Arc::clone(&stop);
            let handle = std::thread::spawn(move || {
                use std::io::Write;
                while !thread_stop.load(std::sync::atomic::Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                            let mut buf = [0u8; 2048];
                            let _ = stream.read(&mut buf);
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            let _ = stream.flush();
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                port,
                stop,
                handle: Some(handle),
            }
        }
    }

    impl Drop for FakeExternalGateway {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    #[test]
    fn gateway_status_and_stats_detect_external_background_service() {
        let (_dir, base_api) = setup("external-status");
        let fake = FakeExternalGateway::usage(7);
        let api = base_api.with_external_gateway_probe(fake.port);

        let status = gateway_status(&api);
        assert_eq!(status["running"], true);
        assert_eq!(status["managed"], "external");
        assert_eq!(status["port"], fake.port);
        assert_eq!(status["url"], format!("http://127.0.0.1:{}", fake.port));

        let resp = get(&api, "/api/v1/stats");
        assert_eq!(resp.status, 200);
        let stats = body_json(&resp);
        assert_eq!(stats["gateway"]["running"], true);
        assert_eq!(stats["gateway"]["managed"], "external");
        assert_eq!(stats["gateway"]["usage"]["requests"], 7);
        assert_eq!(stats["gateway"]["usage"]["total_tokens"], 15);

        // A 200 JSON server that is not a UMR gateway is not misdetected.
        let other = FakeExternalGateway::start("{\"ok\":true}".to_string());
        let api_other = setup("external-not-umr")
            .1
            .with_external_gateway_probe(other.port);
        let status = gateway_status(&api_other);
        assert_eq!(status["running"], false);
        assert!(status.get("managed").is_none());
    }

    #[test]
    fn gateway_start_returns_already_running_for_external_service() {
        let (_dir, base_api) = setup("external-start");
        let fake = FakeExternalGateway::usage(1);
        let api = base_api.with_external_gateway_probe(fake.port);

        let resp = post(
            &api,
            "/api/v1/gateway/start",
            json!({ "port": fake.port, "confirm": true }),
        );
        assert_eq!(resp.status, 200, "{}", resp.body_string());
        let v = body_json(&resp);
        assert_eq!(v["running"], true);
        assert_eq!(v["already_running"], true);
        assert_eq!(v["managed"], "external");
        assert_eq!(v["port"], fake.port);
        assert_eq!(v["url"], format!("http://127.0.0.1:{}", fake.port));
        // No in-process gateway handle was created.
        assert_eq!(gateway_status(&api)["managed"], "external");

        // Stop refuses to kill an externally-managed gateway.
        let resp = post(&api, "/api/v1/gateway/stop", json!({ "confirm": true }));
        assert_eq!(resp.status, 409);
        let msg = body_json(&resp)["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(msg.contains("background service"), "{msg}");
        assert_eq!(gateway_status(&api)["running"], true);
    }

    #[test]
    fn arcadedb_status_and_memory_routes_validate_and_report_disabled() {
        let (_dir, api) = setup("memory-routes");
        let resp = get(&api, "/api/v1/arcadedb/status");
        assert_eq!(resp.status, 200);
        let v = body_json(&resp);
        assert_eq!(v["state"], "disabled");
        assert_eq!(v["database"], "umr_experience");

        // Import requires confirmation and an explicit path.
        let resp = post(
            &api,
            "/api/v1/memory/import",
            json!({"path": "/tmp/trajectories.jsonl"}),
        );
        assert_eq!(resp.status, 400);
        assert_eq!(body_json(&resp)["error"]["type"], "confirmation_required");
        let resp = post(&api, "/api/v1/memory/import", json!({"confirm": true}));
        assert_eq!(resp.status, 400);
        let msg = body_json(&resp)["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(msg.contains("path") || msg.contains("paths"), "{msg}");
        // Log-like inputs require confirm_unredacted before the disabled check.
        let resp = post(
            &api,
            "/api/v1/memory/import",
            json!({"path": "/tmp/.pi/agent/sessions/proj/s1.jsonl", "confirm": true}),
        );
        assert_eq!(resp.status, 400);
        let msg = body_json(&resp)["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(msg.contains("unredacted"), "{msg}");

        // Enabled=false yields 409 for valid import/query bodies.
        let resp = post(
            &api,
            "/api/v1/memory/import",
            json!({"path": "/tmp/trajectories.jsonl", "confirm": true}),
        );
        assert_eq!(resp.status, 409);
        assert_eq!(body_json(&resp)["error"]["type"], "arcadedb_disabled");

        let resp = post(&api, "/api/v1/memory/query", json!({}));
        assert_eq!(resp.status, 400);
        let resp = post(&api, "/api/v1/memory/query", json!({"query": "hello"}));
        assert_eq!(resp.status, 409);
        assert_eq!(body_json(&resp)["error"]["type"], "arcadedb_disabled");

        let resp = post(
            &api,
            "/api/v1/memory/query",
            json!({"query": "hi", "limit": 0}),
        );
        assert_eq!(resp.status, 400);

        let resp = post(&api, "/api/v1/memory/migrate", json!({}));
        assert_eq!(resp.status, 400);
        assert_eq!(body_json(&resp)["error"]["type"], "confirmation_required");
        let resp = post(&api, "/api/v1/memory/migrate", json!({"confirm": true}));
        assert_eq!(resp.status, 409);
        assert_eq!(body_json(&resp)["error"]["type"], "arcadedb_disabled");

        let resp = put(
            &api,
            "/api/v1/settings",
            json!({"confirm": true, "arcadedb": {"password": "literal"}}),
        );
        assert_eq!(resp.status, 400);
        let resp = put(
            &api,
            "/api/v1/settings",
            json!({"confirm": true, "arcadedb": {"enabled": true, "base_url": "http://192.168.1.2:2480"}}),
        );
        assert_eq!(resp.status, 400);
        let resp = put(
            &api,
            "/api/v1/settings",
            json!({
                "confirm": true,
                "arcadedb": {
                    "enabled": false,
                    "base_url": "http://127.0.0.1:2480",
                    "database": "umr_experience",
                    "username": "root",
                    "password_ref": "keychain:umr/arcadedb",
                    "timeouts": {"health_ms": 2000, "query_ms": 250, "batch_ms": 30000},
                    "max_connections": 4
                }
            }),
        );
        assert_eq!(resp.status, 200, "{}", resp.body_string());
        let settings = body_json(&get(&api, "/api/v1/settings"));
        assert_eq!(
            settings["settings"]["arcadedb"]["database"],
            "umr_experience"
        );
        assert_eq!(
            settings["settings"]["arcadedb"]["password_ref"],
            "keychain:umr/arcadedb"
        );
    }

    #[test]
    fn gateway_start_requires_confirm() {
        let (_dir, api) = setup("gateway-start-noconfirm");
        let resp = post(&api, "/api/v1/gateway/start", json!({ "port": 0 }));
        assert_eq!(resp.status, 400);
        assert_eq!(body_json(&resp)["error"]["type"], "confirmation_required");
        assert_eq!(gateway_status(&api)["running"], false);

        let resp = post(
            &api,
            "/api/v1/gateway/start",
            json!({ "port": 0, "confirm": false }),
        );
        assert_eq!(resp.status, 400);
        assert_eq!(gateway_status(&api)["running"], false);
    }

    #[test]
    fn gateway_start_serves_models_and_status_reports_running() {
        use std::io::Write;

        let (_dir, api) = setup("gateway-start");
        let resp = post(
            &api,
            "/api/v1/gateway/start",
            json!({ "confirm": true, "port": 0 }),
        );
        assert_eq!(resp.status, 200);
        let started = body_json(&resp);
        assert_eq!(started["running"], true);
        let url = started["url"].as_str().expect("url string").to_string();
        let port = started["port"].as_u64().expect("port number") as u16;
        assert!(url.starts_with("http://127.0.0.1:"), "url: {url}");
        assert!(url.ends_with(&port.to_string()), "url: {url}");

        // Connect directly to the started gateway and fetch /v1/models.
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
        let mut stream =
            StdTcpStream::connect_timeout(&addr, Duration::from_secs(3)).expect("connect gateway");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .write_all(b"GET /v1/models HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .unwrap();
        stream.flush().unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        assert!(
            response.starts_with("HTTP/1.1 200"),
            "gateway response: {response}"
        );
        let body_start = response.find("\r\n\r\n").expect("headers end") + 4;
        let body: Value = serde_json::from_str(&response[body_start..]).expect("JSON body");
        assert_eq!(body["object"], "list");
        assert!(body["data"].is_array());

        // Status now reports the same running gateway.
        let status = gateway_status(&api);
        assert_eq!(status["running"], true);
        assert_eq!(status["url"], url);
        assert_eq!(status["port"], port);

        // Idempotent start returns the existing gateway without rebinding.
        let resp = post(
            &api,
            "/api/v1/gateway/start",
            json!({ "confirm": true, "port": 0 }),
        );
        assert_eq!(resp.status, 200);
        let again = body_json(&resp);
        assert_eq!(again["running"], true);
        assert_eq!(again["url"], url);
        assert_eq!(again["port"], port);
        assert_eq!(again["already_running"], true);

        // Clean up before the fixture is dropped.
        let resp = post(&api, "/api/v1/gateway/stop", json!({ "confirm": true }));
        assert_eq!(resp.status, 200);
        assert_eq!(body_json(&resp)["running"], false);
    }

    #[test]
    fn gateway_stop_requires_confirm_and_is_idempotent() {
        let (_dir, api) = setup("gateway-stop");
        let resp = post(
            &api,
            "/api/v1/gateway/start",
            json!({ "confirm": true, "port": 0 }),
        );
        assert_eq!(resp.status, 200);
        let url = body_json(&resp)["url"].as_str().unwrap().to_string();

        // Missing confirmation must not stop the gateway.
        let resp = post(&api, "/api/v1/gateway/stop", json!({}));
        assert_eq!(resp.status, 400);
        assert_eq!(body_json(&resp)["error"]["type"], "confirmation_required");
        let status = gateway_status(&api);
        assert_eq!(status["running"], true);
        assert_eq!(status["url"], url);

        let resp = post(&api, "/api/v1/gateway/stop", json!({ "confirm": true }));
        assert_eq!(resp.status, 200);
        assert_eq!(body_json(&resp)["running"], false);
        assert_eq!(gateway_status(&api)["running"], false);

        // A second stop is safe and still reports stopped.
        let resp = post(&api, "/api/v1/gateway/stop", json!({ "confirm": true }));
        assert_eq!(resp.status, 200);
        assert_eq!(body_json(&resp)["running"], false);
    }

    #[test]
    fn gateway_start_reports_port_in_use_conflict() {
        let (_dir, api) = setup("gateway-port-in-use");
        let occupied = TcpListener::bind("127.0.0.1:0").expect("bind occupied port");
        let port = occupied.local_addr().unwrap().port();
        let resp = post(
            &api,
            "/api/v1/gateway/start",
            json!({ "confirm": true, "port": port }),
        );
        assert_eq!(resp.status, 409);
        let v = body_json(&resp);
        assert!(v["error"]["message"]
            .as_str()
            .unwrap()
            .contains(&format!("port {port} is already in use")));
        assert_eq!(gateway_status(&api)["running"], false);
        drop(occupied);
    }

    #[test]
    fn gateway_routes_enforce_methods_and_loopback_ui_is_served() {
        let (_dir, api) = setup("gateway-methods");
        let resp = api.handle(&HttpRequest {
            method: "POST".to_string(),
            path: "/api/v1/gateway/status".to_string(),
            headers: Vec::new(),
            body: Vec::new(),
        });
        assert_eq!(resp.status, 405);
        let resp = api.handle(&HttpRequest {
            method: "GET".to_string(),
            path: "/api/v1/gateway/start".to_string(),
            headers: Vec::new(),
            body: Vec::new(),
        });
        assert_eq!(resp.status, 405);
        let js = get(&api, "/js/gateway.js").body_string();
        assert!(js.contains("/api/v1/gateway/status"));
        assert!(js.contains("/api/v1/gateway/start"));
        assert!(js.contains("/api/v1/gateway/stop"));
    }

    // -- Stats / telemetry tests -------------------------------------------

    #[test]
    fn stats_with_gateway_stopped_reports_registry_counts_and_null_usage() {
        let (_dir, api) = setup("stats-stopped");
        let resp = get(&api, "/api/v1/stats");
        assert_eq!(resp.status, 200);
        let v = body_json(&resp);
        // Registry counts match the sample fixture.
        assert_eq!(v["registry"]["providers"], 1);
        assert_eq!(v["registry"]["models"], 1);
        assert_eq!(v["registry"]["deployments"], 1);
        assert_eq!(v["registry"]["profiles"], 1);
        assert_eq!(v["registry"]["agents"], 0);
        assert_eq!(v["registry"]["default_profile"], "coding");
        // Gateway is stopped: no usage aggregate.
        assert_eq!(v["gateway"]["running"], false);
        assert!(v["gateway"]["url"].is_null());
        assert!(v["gateway"]["port"].is_null());
        assert!(v["gateway"]["usage"].is_null());
        // Activity present with numeric counts and an array of recent runs.
        assert!(v["activity"]["sync_history"].is_array());
        assert!(v["activity"]["counts"]["total"].is_number());
        assert!(v["activity"]["counts"]["by_kind"].is_object());
        // Server metadata.
        assert_eq!(v["server"]["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(v["server"]["os"], std::env::consts::OS);
        assert!(v["server"]["registry_path"].is_string());
    }

    #[test]
    fn stats_reports_running_gateway_usage_and_returns_to_null_after_stop() {
        let (_dir, api) = setup("stats-running");
        let resp = post(
            &api,
            "/api/v1/gateway/start",
            json!({ "confirm": true, "port": 0 }),
        );
        assert_eq!(resp.status, 200);

        let resp = get(&api, "/api/v1/stats");
        assert_eq!(resp.status, 200);
        let v = body_json(&resp);
        assert_eq!(v["gateway"]["running"], true);
        assert!(v["gateway"]["url"]
            .as_str()
            .unwrap()
            .starts_with("http://127.0.0.1:"));
        assert!(v["gateway"]["port"].is_number());
        let usage = &v["gateway"]["usage"];
        assert!(usage.is_object());
        assert_eq!(usage["requests"], 0);
        assert_eq!(usage["prompt_tokens"], 0);
        assert_eq!(usage["completion_tokens"], 0);
        assert_eq!(usage["total_tokens"], 0);
        assert_eq!(usage["estimated_cost"], 0.0);
        assert_eq!(usage["last_latency_ms"], 0.0);
        assert!(usage["providers"].is_object());
        assert!(usage["models"].is_object());

        let resp = post(&api, "/api/v1/gateway/stop", json!({ "confirm": true }));
        assert_eq!(resp.status, 200);
        let v = body_json(&get(&api, "/api/v1/stats"));
        assert_eq!(v["gateway"]["running"], false);
        assert!(v["gateway"]["usage"].is_null());
    }

    #[test]
    fn stats_and_discovery_routes_enforce_methods() {
        let (_dir, api) = setup("stats-methods");
        let resp = api.handle(&HttpRequest {
            method: "POST".to_string(),
            path: "/api/v1/stats".to_string(),
            headers: Vec::new(),
            body: Vec::new(),
        });
        assert_eq!(resp.status, 405);
        let resp = api.handle(&HttpRequest {
            method: "POST".to_string(),
            path: "/api/v1/discovery/local".to_string(),
            headers: Vec::new(),
            body: Vec::new(),
        });
        assert_eq!(resp.status, 405);
        let resp = api.handle(&HttpRequest {
            method: "GET".to_string(),
            path: "/api/v1/discovery/local/apply".to_string(),
            headers: Vec::new(),
            body: Vec::new(),
        });
        assert_eq!(resp.status, 405);
    }

    // -- Local discovery tests ---------------------------------------------

    /// Deterministic fake probe transport (no network).
    struct FakeProbe {
        outcomes: Vec<(String, Result<LocalServerStatus, String>)>,
    }

    impl LocalProbe for FakeProbe {
        fn probe(&self, url: &str) -> Result<LocalServerStatus, String> {
            self.outcomes
                .iter()
                .find(|(u, _)| u == url)
                .map(|(_, result)| result.clone())
                .unwrap_or_else(|| Err("unreachable".to_string()))
        }
    }

    fn fake_status(url: &str, model_ids: &[&str]) -> LocalServerStatus {
        let models: Vec<umr_providers::LocalModel> = model_ids
            .iter()
            .map(|id| umr_providers::LocalModel {
                id: (*id).to_string(),
                owned_by: Some("local".to_string()),
                quantization: None,
            })
            .collect();
        let stats = ServerStats {
            model_count: models.len(),
            loaded_models: model_ids.iter().map(|s| (*s).to_string()).collect(),
            busy_tokens: Some(7),
            memory_used: Some(1024),
            memory_total: Some(4096),
            cpu_info: Some("Apple M2".to_string()),
            load_duration_ms: Some(12.5),
            ..ServerStats::default()
        };
        LocalServerStatus {
            url: url.to_string(),
            models,
            stats: Some(stats),
            model_count: model_ids.len(),
        }
    }

    #[test]
    fn discovery_local_classifies_reachable_and_unreachable_with_drift() {
        let (_dir, api) = setup("discovery-fake");
        let ok_url = "http://127.0.0.1:8000";
        let dead_url = "http://127.0.0.1:8080";
        let probe = FakeProbe {
            outcomes: vec![(
                ok_url.to_string(),
                Ok(fake_status(ok_url, &["model-a", "model-b"])),
            )],
        };
        let query = format!("urls={ok_url},{dead_url}");
        let v = api
            .get_discovery_local_with_prober(&query, &probe)
            .expect("discovery should succeed even with an unreachable URL");
        let servers = v["servers"].as_array().expect("servers array");
        assert_eq!(servers.len(), 2);

        // Reachable server: models, telemetry, and drift against sample registry.
        let reachable = &servers[0];
        assert_eq!(reachable["url"], ok_url);
        assert_eq!(reachable["reachable"], true);
        assert_eq!(reachable["models"].as_array().unwrap().len(), 2);
        assert_eq!(reachable["models"][0]["id"], "model-a");
        assert_eq!(reachable["models"][0]["owned_by"], "local");
        assert!(reachable["models"][0]["quantization"].is_null());
        assert_eq!(reachable["stats"]["model_count"], 2);
        assert_eq!(reachable["stats"]["busy_tokens"], 7);
        assert_eq!(reachable["stats"]["cpu"], "Apple M2");
        assert_eq!(reachable["stats"]["memory_used"], 1024);
        assert_eq!(reachable["stats"]["load_duration_ms"], 12.5);
        assert_eq!(reachable["drift"]["added"], json!(["model-a", "model-b"]));
        assert_eq!(reachable["drift"]["updated"], json!([]));
        assert_eq!(reachable["drift"]["removed"], json!([]));
        assert_eq!(reachable["drift"]["in_sync"], false);

        // Unreachable server: null fields, never an error for the whole call.
        let dead = &servers[1];
        assert_eq!(dead["url"], dead_url);
        assert_eq!(dead["reachable"], false);
        assert_eq!(dead["models"], json!([]));
        assert!(dead["stats"].is_null());
        assert!(dead["drift"].is_null());
    }

    #[test]
    fn discovery_local_rejects_non_loopback_urls() {
        let (_dir, api) = setup("discovery-nonloopback");
        let resp = get(&api, "/api/v1/discovery/local?urls=http://example.com:8000");
        assert_eq!(resp.status, 400);
        assert_eq!(body_json(&resp)["error"]["type"], "invalid_request_error");
    }

    #[test]
    fn discovery_local_unreachable_url_returns_fast_with_null_fields() {
        let (_dir, api) = setup("discovery-unreachable");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let url = format!("http://127.0.0.1:{port}");
        let started = std::time::Instant::now();
        let resp = get(&api, &format!("/api/v1/discovery/local?urls={url}"));
        let elapsed = started.elapsed();
        assert_eq!(resp.status, 200);
        assert!(
            elapsed < Duration::from_secs(5),
            "unreachable probe took {elapsed:?}"
        );
        let v = body_json(&resp);
        let servers = v["servers"].as_array().unwrap();
        assert_eq!(servers.len(), 1);
        assert_eq!(servers[0]["url"], url);
        assert_eq!(servers[0]["reachable"], false);
        assert_eq!(servers[0]["models"], json!([]));
        assert!(servers[0]["stats"].is_null());
        assert!(servers[0]["drift"].is_null());
    }

    #[test]
    fn discovery_apply_requires_confirm_and_writes_nothing() {
        let dir = TempDir::new("discovery-noconfirm");
        let reg_path = dir.path.join("registry.jsonc");
        let api = Api::with_home(&reg_path, &dir.path);
        let resp = post(&api, "/api/v1/discovery/local/apply", json!({}));
        assert_eq!(resp.status, 400);
        assert_eq!(body_json(&resp)["error"]["type"], "confirmation_required");
        assert!(!reg_path.exists(), "nothing may be written without confirm");
    }

    #[test]
    fn discovery_apply_fake_server_adds_provider_deployment_and_backup() {
        let dir = TempDir::new("discovery-apply-fake");
        let reg_path = dir.path.join("registry.jsonc");
        // Seed an existing (empty) registry so backup-before-write is exercised.
        umr_config::save_registry(&reg_path, &Registry::new(), "  ").expect("save empty registry");
        let api = Api::with_home(&reg_path, &dir.path);
        let url = "http://127.0.0.1:8000";
        let probe = FakeProbe {
            outcomes: vec![(
                url.to_string(),
                Ok(fake_status(url, &["model-a", "model-b"])),
            )],
        };
        let body = json!({ "confirm": true, "urls": [url] });
        let req = HttpRequest {
            method: "POST".to_string(),
            path: "/api/v1/discovery/local/apply".to_string(),
            headers: vec![
                ("content-type".to_string(), "application/json".to_string()),
                (
                    "content-length".to_string(),
                    body.to_string().len().to_string(),
                ),
            ],
            body: body.to_string().into_bytes(),
        };
        let res = api
            .apply_discovery_local_with_prober(&req, &probe)
            .expect("apply should succeed");
        assert_eq!(res["applied"], true);
        assert_eq!(res["added_providers"], json!([url]));
        assert_eq!(res["updated_providers"], json!([]));
        assert_eq!(res["removed"], json!([]));
        assert!(res["backup"].as_str().is_some(), "backup should be created");
        assert!(res["summary"]["removed_models_not_applied"].is_array());
        assert!(res["note"].as_str().unwrap().contains("umr local apply"));

        // Registry on disk now has the provider and two deployments.
        let saved = umr_config::load_registry(&reg_path).expect("load saved registry");
        assert!(saved.providers.contains_key(url));
        assert_eq!(saved.deployments.len(), 2);
        for dep in saved.deployments.values() {
            assert_eq!(dep.provider, url);
        }

        // Re-applying is a no-op and does not create another backup.
        let res2 = api
            .apply_discovery_local_with_prober(&req, &probe)
            .expect("idempotent apply should succeed");
        assert_eq!(res2["applied"], false);
        assert!(res2["backup"].is_null());
        assert_eq!(res2["added_providers"], json!([]));
    }

    trait BodyString {
        fn body_string(&self) -> String;
    }

    impl BodyString for HttpResponse {
        fn body_string(&self) -> String {
            String::from_utf8_lossy(&self.body).into_owned()
        }
    }
}

#[cfg(test)]
mod usage_api_tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static USAGE_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct UsageTempDir {
        path: PathBuf,
    }

    impl UsageTempDir {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default();
            let n = USAGE_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "umr-api-usage-{label}-{}-{nanos}-{n}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for UsageTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn usage_api(label: &str) -> (UsageTempDir, Api) {
        let dir = UsageTempDir::new(label);
        let reg_path = dir.path.join("registry.jsonc");
        let reg = Registry::new();
        umr_config::save_registry(&reg_path, &reg, "  ").expect("save fixture registry");
        let api = Api::with_home(&reg_path, &dir.path);
        (dir, api)
    }

    fn get_req(api: &Api, path: &str) -> HttpResponse {
        api.handle(&HttpRequest {
            method: "GET".to_string(),
            path: path.to_string(),
            headers: Vec::new(),
            body: Vec::new(),
        })
    }

    fn post_json(api: &Api, path: &str, body: Value) -> HttpResponse {
        post_raw_bytes(
            api,
            path,
            body.to_string().as_bytes(),
            Some("application/json"),
        )
    }

    fn post_raw_bytes(
        api: &Api,
        path: &str,
        body: &[u8],
        content_type: Option<&str>,
    ) -> HttpResponse {
        let mut headers = vec![("content-length".to_string(), body.len().to_string())];
        if let Some(ct) = content_type {
            headers.push(("content-type".to_string(), ct.to_string()));
        }
        api.handle(&HttpRequest {
            method: "POST".to_string(),
            path: path.to_string(),
            headers,
            body: body.to_vec(),
        })
    }

    fn put_json(api: &Api, path: &str, body: Value) -> HttpResponse {
        let bytes = body.to_string().into_bytes();
        let headers = vec![
            ("content-length".to_string(), bytes.len().to_string()),
            ("content-type".to_string(), "application/json".to_string()),
        ];
        api.handle(&HttpRequest {
            method: "PUT".to_string(),
            path: path.to_string(),
            headers,
            body: bytes,
        })
    }

    fn json_body(resp: &HttpResponse) -> Value {
        serde_json::from_slice(&resp.body).expect("response body is JSON")
    }

    fn body_text(resp: &HttpResponse) -> String {
        String::from_utf8_lossy(&resp.body).into_owned()
    }

    fn sample_event(id: &str, occurred_at: &str) -> Value {
        serde_json::json!({
            "id": id,
            "adapter_id": "pi",
            "adapter_schema_version": "pi-session-jsonl-v3",
            "source": "agent",
            "occurred_at": occurred_at,
            "session_id": "sess-1",
            "model_id": "glm-5",
            "input_tokens": 100,
            "output_tokens": 50,
            "request_count": 1,
            "completeness": "complete"
        })
    }

    #[test]
    fn post_events_requires_confirm_and_is_idempotent() {
        let (_dir, api) = usage_api("ingest");
        let ev = sample_event("entry-1", "2026-12-20T10:50:00Z");

        let resp = post_json(&api, "/api/v1/usage/events", ev.clone());
        assert_eq!(resp.status, 400);
        assert_eq!(json_body(&resp)["error"]["type"], "confirmation_required");

        let mut with_confirm = ev.clone();
        with_confirm["confirm"] = json!(true);
        let resp = post_json(&api, "/api/v1/usage/events", with_confirm);
        assert_eq!(resp.status, 200, "body: {}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["inserted"], 1);
        assert_eq!(v["duplicates"], 0);
        assert_eq!(v["updated"], 0);
        assert_eq!(v["recorded"], true);

        // Re-ingest same event -> duplicate, one row.
        let mut dup = ev;
        dup["confirm"] = json!(true);
        let resp = post_json(&api, "/api/v1/usage/events", dup);
        assert_eq!(resp.status, 200);
        assert_eq!(json_body(&resp)["duplicates"], 1);
        assert_eq!(json_body(&resp)["inserted"], 0);

        let resp = get_req(&api, "/api/v1/usage/events?day=2026-12-20");
        assert_eq!(resp.status, 200);
        let v = json_body(&resp);
        assert_eq!(v["count"], 1);
        assert_eq!(v["events"][0]["adapter_id"], "pi");
        assert_eq!(v["events"][0]["input_tokens"], 100);
        assert!(v["events"][0]["reasoning_tokens"].is_null());
        assert!(v["events"][0]["currency"].is_null());
        assert_eq!(v["events"][0]["idempotency_key"], "pi:sess-1:entry-1");

        // Day bucket uses occurred_at: other day empty.
        let resp = get_req(&api, "/api/v1/usage/events?day=2026-12-21");
        assert_eq!(json_body(&resp)["count"], 0);
    }

    #[test]
    fn post_events_batch_and_filters() {
        let (_dir, api) = usage_api("batch");
        let resp = post_json(
            &api,
            "/api/v1/usage/events",
            json!({
                "confirm": true,
                "events": [
                    sample_event("a", "2026-12-19T10:00:00Z"),
                    sample_event("b", "2026-12-20T10:00:00Z")
                ]
            }),
        );
        assert_eq!(resp.status, 200, "body: {}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["inserted"], 2);

        let resp = get_req(&api, "/api/v1/usage/events?limit=1");
        assert_eq!(resp.status, 200);
        let v = json_body(&resp);
        assert_eq!(v["count"], 1);
        // Oldest first (a has occurred_at 2026-12-19).
        assert_eq!(v["events"][0]["id"], "a");
        let resp = get_req(&api, "/api/v1/usage/events?provider_id=nope");
        assert_eq!(json_body(&resp)["count"], 0);
        let resp = get_req(&api, "/api/v1/usage/events?from=bad");
        assert_eq!(resp.status, 400);
        let resp = get_req(&api, "/api/v1/usage/events?billing_source=nope");
        assert_eq!(resp.status, 400);
    }

    #[test]
    fn malformed_events_and_oversized_batch_rejected_without_partial_writes() {
        let (_dir, api) = usage_api("malformed");

        // Bad JSON.
        let resp = post_raw_bytes(
            &api,
            "/api/v1/usage/events",
            b"{not json",
            Some("application/json"),
        );
        assert_eq!(resp.status, 400);
        assert!(json_body(&resp)["error"]["message"].is_string());

        // Bad timestamp in batch with a valid event -> whole batch 400, no writes.
        let resp = post_json(
            &api,
            "/api/v1/usage/events",
            json!({
                "confirm": true,
                "events": [
                    sample_event("good", "2026-12-20T10:00:00Z"),
                    {
                        "adapter_id": "pi",
                        "occurred_at": "not-a-timestamp"
                    }
                ]
            }),
        );
        assert_eq!(resp.status, 400);
        assert!(body_text(&resp).contains("error"));
        let resp = get_req(&api, "/api/v1/usage/events");
        assert_eq!(json_body(&resp)["count"], 0);

        // Batch cap.
        let events: Vec<Value> = (0..1001)
            .map(|i| sample_event(&format!("e{i}"), "2026-12-20T10:00:00Z"))
            .collect();
        let resp = post_json(
            &api,
            "/api/v1/usage/events",
            json!({"confirm": true, "events": events}),
        );
        assert_eq!(resp.status, 400);
        assert!(json_body(&resp)["error"]["message"]
            .as_str()
            .unwrap()
            .contains("maximum"));
        let resp = get_req(&api, "/api/v1/usage/events");
        assert_eq!(json_body(&resp)["count"], 0);
    }

    #[test]
    fn settings_usage_defaults_and_put_requires_confirm_and_backs_up() {
        let (_dir, api) = usage_api("settings");
        let v = json_body(&get_req(&api, "/api/v1/settings"));
        assert_eq!(v["settings"]["usage"]["retention_days"], Value::Null);
        assert_eq!(v["settings"]["usage"]["snapshot_retention_days"], 365);
        assert_eq!(v["settings"]["usage"]["keep_raw_metadata"], true);
        assert_eq!(v["settings"]["usage"]["import_agent_sessions"], false);
        assert_eq!(
            v["settings"]["usage"]["capture_provider_cost_metadata"],
            true
        );

        let resp = put_json(
            &api,
            "/api/v1/settings",
            json!({
                "usage": {
                    "retention_days": 30,
                    "snapshot_retention_days": null,
                    "keep_raw_metadata": false,
                    "import_agent_sessions": true,
                    "capture_provider_cost_metadata": false
                }
            }),
        );
        assert_eq!(resp.status, 400, "confirm required");

        let resp = put_json(
            &api,
            "/api/v1/settings",
            json!({
                "confirm": true,
                "usage": {
                    "retention_days": 30,
                    "snapshot_retention_days": null,
                    "keep_raw_metadata": false,
                    "import_agent_sessions": true,
                    "capture_provider_cost_metadata": false
                }
            }),
        );
        assert_eq!(resp.status, 200, "body: {}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["updated"], true);
        assert!(v["backup"].as_str().is_some());
        assert_eq!(v["settings"]["usage"]["retention_days"], 30);
        assert!(v["settings"]["usage"]["snapshot_retention_days"].is_null());
        assert_eq!(v["settings"]["usage"]["keep_raw_metadata"], false);
        assert_eq!(v["settings"]["usage"]["import_agent_sessions"], true);
        assert_eq!(
            v["settings"]["usage"]["capture_provider_cost_metadata"],
            false
        );

        let reg = umr_config::load_registry(api.registry_path()).unwrap();
        assert_eq!(reg.settings.usage.retention_days, Some(30));
        assert_eq!(reg.settings.usage.snapshot_retention_days, None);
        assert!(!reg.settings.usage.keep_raw_metadata);
        assert!(reg.settings.usage.import_agent_sessions);
        assert!(!reg.settings.usage.capture_provider_cost_metadata);

        // Invalid usage fields rejected without modifying the registry file.
        let before = fs::read_to_string(api.registry_path()).unwrap();
        for bad in [
            json!({"confirm": true, "usage": {"retention_days": "30"}}),
            json!({"confirm": true, "usage": {"retention_days": 0}}),
            json!({"confirm": true, "usage": {"keep_raw_metadata": "yes"}}),
            json!({"confirm": true, "usage": {"unknown": true}}),
            json!({"confirm": true, "usage": "nope"}),
        ] {
            let resp = put_json(&api, "/api/v1/settings", bad.clone());
            assert_eq!(resp.status, 400, "body: {bad}");
            assert_eq!(fs::read_to_string(api.registry_path()).unwrap(), before);
        }
    }

    #[test]
    fn record_usage_history_master_switch_blocks_new_rows_but_existing_readable() {
        let (_dir, api) = usage_api("master-switch");
        let mut ev1 = sample_event("first", "2026-12-20T10:00:00Z");
        ev1["confirm"] = json!(true);
        let resp = post_json(&api, "/api/v1/usage/events", ev1);
        assert_eq!(resp.status, 200);
        assert_eq!(json_body(&resp)["inserted"], 1);

        let resp = put_json(
            &api,
            "/api/v1/settings",
            json!({"confirm": true, "record_usage_history": false}),
        );
        assert_eq!(resp.status, 200);

        let mut ev2 = sample_event("second", "2026-12-20T11:00:00Z");
        ev2["confirm"] = json!(true);
        let resp = post_json(&api, "/api/v1/usage/events", ev2);
        assert_eq!(resp.status, 200);
        let v = json_body(&resp);
        assert_eq!(v["recorded"], false);
        assert_eq!(v["inserted"], 0);

        let resp = get_req(&api, "/api/v1/usage/events");
        let v = json_body(&resp);
        assert_eq!(v["count"], 1);
        assert_eq!(v["events"][0]["id"], "first");
    }

    #[test]
    fn get_integrations_returns_compatibility_registry_json() {
        let (_dir, api) = usage_api("integrations");
        let resp = get_req(&api, "/api/v1/usage/integrations");
        assert_eq!(resp.status, 200);
        let v = json_body(&resp);
        let list = v["integrations"].as_array().expect("integrations array");
        assert!(list.len() >= 6);
        assert_eq!(v["count"], list.len());
        for rec in list {
            assert!(rec["agent_id"].is_string());
            assert!(!rec["integration_methods"].as_array().unwrap().is_empty());
            assert!(!rec["operating_systems"].as_array().unwrap().is_empty());
            assert!(!rec["supported_versions"].as_array().unwrap().is_empty());
            assert!(!rec["telemetry_fields"].as_array().unwrap().is_empty());
            assert!(rec["integration_status"].is_string());
            assert!(!rec["docs_links"].as_array().unwrap().is_empty());
            // Ecosystem research rows are honestly unverified (`null`);
            // adapter-backed rows carry a verification date string.
            assert!(rec["last_verified"].is_string() || rec["last_verified"].is_null());
        }
    }

    #[test]
    fn canary_secret_and_prompt_not_stored_or_returned() {
        let (dir, api) = usage_api("canary");
        let response = post_json(
            &api,
            "/api/v1/usage/events",
            json!({
                "confirm": true,
                "events": [{
                    "adapter_id": "pi",
                    "source": "agent",
                    "occurred_at": "2026-12-20T10:00:00Z",
                    "input_tokens": 42,
                    "usage_metadata_json": {
                        "input_tokens": 42,
                        "prompt": "PROMPT_CANARY_A1",
                        "messages": [{"role": "user", "content": "PROMPT_CANARY_A1"}]
                    },
                    "raw_source_json": {
                        "api_key": "sk-SECRET_CANARY_B2",
                        "content": "PROMPT_CANARY_A1"
                    }
                }]
            }),
        );
        assert_eq!(response.status, 200, "body: {}", body_text(&response));
        assert!(!body_text(&response).contains("CANARY"));

        let resp = get_req(&api, "/api/v1/usage/events");
        let body = body_text(&resp);
        assert!(!body.contains("CANARY"));
        assert!(body.contains("\"input_tokens\": 42") || body.contains("\"input_tokens\":42"));

        // Scan the operational DB file bytes for canaries.
        let db_bytes = fs::read(api.operations_db_path()).expect("read operational db");
        let haystack = String::from_utf8_lossy(&db_bytes);
        assert!(!haystack.contains("PROMPT_CANARY_A1"));
        assert!(!haystack.contains("SECRET_CANARY_B2"));
        let _ = dir;
    }

    #[test]
    fn operational_db_is_created_per_home_and_persists_between_api_instances() {
        let dir = UsageTempDir::new("persist");
        let reg_path = dir.path.join("registry.jsonc");
        umr_config::save_registry(&reg_path, &Registry::new(), "  ").unwrap();
        {
            let api = Api::with_home(&reg_path, &dir.path);
            assert!(api.operations_db_path().exists());
            assert!(api.operations_db_path().starts_with(&dir.path));
            let mut ev = sample_event("persisted", "2026-12-20T10:00:00Z");
            ev["confirm"] = json!(true);
            assert_eq!(post_json(&api, "/api/v1/usage/events", ev).status, 200);
        }
        let api = Api::with_home(&reg_path, &dir.path);
        let v = json_body(&get_req(&api, "/api/v1/usage/events"));
        assert_eq!(v["count"], 1);
        assert_eq!(v["events"][0]["id"], "persisted");
    }
}
