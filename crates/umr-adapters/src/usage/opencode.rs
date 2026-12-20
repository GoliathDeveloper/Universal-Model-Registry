//! OpenCode session export / SQLite usage importer (Inc-4, tickets USAGE-4.1/4.2).
//!
//! Pure parser [`parse_text`] over OpenCode `session export --sanitize` JSON and
//! over the JSON row shape derived from the local SQLite tables
//! (`session` + `message.data`), plus a read-only SQLite importer
//! ([`parse_sqlite`], using `rusqlite` `SQLITE_OPEN_READ_ONLY`) and thin
//! filesystem wrappers ([`import_from_path`] / [`import_in`] / [`detect_in`]).
//!
//! ## What is read (structural only)
//!
//! OpenCode stores sessions under `~/.local/share/opencode/opencode.db`
//! (`session` table: `id, project_id, workspace_id, parent_id, directory, path,
//! version, cost, tokens_input/output/reasoning/cache_read/cache_write, agent,
//! model(json), time_created/updated`; `message` table: `id, session_id,
//! time_created, time_updated, data` where `data` is a JSON object for
//! assistant messages carrying `agent, cost, tokens{total,input,output,
//! reasoning,cache{write,read}}, modelID, providerID, path{cwd,root},
//! time{created,completed}, finish`). `opencode session export` emits an
//! `{info, messages[]}` JSON document with `info.{id,parentID,projectID,agent,
//! model{id,providerID},cost,tokens,outcome,time,location.directory}` and
//! assistant messages carrying `model, agent, cost, tokens, time.{created,
//! firstToken,streamed,completed}, finish`.
//!
//! Only structural fields enter events. Prompt/response text, message
//! `content`/`parts` (including the separate `part` table, which is never
//! queried), `text`, `title`/`summary` strings and credentials (`auth.json`) are
//! never deserialized into events or diagnostics. Blob columns read during
//! SQLite queries are discarded, never decoded.
//!
//! ## Mapping rules
//!
//! * **Identity**: `adapter_id = "opencode"`, `agent_id = "opencode"`,
//!   `agent_vendor = "open-source"`, `agent_application = "OpenCode"`,
//!   `agent_version` = session `version` when reported (SQLite `session.version`,
//!   e.g. `1.18.21`); `agent_role` = message/session `agent` (e.g. `build`,
//!   `explore`); `adapter_schema_version` = shared `"1"`; source formats remain
//!   [`SOURCE_FORMATS`].
//! * **Session/parent/project**: `session_id` = `info.id` / `session.id` /
//!   `message.session_id`; `parent_session_id` = `parentID` / `parent_id` (only
//!   when explicitly encoded, never guessed); `project_id` = `projectID` /
//!   `project_id` when present, else the session directory; `cwd` =
//!   `location.directory` / `directory` / `message.path.cwd`.
//! * **Model/provider**: `model` may be an object (`{id, providerID}`), a JSON
//!   string encoding that object (SQLite text drift), or a plain model string;
//!   `modelID`/`providerID` message fields are used when `model` is absent.
//!   `model_provider`/`provider_id` = provider id; `model_id`/`model_identifier`
//!   = model id.
//! * **Tokens** are null-preserving: `tokens.{input,output,reasoning}` and
//!   `tokens.cache.{read,write}` (plus snake_case aliases); absent → `None`,
//!   explicit `0` stays `Some(0)`. `tokens.total` is only reported in
//!   `usage_metadata_json.total_tokens` (never fabricated when absent).
//! * **Timestamps / duration**: assistant `time.created` (epoch ms) →
//!   `occurred_at`; when absent the row wrapper `time_created` / session
//!   `time_created` is used. `time.completed` → `duration_ms = completed -
//!   created`; absent/invalid `completed` → `duration_ms = None`. Export
//!   `time.firstToken` → `ttft_ms = firstToken - created`.
//! * **Cost**: OpenCode stores a locally computed USD cost per message/session
//!   without a provider-reported flag. Absent → all cost/currency fields
//!   `None`, provenance/confidence `unknown`. Present → conservative catalog
//!   estimate (`estimated_cost_nanos = round(cost * 1e9)`, `currency = "USD"`,
//!   `cost_provenance = catalog_estimate`, confidence `medium`,
//!   `actual_cost_nanos = None`), `billing_source = free_tier` for local
//!   providers else `unknown`; an explicit `totalFromProvider == true` or
//!   explicit billing source in the row upgrades to actual/high confidence.
//!   `cost = 0` stays an explicit zero estimate.
//! * **Completeness**: `finish`/`stopReason` `aborted|interrupted|cancelled` →
//!   `interrupted`, `error|pending|deferred` → `partial`, otherwise `complete`
//!   when a usage (`tokens`) object is present, else `unknown`.
//! * **Session totals / fallback**: per-message assistant rows are preferred.
//!   Session-level token/cost totals are stored under
//!   `usage_metadata_json.session` for reconciliation; when a session has no
//!   assistant messages but carries non-null session totals, one fallback
//!   event (`kind: session_total`, key `opencode:<session>:session-total`) is
//!   emitted. Session totals are never added on top of per-message rows.
//! * **SQLite error handling**: open fails / missing tables / unreadable
//!   `message.data` JSON become diagnostics (health error count), never a
//!   panic and never an error string containing source content.
//! * **Schema drift**: missing session token columns, missing message
//!   `tokens`/`cost`/`time.completed` emit `schema drift: …` diagnostics and
//!   [`capabilities_for_outcome`] returns a reduced capability declaration
//!   (e.g. `TokenUsage` → `partially_supported`); unknown columns/fields are
//!   ignored, missing values stay `None`.
//!
//! ## Idempotency fingerprint
//!
//! Per doc 14 §7 / §9 the OpenCode scheme is `opencode:<message_id>` (the
//! message row id, e.g. `opencode:msg_synth_a1`). Messages without an id fall
//! back to `opencode:<session_id>:msg-<ordinal>` (via
//! [`entry_idempotency_key`]); the session-total fallback uses
//! `opencode:<session_id>:session-total`. Keys are deterministic, content-free
//! and bounded to 512 chars, so re-import and append-only re-reads are no-ops.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Map, Value};
use umr_usage::adapter::{
    AdapterDetection, AgentUsageAdapter, ImportBatch, ImportContext, IntegrationAdapter,
    ParseDiagnostic, ParsedEvents, SessionLogImporter, SessionLogInput,
};
use umr_usage::capability::{
    AdapterCapabilities, CapabilityState, IntegrationStatus, RequiredCapability,
};
use umr_usage::compat::CompatibilityRecord;
use umr_usage::event::{
    parse_rfc3339_utc_epoch_secs, BillingSource, Completeness, CostConfidence, CostProvenance,
    IntegrationEvent, UsageEvent,
};
use umr_usage::health::AdapterHealth;
use umr_usage::UsageError;

use super::{
    base_compatibility_record, entry_idempotency_key, epoch_ms_to_rfc3339, json_f64, json_u64,
    major_units_to_nanos, non_empty_string, structural_object, ParseOutcome, SHARED_SCHEMA_VERSION,
};

/// Stable adapter id.
pub const ADAPTER_ID: &str = "opencode";
/// Human-readable display name.
pub const DISPLAY_NAME: &str = "OpenCode";
/// Adapter implementation version.
pub const ADAPTER_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Supported source format tags.
pub const SOURCE_FORMATS: &[&str] = &["opencode-export-json", "opencode-session-rows"];

/// OpenCode session export / SQLite usage importer usage adapter.
#[derive(Debug, Default, Clone, Copy)]
pub struct OpencodeUsageAdapter;

/// Stable adapter id (free-function form used by all usage modules).
pub fn adapter_id() -> &'static str {
    ADAPTER_ID
}

/// OpenCode capability declaration (explicit state for all 13 required
/// capabilities plus usage fine-grained flags). Schema drift can lower these
/// further via [`capabilities_for_outcome`].
pub fn capabilities() -> AdapterCapabilities {
    use CapabilityState::{NotSupported, PartiallySupported, Supported};
    let mut caps = AdapterCapabilities::default();
    caps.required
        .insert(RequiredCapability::AgentIdentification, Supported);
    // SQLite `session.version` reports the OpenCode version; export JSON may
    // omit it.
    caps.required
        .insert(RequiredCapability::AgentVersion, PartiallySupported);
    caps.required
        .insert(RequiredCapability::ProjectIdentification, Supported);
    caps.required
        .insert(RequiredCapability::SessionIdentification, Supported);
    caps.required
        .insert(RequiredCapability::ParentSessionIdentification, Supported);
    caps.required
        .insert(RequiredCapability::ModelIdentification, Supported);
    caps.required
        .insert(RequiredCapability::ProviderIdentification, Supported);
    // Assistant message created/completed timing (SQLite has no TTFT; export
    // has firstToken).
    caps.required
        .insert(RequiredCapability::RequestLifecycle, Supported);
    caps.required
        .insert(RequiredCapability::TokenUsage, Supported);
    // Per-message cost is locally computed USD without a provider flag unless
    // explicitly marked; provenance defaults to catalog estimate.
    caps.required
        .insert(RequiredCapability::CostMetadata, PartiallySupported);
    // Message parts/tool events are never read (privacy: parts carry text).
    caps.required
        .insert(RequiredCapability::ToolExecutionEvents, NotSupported);
    caps.required
        .insert(RequiredCapability::SubagentRelationships, Supported);
    caps.required
        .insert(RequiredCapability::TaskOutcome, NotSupported);

    caps.tokens_input = Supported;
    caps.tokens_output = Supported;
    caps.tokens_reasoning = Supported;
    caps.cache_read = Supported;
    caps.cache_write = Supported;
    caps.cost_actual = PartiallySupported;
    caps.cost_estimated = PartiallySupported;
    caps.currency = PartiallySupported;
    caps.allowance_consumption = NotSupported;
    caps.ttft = PartiallySupported;
    caps.task_id = NotSupported;
    caps.historical_import = true;
    caps.live_events = false;
    caps.completed()
}

/// Return the capability declaration consistent with an observed parse: when
/// the input showed schema drift (missing token columns, missing message
/// `tokens`/`cost`/`time.completed`), the affected capabilities are lowered to
/// `partially_supported` instead of claiming full support.
pub fn capabilities_for_outcome(outcome: &ParseOutcome) -> AdapterCapabilities {
    let mut caps = capabilities();
    let mut tokens_missing = false;
    let mut completion_missing = false;
    for diag in &outcome.diagnostics {
        if diag.message.contains("message tokens missing")
            || diag.message.contains("session token columns missing")
        {
            tokens_missing = true;
        }
        if diag.message.contains("message completion time missing") {
            completion_missing = true;
        }
    }
    if tokens_missing {
        let partial = CapabilityState::PartiallySupported;
        caps.required
            .insert(RequiredCapability::TokenUsage, partial);
        caps.tokens_input = partial;
        caps.tokens_output = partial;
        caps.tokens_reasoning = partial;
        caps.cache_read = partial;
        caps.cache_write = partial;
    }
    if completion_missing {
        caps.required.insert(
            RequiredCapability::RequestLifecycle,
            CapabilityState::PartiallySupported,
        );
        caps.ttft = CapabilityState::Unknown;
    }
    caps.completed()
}

/// OpenCode compatibility row based on the shared default registry, promoted
/// to `Experimental` because fixture-driven import is implemented (not yet
/// verified against a live OpenCode install in the test suite).
pub fn compatibility() -> CompatibilityRecord {
    let mut record = base_compatibility_record(ADAPTER_ID);
    record.integration_status = IntegrationStatus::Experimental;
    record
}

/// Read-only detection over an explicit home: OpenCode data exists iff
/// `<home>/.local/share/opencode/opencode.db` is a file or the directory holds
/// at least one export JSON file (excluding credential/config files).
pub fn detect_in(home: &Path) -> AdapterDetection {
    let base = opencode_data_dir(home);
    if !base.is_dir() {
        return AdapterDetection::no_data(ADAPTER_ID, "~/.local/share/opencode not found");
    }
    let db = base.join("opencode.db");
    if db.is_file() {
        return AdapterDetection::available(ADAPTER_ID, db.to_string_lossy().into_owned());
    }
    match find_export_files(&base) {
        Ok(files) if !files.is_empty() => {
            AdapterDetection::available(ADAPTER_ID, files[0].to_string_lossy().into_owned())
        }
        Ok(_) => AdapterDetection::no_data(
            ADAPTER_ID,
            "no OpenCode SQLite database or session export found under ~/.local/share/opencode",
        ),
        Err(err) => AdapterDetection::no_data(
            ADAPTER_ID,
            format!("cannot read ~/.local/share/opencode: {err}"),
        ),
    }
}

/// Import OpenCode data from a file or directory: a SQLite database
/// (`opencode.db`/`*.db`/`*.sqlite*`) is opened read-only; `.json` export /
/// row fixtures are parsed through [`parse_text`].
pub fn import_from_path(path: &Path) -> Result<ImportBatch, UsageError> {
    if path.is_file() {
        if is_sqlite_path(path) {
            return Ok(outcome_to_batch(parse_sqlite(path)));
        }
        let text = std::fs::read_to_string(path)
            .map_err(|err| UsageError::Io(format!("cannot read OpenCode file: {err}")))?;
        return Ok(outcome_to_batch(parse_text(&text)));
    }
    if path.is_dir() {
        let db = path.join("opencode.db");
        if db.is_file() {
            return Ok(outcome_to_batch(parse_sqlite(&db)));
        }
        let files = find_export_files(path)
            .map_err(|err| UsageError::Io(format!("cannot read OpenCode directory: {err}")))?;
        if files.is_empty() {
            return Ok(diagnostic_batch(
                "no OpenCode SQLite database or session export found",
            ));
        }
        return Ok(import_files(&files));
    }
    Ok(diagnostic_batch("OpenCode path not found"))
}

/// Import OpenCode data under an explicit home
/// (`<home>/.local/share/opencode`). Never uses ambient `$HOME`.
pub fn import_in(home: &Path) -> Result<ImportBatch, UsageError> {
    let base = opencode_data_dir(home);
    if !base.is_dir() {
        return Ok(diagnostic_batch(
            "no OpenCode data under ~/.local/share/opencode",
        ));
    }
    let db = base.join("opencode.db");
    if db.is_file() {
        return Ok(outcome_to_batch(parse_sqlite(&db)));
    }
    let files = find_export_files(&base)
        .map_err(|err| UsageError::Io(format!("cannot read ~/.local/share/opencode: {err}")))?;
    if files.is_empty() {
        return Ok(diagnostic_batch(
            "no OpenCode SQLite database or session export found under ~/.local/share/opencode",
        ));
    }
    Ok(import_files(&files))
}

fn import_files(files: &[PathBuf]) -> ImportBatch {
    let mut batch = ImportBatch::default();
    for file in files {
        let one = match std::fs::read_to_string(file) {
            Ok(text) => outcome_to_batch(parse_text(&text)),
            Err(err) => {
                batch.diagnostics.push(ParseDiagnostic {
                    line: None,
                    message: format!("cannot read OpenCode export file: {err}"),
                });
                continue;
            }
        };
        batch.events.extend(one.events);
        batch.diagnostics.extend(one.diagnostics);
        batch.skipped += one.skipped;
    }
    batch
}

fn outcome_to_batch(outcome: ParseOutcome) -> ImportBatch {
    ImportBatch {
        events: outcome.events,
        diagnostics: outcome.diagnostics,
        skipped: outcome.skipped + outcome.malformed,
    }
}

fn diagnostic_batch(message: &str) -> ImportBatch {
    ImportBatch {
        diagnostics: vec![ParseDiagnostic {
            line: None,
            message: message.to_string(),
        }],
        ..ImportBatch::default()
    }
}

fn opencode_data_dir(home: &Path) -> PathBuf {
    home.join(".local").join("share").join("opencode")
}

fn is_sqlite_path(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    name == "opencode.db" || matches!(ext.as_str(), "db" | "sqlite" | "sqlite3")
}

/// Recursively collect `.json` files under `dir` in deterministic sorted
/// order, skipping credential/config files (`auth.json`, `credential.json`,
/// dotfiles) so detection never treats secrets as session exports.
fn find_export_files(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    collect_export_files(dir, &mut files)?;
    files.sort();
    Ok(files)
}

fn collect_export_files(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_export_files(&path, out)?;
        } else {
            let name = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let is_json = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("json"))
                .unwrap_or(false);
            if is_json && !name.starts_with('.') && name != "auth.json" && name != "credential.json"
            {
                out.push(path);
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Public pure parsers
// ---------------------------------------------------------------------------

/// Pure OpenCode JSON parser: accepts both the `session export` shape
/// (`{info, messages[]}`) and the SQLite row shape (`{sessions[], messages[]}`).
/// Never touches the filesystem/environment and never panics on malformed
/// input.
pub fn parse_text(text: &str) -> ParseOutcome {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return ParseOutcome::default();
    }
    let value: Value = match serde_json::from_str(trimmed) {
        Ok(value) => value,
        Err(_) => {
            return ParseOutcome::new(
                Vec::new(),
                0,
                1,
                vec![ParseDiagnostic {
                    line: Some(1),
                    message: "invalid OpenCode JSON input skipped".to_string(),
                }],
            );
        }
    };
    parse_value(&value)
}

fn parse_value(value: &Value) -> ParseOutcome {
    if !value.is_object() {
        return ParseOutcome::new(
            Vec::new(),
            0,
            1,
            vec![ParseDiagnostic {
                line: Some(1),
                message: "non-object OpenCode JSON input skipped".to_string(),
            }],
        );
    }
    let mut drift = BTreeSet::new();
    let mut outcome = if value.get("sessions").is_some() {
        parse_rows_value(value, &mut drift)
    } else if value.get("info").is_some() {
        parse_export_value(value, &mut drift)
    } else {
        return ParseOutcome::new(
            Vec::new(),
            0,
            1,
            vec![ParseDiagnostic {
                line: None,
                message: "unrecognized OpenCode JSON shape skipped".to_string(),
            }],
        );
    };
    append_drift_diagnostics(&mut outcome, &drift);
    outcome
}

/// Read-only SQLite importer over `opencode.db` (`session` + `message` tables
/// only; `part` is never queried). Opens the database with
/// `SQLITE_OPEN_READ_ONLY` (no writes/WAL checkpoint side effects) and converts
/// open/query/data errors into diagnostics + malformed counts instead of
/// failing.
pub fn parse_sqlite(path: &Path) -> ParseOutcome {
    let conn = match Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
        Ok(conn) => conn,
        Err(err) => {
            return ParseOutcome::new(
                Vec::new(),
                0,
                1,
                vec![ParseDiagnostic {
                    line: None,
                    message: format!(
                        "cannot open OpenCode database read-only: {}",
                        short_error(&err.to_string())
                    ),
                }],
            );
        }
    };

    let mut prefix_diags: Vec<ParseDiagnostic> = Vec::new();
    let mut malformed = 0usize;

    let sessions = match query_table(&conn, "session") {
        Ok(rows) => rows,
        Err(err) => {
            malformed += 1;
            prefix_diags.push(ParseDiagnostic {
                line: None,
                message: format!(
                    "OpenCode session table unavailable: {}",
                    short_error(&err.to_string())
                ),
            });
            Vec::new()
        }
    };
    let raw_messages = match query_table(&conn, "message") {
        Ok(rows) => rows,
        Err(err) => {
            malformed += 1;
            prefix_diags.push(ParseDiagnostic {
                line: None,
                message: format!(
                    "OpenCode message table unavailable: {}",
                    short_error(&err.to_string())
                ),
            });
            Vec::new()
        }
    };

    let mut messages = Vec::with_capacity(raw_messages.len());
    for row in raw_messages {
        match normalize_sqlite_message(row) {
            Some(parsed) => messages.push(parsed),
            None => {
                malformed += 1;
                prefix_diags.push(ParseDiagnostic {
                    line: None,
                    message: "OpenCode message row has unreadable data JSON skipped".to_string(),
                });
            }
        }
    }

    let mut drift = BTreeSet::new();
    let value = json!({
        "source": "opencode-sqlite",
        "sessions": sessions,
        "messages": messages,
    });
    let mut outcome = parse_rows_value(&value, &mut drift);
    outcome.malformed += malformed;
    outcome.diagnostics.extend(prefix_diags);
    append_drift_diagnostics(&mut outcome, &drift);
    outcome
}

fn short_error(raw: &str) -> String {
    let clean: String = raw.chars().filter(|c| !c.is_control()).take(160).collect();
    clean
}

fn query_table(conn: &Connection, table: &str) -> Result<Vec<Value>, rusqlite::Error> {
    // `table` is a hard-coded internal literal; still strip quotes defensively.
    let identifier = table.replace('"', "");
    let sql = format!("SELECT * FROM \"{identifier}\"");
    let mut stmt = conn.prepare(&sql)?;
    let names: Vec<String> = stmt
        .column_names()
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let mut rows = stmt.query([])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        let mut map = Map::new();
        for (idx, name) in names.iter().enumerate() {
            let value = match row.get_ref(idx)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(v) => json!(v),
                ValueRef::Real(v) => json!(v),
                ValueRef::Text(bytes) => Value::String(String::from_utf8_lossy(bytes).into_owned()),
                // Never decode or retain blob content (may be binary payloads).
                ValueRef::Blob(_) => Value::Null,
            };
            map.insert(name.clone(), value);
        }
        out.push(Value::Object(map));
    }
    Ok(out)
}

fn normalize_sqlite_message(mut row: Value) -> Option<Value> {
    let data_value = row.get("data").cloned()?;
    let parsed = match data_value {
        Value::String(text) => serde_json::from_str::<Value>(&text).ok(),
        value @ Value::Object(_) => Some(value),
        _ => None,
    }
    .filter(Value::is_object)?;
    if let Some(obj) = row.as_object_mut() {
        obj.insert("data".to_string(), parsed);
        Some(row)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Internal model
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct TokenSet {
    input: Option<u64>,
    output: Option<u64>,
    reasoning: Option<u64>,
    cache_read: Option<u64>,
    cache_write: Option<u64>,
    total: Option<u64>,
}

impl TokenSet {
    fn any(&self) -> bool {
        self.input.is_some()
            || self.output.is_some()
            || self.reasoning.is_some()
            || self.cache_read.is_some()
            || self.cache_write.is_some()
            || self.total.is_some()
    }
}

#[derive(Debug, Default, Clone)]
struct SessionInfo {
    id: Option<String>,
    project_id: Option<String>,
    parent_id: Option<String>,
    directory: Option<String>,
    agent: Option<String>,
    model_id: Option<String>,
    provider_id: Option<String>,
    version: Option<String>,
    cost: Option<f64>,
    tokens: TokenSet,
    time_created: Option<i64>,
    time_updated: Option<i64>,
}

impl SessionInfo {
    fn has_totals(&self) -> bool {
        self.cost.is_some() || self.tokens.any()
    }
}

#[derive(Debug, Clone)]
struct MessageFields {
    source_type: &'static str,
    kind: &'static str,
    message_id: Option<String>,
    session_id: Option<String>,
    parent_session_id: Option<String>,
    project_id: Option<String>,
    cwd: Option<String>,
    agent_version: Option<String>,
    agent_role: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    finish: Option<String>,
    occurred_at: String,
    duration_ms: Option<u64>,
    ttft_ms: Option<u64>,
    tokens: TokenSet,
    cost_usd: Option<f64>,
    total_from_provider: Option<bool>,
    billing_source_raw: Option<String>,
    completeness: Completeness,
    session_totals: Option<SessionInfo>,
    ordinal: usize,
}

#[derive(Debug, Clone)]
struct CostFields {
    actual_cost_nanos: Option<i64>,
    estimated_cost_nanos: Option<i64>,
    currency: Option<String>,
    billing_source: BillingSource,
    cost_provenance: CostProvenance,
    cost_confidence: CostConfidence,
}

// ---------------------------------------------------------------------------
// Row-shape parser (SQLite-derived JSON)
// ---------------------------------------------------------------------------

fn parse_rows_value(value: &Value, drift: &mut BTreeSet<String>) -> ParseOutcome {
    let mut events: Vec<IntegrationEvent> = Vec::new();
    let mut skipped = 0usize;
    let mut malformed = 0usize;
    let mut diagnostics: Vec<ParseDiagnostic> = Vec::new();

    let mut sessions_vec: Vec<SessionInfo> = Vec::new();
    let mut sessions_by_id: BTreeMap<String, SessionInfo> = BTreeMap::new();

    match value.get("sessions") {
        Some(Value::Array(rows)) => {
            for row in rows {
                if !row.is_object() {
                    malformed += 1;
                    diagnostics.push(ParseDiagnostic {
                        line: None,
                        message: "non-object OpenCode session row skipped".to_string(),
                    });
                    continue;
                }
                let session = parse_session_row(row, drift);
                match session.id.clone() {
                    Some(id) => {
                        sessions_by_id.insert(id, session.clone());
                        sessions_vec.push(session);
                    }
                    None => {
                        malformed += 1;
                        diagnostics.push(ParseDiagnostic {
                            line: None,
                            message: "OpenCode session row missing id skipped".to_string(),
                        });
                    }
                }
            }
        }
        Some(Value::Object(map)) => {
            for (key, row) in map {
                if !row.is_object() {
                    malformed += 1;
                    continue;
                }
                let mut session = parse_session_row(row, drift);
                if session.id.is_none() {
                    session.id = Some(key.clone());
                }
                if let Some(id) = session.id.clone() {
                    sessions_by_id.insert(id, session.clone());
                    sessions_vec.push(session);
                }
            }
        }
        Some(_) => {
            malformed += 1;
            diagnostics.push(ParseDiagnostic {
                line: None,
                message: "OpenCode sessions field is not an array/object".to_string(),
            });
        }
        None => {}
    }

    let mut assistant_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut assistant_ordinal = 0usize;

    if let Some(messages) = value.get("messages").and_then(Value::as_array) {
        for row in messages {
            if !row.is_object() {
                malformed += 1;
                diagnostics.push(ParseDiagnostic {
                    line: None,
                    message: "non-object OpenCode message row skipped".to_string(),
                });
                continue;
            }
            let parsed_data: Option<Value>;
            let data_ref: Option<&Value> = match row.get("data") {
                Some(Value::Object(_)) => row.get("data"),
                Some(Value::String(text)) => match serde_json::from_str::<Value>(text) {
                    Ok(parsed) if parsed.is_object() => {
                        parsed_data = Some(parsed);
                        parsed_data.as_ref()
                    }
                    _ => {
                        malformed += 1;
                        diagnostics.push(ParseDiagnostic {
                            line: None,
                            message: "OpenCode message row has unreadable data JSON skipped"
                                .to_string(),
                        });
                        continue;
                    }
                },
                _ => None,
            };
            let Some(data) = data_ref else {
                malformed += 1;
                diagnostics.push(ParseDiagnostic {
                    line: None,
                    message: "OpenCode message row missing data object skipped".to_string(),
                });
                continue;
            };

            let role =
                non_empty_string(data.get("role")).or_else(|| non_empty_string(row.get("role")));
            if role.as_deref() != Some("assistant") {
                skipped += 1;
                continue;
            }
            assistant_ordinal += 1;

            let session_id = non_empty_string(
                row.get("session_id")
                    .or_else(|| row.get("sessionID"))
                    .or_else(|| data.get("sessionID"))
                    .or_else(|| data.get("session_id")),
            );
            let session = session_id
                .as_deref()
                .and_then(|id| sessions_by_id.get(id))
                .cloned()
                .unwrap_or_default();

            let message_id =
                non_empty_string(row.get("id")).or_else(|| non_empty_string(data.get("id")));
            let occurred_ms = data
                .get("time")
                .and_then(|t| epoch_ms(t.get("created")))
                .or_else(|| epoch_ms(row.get("time_created")))
                .or_else(|| epoch_ms(row.get("timeCreated")));
            let Some(occurred_ms) = occurred_ms else {
                malformed += 1;
                diagnostics.push(ParseDiagnostic {
                    line: None,
                    message: "OpenCode assistant message missing valid timestamp skipped"
                        .to_string(),
                });
                continue;
            };
            let Some(occurred_at) = epoch_ms_to_rfc3339(occurred_ms) else {
                malformed += 1;
                diagnostics.push(ParseDiagnostic {
                    line: None,
                    message: "OpenCode assistant message timestamp out of range skipped"
                        .to_string(),
                });
                continue;
            };

            let created = data
                .get("time")
                .and_then(|t| epoch_ms(t.get("created")))
                .or(Some(occurred_ms));
            let completed = data.get("time").and_then(|t| epoch_ms(t.get("completed")));
            if completed.is_none() {
                drift.insert("message completion time missing".to_string());
            }
            let duration_ms = duration_between(created, completed);
            let first_token = data
                .get("time")
                .and_then(|t| epoch_ms(t.get("firstToken")))
                .or_else(|| {
                    data.get("time")
                        .and_then(|t| epoch_ms(t.get("first_token")))
                });
            let ttft_ms = duration_between(created, first_token);

            let tokens_value = data.get("tokens").filter(|v| v.is_object());
            let has_usage = tokens_value.is_some();
            if !has_usage {
                drift.insert("message tokens missing".to_string());
            }
            let tokens = parse_token_set(tokens_value.unwrap_or(&Value::Null));

            let cost_usd = json_f64(data.get("cost"));
            if data.get("cost").map(Value::is_null).unwrap_or(true) {
                drift.insert("message cost missing".to_string());
            }

            let (msg_model, msg_provider) = parse_model_value(data.get("model"));
            let model = msg_model
                .or_else(|| {
                    non_empty_string(
                        data.get("modelID")
                            .or_else(|| data.get("model_id"))
                            .or_else(|| data.get("modelId")),
                    )
                })
                .or_else(|| session.model_id.clone());
            let provider = msg_provider
                .or_else(|| {
                    non_empty_string(
                        data.get("providerID")
                            .or_else(|| data.get("provider_id"))
                            .or_else(|| data.get("providerId")),
                    )
                })
                .or_else(|| session.provider_id.clone());
            let agent_role = non_empty_string(
                data.get("agent")
                    .or_else(|| data.get("mode"))
                    .or_else(|| row.get("agent")),
            )
            .or_else(|| session.agent.clone());
            let finish = non_empty_string(
                data.get("finish")
                    .or_else(|| data.get("finishReason"))
                    .or_else(|| data.get("stopReason"))
                    .or_else(|| data.get("stop_reason")),
            );
            let cwd = data
                .get("path")
                .and_then(|p| non_empty_string(p.get("cwd")))
                .or_else(|| non_empty_string(data.get("cwd")))
                .or_else(|| session.directory.clone());
            let project_id = session.project_id.clone().or_else(|| cwd.clone());
            let total_from_provider = data
                .get("totalFromProvider")
                .or_else(|| data.get("total_from_provider"))
                .and_then(Value::as_bool);
            let billing_source_raw = non_empty_string(
                data.get("billingSource")
                    .or_else(|| data.get("billing_source")),
            );
            let completeness =
                completeness_for(finish.as_deref(), &tokens, has_usage, cost_usd.is_some());

            if let Some(id) = session_id.clone() {
                *assistant_counts.entry(id).or_insert(0) += 1;
            }

            let fields = MessageFields {
                source_type: "opencode_session_rows",
                kind: "assistant_message",
                message_id,
                session_id,
                parent_session_id: session.parent_id.clone(),
                project_id,
                cwd,
                agent_version: session.version.clone(),
                agent_role,
                provider,
                model,
                finish,
                occurred_at,
                duration_ms,
                ttft_ms,
                tokens,
                cost_usd,
                total_from_provider,
                billing_source_raw,
                completeness,
                session_totals: if session.has_totals() {
                    Some(session.clone())
                } else {
                    None
                },
                ordinal: assistant_ordinal,
            };
            events.push(build_event(fields));
        }
    } else if value.get("messages").is_some() {
        malformed += 1;
        diagnostics.push(ParseDiagnostic {
            line: None,
            message: "OpenCode messages field is not an array".to_string(),
        });
    }

    // Session-total fallback: only for sessions with no assistant message rows.
    for session in &sessions_vec {
        let Some(id) = session.id.as_deref() else {
            continue;
        };
        if assistant_counts.get(id).copied().unwrap_or(0) > 0 || !session.has_totals() {
            continue;
        }
        let Some(timestamp_ms) = session.time_created.or(session.time_updated) else {
            malformed += 1;
            diagnostics.push(ParseDiagnostic {
                line: None,
                message: "OpenCode session totals missing valid timestamp skipped".to_string(),
            });
            continue;
        };
        let Some(occurred_at) = epoch_ms_to_rfc3339(timestamp_ms) else {
            malformed += 1;
            diagnostics.push(ParseDiagnostic {
                line: None,
                message: "OpenCode session totals timestamp out of range skipped".to_string(),
            });
            continue;
        };
        events.push(build_session_total_event(session, occurred_at));
    }

    ParseOutcome::new(events, skipped, malformed, diagnostics)
}

// ---------------------------------------------------------------------------
// Export-shape parser (`session export --sanitize`)
// ---------------------------------------------------------------------------

fn parse_export_value(value: &Value, drift: &mut BTreeSet<String>) -> ParseOutcome {
    let mut events: Vec<IntegrationEvent> = Vec::new();
    let mut skipped = 0usize;
    let mut malformed = 0usize;
    let mut diagnostics: Vec<ParseDiagnostic> = Vec::new();

    let Some(info) = value.get("info").filter(|v| v.is_object()) else {
        return ParseOutcome::new(
            Vec::new(),
            0,
            1,
            vec![ParseDiagnostic {
                line: None,
                message: "OpenCode export missing info object".to_string(),
            }],
        );
    };
    let session = parse_session_row(info, drift);
    let mut assistant_count = 0usize;
    let mut assistant_ordinal = 0usize;

    if let Some(messages) = value.get("messages").and_then(Value::as_array) {
        for message in messages {
            let Some(obj) = message.as_object() else {
                malformed += 1;
                diagnostics.push(ParseDiagnostic {
                    line: None,
                    message: "non-object OpenCode export message skipped".to_string(),
                });
                continue;
            };
            let msg_type = obj
                .get("type")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let role = obj
                .get("role")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if msg_type != "assistant" && role != "assistant" {
                skipped += 1;
                continue;
            }
            assistant_count += 1;
            assistant_ordinal += 1;

            let created = obj.get("time").and_then(|t| epoch_ms(t.get("created")));
            let Some(created_ms) = created else {
                malformed += 1;
                diagnostics.push(ParseDiagnostic {
                    line: None,
                    message: "OpenCode export assistant missing valid timestamp skipped"
                        .to_string(),
                });
                continue;
            };
            let Some(occurred_at) = epoch_ms_to_rfc3339(created_ms) else {
                malformed += 1;
                diagnostics.push(ParseDiagnostic {
                    line: None,
                    message: "OpenCode export assistant timestamp out of range skipped".to_string(),
                });
                continue;
            };
            let completed = obj.get("time").and_then(|t| epoch_ms(t.get("completed")));
            if completed.is_none() {
                drift.insert("message completion time missing".to_string());
            }
            let duration_ms = duration_between(Some(created_ms), completed);
            let first_token = obj
                .get("time")
                .and_then(|t| epoch_ms(t.get("firstToken")))
                .or_else(|| obj.get("time").and_then(|t| epoch_ms(t.get("first_token"))));
            let ttft_ms = duration_between(Some(created_ms), first_token);

            let tokens_value = obj.get("tokens").filter(|v| v.is_object());
            let has_usage = tokens_value.is_some();
            if !has_usage {
                drift.insert("message tokens missing".to_string());
            }
            let tokens = parse_token_set(tokens_value.unwrap_or(&Value::Null));
            let cost_usd = json_f64(obj.get("cost"));
            if obj.get("cost").map(Value::is_null).unwrap_or(true) {
                drift.insert("message cost missing".to_string());
            }

            let (msg_model, msg_provider) = parse_model_value(obj.get("model"));
            let model = msg_model
                .or_else(|| non_empty_string(obj.get("modelID").or_else(|| obj.get("model_id"))))
                .or_else(|| session.model_id.clone());
            let provider = msg_provider
                .or_else(|| {
                    non_empty_string(obj.get("providerID").or_else(|| obj.get("provider_id")))
                })
                .or_else(|| session.provider_id.clone());
            let agent_role = non_empty_string(obj.get("agent")).or_else(|| session.agent.clone());
            let finish = non_empty_string(
                obj.get("finish")
                    .or_else(|| obj.get("finishReason"))
                    .or_else(|| obj.get("stopReason"))
                    .or_else(|| obj.get("stop_reason")),
            );
            let cwd = non_empty_string(obj.get("cwd"))
                .or_else(|| obj.get("path").and_then(|p| non_empty_string(p.get("cwd"))))
                .or_else(|| session.directory.clone());
            let project_id = session.project_id.clone().or_else(|| cwd.clone());
            let total_from_provider = obj
                .get("totalFromProvider")
                .or_else(|| obj.get("total_from_provider"))
                .and_then(Value::as_bool);
            let billing_source_raw = non_empty_string(
                obj.get("billingSource")
                    .or_else(|| obj.get("billing_source")),
            );
            let completeness =
                completeness_for(finish.as_deref(), &tokens, has_usage, cost_usd.is_some());

            let fields = MessageFields {
                source_type: "opencode_export_json",
                kind: "assistant_message",
                message_id: non_empty_string(obj.get("id")),
                session_id: session.id.clone(),
                parent_session_id: session.parent_id.clone(),
                project_id,
                cwd,
                agent_version: session.version.clone(),
                agent_role,
                provider,
                model,
                finish,
                occurred_at,
                duration_ms,
                ttft_ms,
                tokens,
                cost_usd,
                total_from_provider,
                billing_source_raw,
                completeness,
                session_totals: if session.has_totals() {
                    Some(session.clone())
                } else {
                    None
                },
                ordinal: assistant_ordinal,
            };
            events.push(build_event(fields));
        }
    } else if value.get("messages").is_some() {
        malformed += 1;
        diagnostics.push(ParseDiagnostic {
            line: None,
            message: "OpenCode export messages field is not an array".to_string(),
        });
    }

    if assistant_count == 0 && session.has_totals() {
        let timestamp_ms = session.time_created.or(session.time_updated);
        match timestamp_ms.and_then(epoch_ms_to_rfc3339) {
            Some(occurred_at) => events.push(build_session_total_event(&session, occurred_at)),
            None => {
                malformed += 1;
                diagnostics.push(ParseDiagnostic {
                    line: None,
                    message: "OpenCode session totals missing valid timestamp skipped".to_string(),
                });
            }
        }
    }

    ParseOutcome::new(events, skipped, malformed, diagnostics)
}

// ---------------------------------------------------------------------------
// Row/session field extraction
// ---------------------------------------------------------------------------

fn parse_session_row(row: &Value, drift: &mut BTreeSet<String>) -> SessionInfo {
    let (model_id, mut provider_id) = parse_model_value(row.get("model"));
    let model_id = model_id.or_else(|| {
        non_empty_string(
            row.get("modelID")
                .or_else(|| row.get("model_id"))
                .or_else(|| row.get("modelId")),
        )
    });
    if provider_id.is_none() {
        provider_id = non_empty_string(
            row.get("providerID")
                .or_else(|| row.get("provider_id"))
                .or_else(|| row.get("providerId")),
        );
    }

    let flat_keys = [
        "tokens_input",
        "tokens_output",
        "tokens_reasoning",
        "tokens_cache_read",
        "tokens_cache_write",
    ];
    let has_flat_tokens = flat_keys.iter().any(|key| row.get(*key).is_some());
    let tokens = if has_flat_tokens {
        parse_flat_session_tokens(row)
    } else if let Some(nested) = row.get("tokens").filter(|v| v.is_object()) {
        parse_token_set(nested)
    } else {
        if row.get("tokens").map(Value::is_null).unwrap_or(true) {
            drift.insert("session token columns missing".to_string());
        }
        TokenSet::default()
    };

    let directory = non_empty_string(row.get("directory"))
        .or_else(|| {
            row.get("location")
                .and_then(|loc| non_empty_string(loc.get("directory")))
        })
        .or_else(|| non_empty_string(row.get("cwd")));

    let time_created = epoch_ms(row.get("time_created"))
        .or_else(|| epoch_ms(row.get("timeCreated")))
        .or_else(|| row.get("time").and_then(|t| epoch_ms(t.get("created"))));
    let time_updated = epoch_ms(row.get("time_updated"))
        .or_else(|| epoch_ms(row.get("timeUpdated")))
        .or_else(|| {
            row.get("time")
                .and_then(|t| epoch_ms(t.get("updated")).or_else(|| epoch_ms(t.get("completed"))))
        });

    SessionInfo {
        id: non_empty_string(row.get("id")),
        project_id: non_empty_string(row.get("project_id").or_else(|| row.get("projectID"))),
        parent_id: non_empty_string(row.get("parent_id").or_else(|| row.get("parentID"))),
        directory,
        agent: non_empty_string(row.get("agent")),
        model_id,
        provider_id,
        version: non_empty_string(row.get("version")),
        cost: json_f64(row.get("cost")),
        tokens,
        time_created,
        time_updated,
    }
}

fn parse_flat_session_tokens(row: &Value) -> TokenSet {
    TokenSet {
        input: json_u64(row.get("tokens_input")),
        output: json_u64(row.get("tokens_output")),
        reasoning: json_u64(row.get("tokens_reasoning")),
        cache_read: json_u64(row.get("tokens_cache_read")),
        cache_write: json_u64(row.get("tokens_cache_write")),
        total: None,
    }
}

fn parse_token_set(value: &Value) -> TokenSet {
    if !value.is_object() {
        return TokenSet::default();
    }
    let cache = value.get("cache");
    let input = json_u64(
        value
            .get("input")
            .or_else(|| value.get("input_tokens"))
            .or_else(|| value.get("inputTokens")),
    );
    let output = json_u64(
        value
            .get("output")
            .or_else(|| value.get("output_tokens"))
            .or_else(|| value.get("outputTokens")),
    );
    let reasoning = json_u64(
        value
            .get("reasoning")
            .or_else(|| value.get("reasoning_tokens")),
    );
    let cache_read = cache
        .and_then(|c| json_u64(c.get("read").or_else(|| c.get("cache_read"))))
        .or_else(|| json_u64(value.get("cache_read")))
        .or_else(|| json_u64(value.get("cacheRead")));
    let cache_write = cache
        .and_then(|c| json_u64(c.get("write").or_else(|| c.get("cache_write"))))
        .or_else(|| json_u64(value.get("cache_write")))
        .or_else(|| json_u64(value.get("cacheWrite")));
    let total = json_u64(value.get("total").or_else(|| value.get("total_tokens")));
    TokenSet {
        input,
        output,
        reasoning,
        cache_read,
        cache_write,
        total,
    }
}

fn parse_model_value(value: Option<&Value>) -> (Option<String>, Option<String>) {
    let Some(value) = value else {
        return (None, None);
    };
    match value {
        Value::Object(map) => {
            let id = map
                .get("id")
                .or_else(|| map.get("modelID"))
                .or_else(|| map.get("model_id"))
                .and_then(|v| non_empty_string(Some(v)));
            let provider = map
                .get("providerID")
                .or_else(|| map.get("providerId"))
                .or_else(|| map.get("provider_id"))
                .or_else(|| map.get("provider"))
                .and_then(|v| non_empty_string(Some(v)));
            (id, provider)
        }
        Value::String(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return (None, None);
            }
            if trimmed.starts_with('{') {
                if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                    if parsed.is_object() {
                        return parse_model_value(Some(&parsed));
                    }
                }
            }
            (Some(trimmed.to_string()), None)
        }
        _ => (None, None),
    }
}

fn epoch_ms(value: Option<&Value>) -> Option<i64> {
    let value = value?;
    match value {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|v| v.trunc() as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn duration_between(start: Option<i64>, end: Option<i64>) -> Option<u64> {
    match (start, end) {
        (Some(start), Some(end)) if start >= 0 && end >= start => u64::try_from(end - start).ok(),
        _ => None,
    }
}

fn completeness_for(
    finish: Option<&str>,
    tokens: &TokenSet,
    has_usage_object: bool,
    has_cost: bool,
) -> Completeness {
    match finish.map(str::to_ascii_lowercase).as_deref() {
        Some("aborted") | Some("interrupted") | Some("cancelled") | Some("canceled") => {
            Completeness::Interrupted
        }
        Some("error") | Some("pending") | Some("deferred") => Completeness::Partial,
        _ if has_usage_object || tokens.any() => Completeness::Complete,
        _ if has_cost => Completeness::Partial,
        _ => Completeness::Unknown,
    }
}

fn is_local_provider(provider: Option<&str>) -> bool {
    let Some(provider) = provider else {
        return false;
    };
    let lower = provider.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "ollama"
            | "llama.cpp"
            | "llama-cpp"
            | "llamacpp"
            | "llama"
            | "lmstudio"
            | "lm-studio"
            | "local"
            | "omlx"
            | "vllm"
            | "mlx"
            | "mlx-lm"
    ) || lower == "local-llama"
        || lower.starts_with("local-")
        || lower.starts_with("local_")
        || lower.contains("llama.cpp")
        || lower.contains("llama-cpp")
        || lower.contains("lm studio")
}

fn map_cost(
    cost_usd: Option<f64>,
    provider: Option<&str>,
    total_from_provider: Option<bool>,
    billing_raw: Option<&str>,
) -> CostFields {
    let explicit_billing = billing_raw
        .and_then(BillingSource::parse_str)
        .filter(|source| *source != BillingSource::Unknown);
    let local = is_local_provider(provider);
    let mut out = CostFields {
        actual_cost_nanos: None,
        estimated_cost_nanos: None,
        currency: None,
        billing_source: BillingSource::Unknown,
        cost_provenance: CostProvenance::Unknown,
        cost_confidence: CostConfidence::Unknown,
    };

    if let Some(total) = cost_usd {
        if let Some(nanos) = major_units_to_nanos(total) {
            out.currency = Some("USD".to_string());
            if total_from_provider == Some(true) {
                out.actual_cost_nanos = Some(nanos);
                out.estimated_cost_nanos = Some(nanos);
                out.billing_source = explicit_billing.unwrap_or(BillingSource::PayAsYouGo);
                out.cost_provenance = CostProvenance::ProviderReportedActual;
                out.cost_confidence = CostConfidence::High;
            } else {
                out.estimated_cost_nanos = Some(nanos);
                out.billing_source = explicit_billing.unwrap_or(if local {
                    BillingSource::FreeTier
                } else {
                    BillingSource::Unknown
                });
                out.cost_provenance = CostProvenance::CatalogEstimate;
                out.cost_confidence = CostConfidence::Medium;
            }
            return out;
        }
        return out;
    }

    if let Some(billing) = explicit_billing {
        out.billing_source = billing;
    } else if local {
        out.billing_source = BillingSource::FreeTier;
        out.cost_provenance = CostProvenance::FreeTier;
    }
    out
}

fn usage_structural(tokens: &TokenSet) -> Option<Value> {
    structural_object(vec![
        ("input", tokens.input.map(|v| json!(v))),
        ("output", tokens.output.map(|v| json!(v))),
        ("reasoning", tokens.reasoning.map(|v| json!(v))),
        ("cache_read", tokens.cache_read.map(|v| json!(v))),
        ("cache_write", tokens.cache_write.map(|v| json!(v))),
        ("total_tokens", tokens.total.map(|v| json!(v))),
    ])
}

fn session_structural(session: &SessionInfo) -> Option<Value> {
    if !session.has_totals() {
        return None;
    }
    structural_object(vec![
        ("id", session.id.clone().map(Value::String)),
        ("tokens", usage_structural(&session.tokens)),
        ("cost", session.cost.map(|v| json!(v))),
        ("time_created", session.time_created.map(|v| json!(v))),
        ("time_updated", session.time_updated.map(|v| json!(v))),
    ])
}

fn cost_structural(cost_usd: Option<f64>, cost: &CostFields) -> Option<Value> {
    let cost_usd = cost_usd?;
    structural_object(vec![
        ("amount", Some(json!(cost_usd))),
        ("currency", cost.currency.clone().map(Value::String)),
        ("billing_source", Some(json!(cost.billing_source.as_str()))),
        (
            "total_from_provider",
            cost_provenance_flag(cost.cost_provenance == CostProvenance::ProviderReportedActual),
        ),
    ])
}

fn cost_provenance_flag(actual: bool) -> Option<Value> {
    if actual {
        Some(json!(true))
    } else {
        None
    }
}

fn message_idempotency_key(
    message_id: Option<&str>,
    session_id: Option<&str>,
    ordinal: usize,
) -> String {
    if let Some(id) = message_id.map(str::trim).filter(|s| !s.is_empty()) {
        return truncate_key(format!("{ADAPTER_ID}:{id}"));
    }
    entry_idempotency_key(
        ADAPTER_ID,
        session_id,
        Some(format!("msg-{ordinal}").as_str()),
    )
}

fn truncate_key(key: String) -> String {
    if key.len() > 512 {
        key.chars().take(512).collect()
    } else {
        key
    }
}

fn build_event(fields: MessageFields) -> IntegrationEvent {
    let cost = map_cost(
        fields.cost_usd,
        fields.provider.as_deref(),
        fields.total_from_provider,
        fields.billing_source_raw.as_deref(),
    );
    let usage_struct = usage_structural(&fields.tokens);
    let cost_struct = cost_structural(fields.cost_usd, &cost);
    let session_struct = fields.session_totals.as_ref().and_then(session_structural);

    let usage_metadata_json = structural_object(vec![
        ("kind", Some(json!(fields.kind))),
        ("type", Some(json!(fields.source_type))),
        ("message_id", fields.message_id.clone().map(Value::String)),
        ("session_id", fields.session_id.clone().map(Value::String)),
        (
            "parent_session_id",
            fields.parent_session_id.clone().map(Value::String),
        ),
        ("project_id", fields.project_id.clone().map(Value::String)),
        ("cwd", fields.cwd.clone().map(Value::String)),
        ("provider", fields.provider.clone().map(Value::String)),
        ("model", fields.model.clone().map(Value::String)),
        ("agent_role", fields.agent_role.clone().map(Value::String)),
        ("version", fields.agent_version.clone().map(Value::String)),
        ("finish", fields.finish.clone().map(Value::String)),
        ("duration_ms", fields.duration_ms.map(|v| json!(v))),
        ("ttft_ms", fields.ttft_ms.map(|v| json!(v))),
        ("total_tokens", fields.tokens.total.map(|v| json!(v))),
        (
            "total_from_provider",
            fields.total_from_provider.map(|v| json!(v)),
        ),
        ("usage", usage_struct.clone()),
        ("cost", cost_struct.clone()),
        ("session", session_struct.clone()),
    ]);

    let raw_source_json = structural_object(vec![
        ("type", Some(json!(fields.source_type))),
        ("kind", Some(json!(fields.kind))),
        ("id", fields.message_id.clone().map(Value::String)),
        ("session_id", fields.session_id.clone().map(Value::String)),
        (
            "parent_session_id",
            fields.parent_session_id.clone().map(Value::String),
        ),
        ("project_id", fields.project_id.clone().map(Value::String)),
        ("cwd", fields.cwd.clone().map(Value::String)),
        ("timestamp", Some(json!(fields.occurred_at))),
        ("provider", fields.provider.clone().map(Value::String)),
        ("model", fields.model.clone().map(Value::String)),
        ("agent_role", fields.agent_role.clone().map(Value::String)),
        ("version", fields.agent_version.clone().map(Value::String)),
        ("finish", fields.finish.clone().map(Value::String)),
        ("duration_ms", fields.duration_ms.map(|v| json!(v))),
        ("usage", usage_struct),
        ("cost", cost_struct),
        ("session", session_struct),
    ]);

    let idempotency_key = message_idempotency_key(
        fields.message_id.as_deref(),
        fields.session_id.as_deref(),
        fields.ordinal,
    );

    let event = UsageEvent {
        id: String::new(),
        idempotency_key: Some(idempotency_key),
        occurred_at: fields.occurred_at,
        ingested_at: String::new(),
        source: "agent".to_string(),
        adapter_id: ADAPTER_ID.to_string(),
        adapter_version: Some(ADAPTER_VERSION.to_string()),
        adapter_schema_version: Some(SHARED_SCHEMA_VERSION.to_string()),
        provider_id: fields.provider.clone(),
        provider_endpoint: None,
        model_id: fields.model.clone(),
        model_version: None,
        agent_id: Some(ADAPTER_ID.to_string()),
        agent_version: fields.agent_version,
        agent_role: fields.agent_role,
        project_id: fields.project_id,
        cwd: fields.cwd,
        session_id: fields.session_id,
        parent_session_id: fields.parent_session_id,
        agent_instance_id: None,
        task_id: None,
        agent_vendor: Some("open-source".to_string()),
        agent_application: Some(DISPLAY_NAME.to_string()),
        model_provider: fields.provider,
        inference_endpoint: None,
        model_identifier: fields.model,
        billing_provider: None,
        input_tokens: fields.tokens.input,
        output_tokens: fields.tokens.output,
        reasoning_tokens: fields.tokens.reasoning,
        cache_read_tokens: fields.tokens.cache_read,
        cache_write_tokens: fields.tokens.cache_write,
        request_count: 1,
        duration_ms: fields.duration_ms,
        ttft_ms: fields.ttft_ms,
        tokens_per_second: None,
        actual_cost_nanos: cost.actual_cost_nanos,
        estimated_cost_nanos: cost.estimated_cost_nanos,
        currency: cost.currency,
        billing_source: cost.billing_source,
        cost_provenance: cost.cost_provenance,
        cost_confidence: cost.cost_confidence,
        allowance_consumption: None,
        usage_metadata_json,
        raw_source_json,
        completeness: fields.completeness,
    };

    IntegrationEvent::from_usage(ADAPTER_ID, SHARED_SCHEMA_VERSION, event)
}

fn build_session_total_event(session: &SessionInfo, occurred_at: String) -> IntegrationEvent {
    let session_id = session.id.clone();
    let idempotency_key =
        entry_idempotency_key(ADAPTER_ID, session_id.as_deref(), Some("session-total"));
    let fields = MessageFields {
        source_type: "opencode_session_total",
        kind: "session_total",
        message_id: None,
        session_id,
        parent_session_id: session.parent_id.clone(),
        project_id: session
            .project_id
            .clone()
            .or_else(|| session.directory.clone()),
        cwd: session.directory.clone(),
        agent_version: session.version.clone(),
        agent_role: session.agent.clone(),
        provider: session.provider_id.clone(),
        model: session.model_id.clone(),
        finish: None,
        occurred_at,
        duration_ms: None,
        ttft_ms: None,
        tokens: session.tokens,
        cost_usd: session.cost,
        total_from_provider: None,
        billing_source_raw: None,
        completeness: if session.tokens.any() {
            Completeness::Complete
        } else {
            Completeness::Unknown
        },
        session_totals: Some(session.clone()),
        ordinal: 0,
    };
    let mut event = build_event(fields);
    event.idempotency_key = Some(idempotency_key.clone());
    if let Some(usage) = event.usage.as_mut() {
        usage.idempotency_key = Some(idempotency_key);
    }
    event
}

fn append_drift_diagnostics(outcome: &mut ParseOutcome, drift: &BTreeSet<String>) {
    for flag in drift {
        outcome.diagnostics.push(ParseDiagnostic {
            line: None,
            message: format!("schema drift: {flag} (limited capabilities)"),
        });
    }
}

/// Convenience re-export for callers that already hold a `MessageFields`-free
/// parse outcome: is this a SQLite database filename?
pub fn is_opencode_sqlite_file(path: &Path) -> bool {
    is_sqlite_path(path)
}

impl IntegrationAdapter for OpencodeUsageAdapter {
    fn adapter_id(&self) -> &str {
        ADAPTER_ID
    }

    fn display_name(&self) -> &str {
        DISPLAY_NAME
    }

    fn schema_version(&self) -> &str {
        SHARED_SCHEMA_VERSION
    }

    fn integration_methods(&self) -> &[umr_usage::capability::IntegrationMethod] {
        const METHODS: [umr_usage::capability::IntegrationMethod; 1] =
            [umr_usage::capability::IntegrationMethod::StructuredSessionLog];
        &METHODS
    }

    fn capabilities(&self) -> AdapterCapabilities {
        capabilities()
    }

    fn compatibility(&self) -> CompatibilityRecord {
        compatibility()
    }

    fn health(&self) -> AdapterHealth {
        AdapterHealth::new(ADAPTER_ID, SHARED_SCHEMA_VERSION)
    }

    fn detect(&self, home: &Path) -> AdapterDetection {
        detect_in(home)
    }
}

impl SessionLogImporter for OpencodeUsageAdapter {
    fn parse_session_log(&self, input: &SessionLogInput) -> Result<ParsedEvents, UsageError> {
        Ok(parse_text(&input.content).into_parsed_events())
    }

    fn schema_version(&self) -> &str {
        SHARED_SCHEMA_VERSION
    }

    fn capabilities(&self) -> AdapterCapabilities {
        capabilities()
    }
}

impl AgentUsageAdapter for OpencodeUsageAdapter {
    fn import(&self, ctx: &ImportContext) -> Result<ImportBatch, UsageError> {
        let mut batch = import_in(&ctx.home)?;
        if let Some(since) = ctx.since.as_deref() {
            if let Some(since_secs) = parse_rfc3339_utc_epoch_secs(since) {
                batch.events.retain(|event| {
                    let at = event
                        .usage
                        .as_ref()
                        .map(|usage| usage.occurred_at.as_str())
                        .or(event.occurred_at.as_deref());
                    match at.and_then(parse_rfc3339_utc_epoch_secs) {
                        Some(secs) => secs >= since_secs,
                        None => true,
                    }
                });
            }
        }
        if let Some(limit) = ctx.limit {
            batch.events.truncate(limit);
        }
        Ok(batch)
    }

    fn supported_formats(&self) -> &[&'static str] {
        SOURCE_FORMATS
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::test_support::{fixture_text, TempHome};
    use umr_usage::adapter::DetectionStatus;
    use umr_usage::ingest::prepare_integration_event;

    fn usage_of(event: &IntegrationEvent) -> &UsageEvent {
        event.usage.as_ref().expect("inference event carries usage")
    }

    fn parse_json(value: &Value) -> ParseOutcome {
        parse_text(&serde_json::to_string(value).unwrap())
    }

    #[test]
    fn export_fixture_maps_assistant_event_with_tokens_parent_and_duration() {
        let outcome = parse_text(&fixture_text("opencode_export.json"));
        assert_eq!(outcome.events.len(), 1, "events: {:#?}", outcome.events);
        assert_eq!(outcome.skipped, 1, "user message skipped");
        assert_eq!(outcome.malformed, 0);
        assert!(
            outcome.diagnostics.is_empty(),
            "no drift diagnostics expected: {:#?}",
            outcome.diagnostics
        );

        let event = &outcome.events[0];
        event.validate().expect("valid integration event");
        let usage = usage_of(event);
        usage.validate().expect("valid usage event");

        assert_eq!(
            usage.idempotency_key.as_deref(),
            Some("opencode:msg_synth_a1")
        );
        assert_eq!(
            usage.occurred_at,
            epoch_ms_to_rfc3339(1766134861000i64).unwrap()
        );
        assert_eq!(usage.adapter_id, "opencode");
        assert_eq!(
            usage.adapter_schema_version.as_deref(),
            Some(SHARED_SCHEMA_VERSION)
        );
        assert_eq!(usage.agent_id.as_deref(), Some("opencode"));
        assert_eq!(usage.agent_vendor.as_deref(), Some("open-source"));
        assert_eq!(usage.agent_application.as_deref(), Some("OpenCode"));
        assert_eq!(usage.agent_role.as_deref(), Some("explore"));
        assert_eq!(usage.session_id.as_deref(), Some("ses_synth_child_0001"));
        assert_eq!(
            usage.parent_session_id.as_deref(),
            Some("ses_synth_parent_0001")
        );
        assert_eq!(usage.project_id.as_deref(), Some("prj_synth_0001"));
        assert_eq!(usage.cwd.as_deref(), Some("/home/dev/demo-project"));
        assert_eq!(usage.model_provider.as_deref(), Some("openrouter"));
        assert_eq!(usage.provider_id.as_deref(), Some("openrouter"));
        assert_eq!(usage.model_id.as_deref(), Some("example-model-beta"));
        assert_eq!(
            usage.model_identifier.as_deref(),
            Some("example-model-beta")
        );
        assert_eq!(usage.input_tokens, Some(1500));
        assert_eq!(usage.output_tokens, Some(420));
        assert_eq!(usage.reasoning_tokens, Some(150));
        assert_eq!(usage.cache_read_tokens, Some(900));
        assert_eq!(usage.cache_write_tokens, Some(0));
        assert_eq!(usage.duration_ms, Some(2200));
        assert_eq!(usage.ttft_ms, Some(400));
        assert_eq!(usage.request_count, 1);
        // Conservative: OpenCode DB cost without provider flag -> estimate.
        assert_eq!(usage.actual_cost_nanos, None);
        assert_eq!(usage.estimated_cost_nanos, Some(650_400));
        assert_eq!(usage.currency.as_deref(), Some("USD"));
        assert_eq!(usage.billing_source, BillingSource::Unknown);
        assert_eq!(usage.cost_provenance, CostProvenance::CatalogEstimate);
        assert_eq!(usage.cost_confidence, CostConfidence::Medium);
        assert_eq!(usage.completeness, Completeness::Complete);

        let meta = usage.usage_metadata_json.as_ref().unwrap();
        assert_eq!(meta["kind"], "assistant_message");
        assert_eq!(meta["type"], "opencode_export_json");
        assert_eq!(meta["message_id"], "msg_synth_a1");
        assert_eq!(meta["session_id"], "ses_synth_child_0001");
        assert_eq!(meta["parent_session_id"], "ses_synth_parent_0001");
        assert_eq!(meta["project_id"], "prj_synth_0001");
        assert_eq!(meta["finish"], "stop");
        assert_eq!(meta["duration_ms"], 2200);
        assert_eq!(meta["ttft_ms"], 400);
        assert_eq!(meta["usage"]["input"], 1500);
        assert_eq!(meta["usage"]["cache_read"], 900);
        assert_eq!(meta["session"]["tokens"]["input"], 1500);
        assert_eq!(meta["session"]["cost"], 0.0006504);
        let raw = usage.raw_source_json.as_ref().unwrap();
        assert_eq!(raw["type"], "opencode_export_json");
        assert_eq!(raw["id"], "msg_synth_a1");
        assert_eq!(raw["provider"], "openrouter");
        assert_eq!(raw["model"], "example-model-beta");
    }

    #[test]
    fn session_rows_fixture_maps_parent_child_project_and_tokens() {
        let outcome = parse_text(&fixture_text("opencode_session_rows.json"));
        assert_eq!(outcome.events.len(), 2, "events: {:#?}", outcome.events);
        assert_eq!(outcome.skipped, 2, "two user messages skipped");
        assert_eq!(outcome.malformed, 0);
        for event in &outcome.events {
            event.validate().unwrap();
            usage_of(event).validate().unwrap();
        }

        let parent = usage_of(&outcome.events[0]);
        assert_eq!(
            parent.idempotency_key.as_deref(),
            Some("opencode:msg_synth_pa1")
        );
        assert_eq!(parent.session_id.as_deref(), Some("ses_synth_parent_0001"));
        assert_eq!(parent.parent_session_id, None);
        assert_eq!(parent.project_id.as_deref(), Some("prj_synth_0001"));
        assert_eq!(parent.cwd.as_deref(), Some("/home/dev/demo-project"));
        assert_eq!(parent.agent_role.as_deref(), Some("build"));
        assert_eq!(parent.agent_version.as_deref(), Some("1.18.21"));
        assert_eq!(parent.model_provider.as_deref(), Some("opencode-go"));
        assert_eq!(parent.model_id.as_deref(), Some("example-model-alpha"));
        assert_eq!(parent.input_tokens, Some(1200));
        assert_eq!(parent.output_tokens, Some(340));
        assert_eq!(parent.reasoning_tokens, Some(120));
        assert_eq!(parent.cache_read_tokens, Some(800));
        assert_eq!(parent.cache_write_tokens, Some(0));
        assert_eq!(parent.duration_ms, Some(8000));
        assert_eq!(parent.estimated_cost_nanos, Some(386_400));
        assert_eq!(parent.actual_cost_nanos, None);
        assert_eq!(parent.currency.as_deref(), Some("USD"));
        assert_eq!(parent.completeness, Completeness::Complete);
        assert_eq!(
            parent.usage_metadata_json.as_ref().unwrap()["total_tokens"],
            2340
        );
        assert_eq!(
            parent.usage_metadata_json.as_ref().unwrap()["type"],
            "opencode_session_rows"
        );

        let child = usage_of(&outcome.events[1]);
        assert_eq!(
            child.idempotency_key.as_deref(),
            Some("opencode:msg_synth_ca1")
        );
        assert_eq!(child.session_id.as_deref(), Some("ses_synth_child_0001"));
        assert_eq!(
            child.parent_session_id.as_deref(),
            Some("ses_synth_parent_0001")
        );
        assert_eq!(child.project_id.as_deref(), Some("prj_synth_0001"));
        assert_eq!(child.agent_role.as_deref(), Some("explore"));
        assert_eq!(child.model_provider.as_deref(), Some("openrouter"));
        assert_eq!(child.model_id.as_deref(), Some("example-model-beta"));
        assert_eq!(child.input_tokens, Some(1500));
        assert_eq!(child.output_tokens, Some(420));
        assert_eq!(child.reasoning_tokens, Some(150));
        assert_eq!(child.cache_read_tokens, Some(900));
        assert_eq!(child.cache_write_tokens, Some(0));
        assert_eq!(child.duration_ms, Some(2200));
        assert_eq!(child.estimated_cost_nanos, Some(650_400));
        assert_eq!(
            child.usage_metadata_json.as_ref().unwrap()["total_tokens"],
            2970
        );
    }

    #[test]
    fn sqlite_import_read_only_matches_rows_fixture() {
        let rows: Value =
            serde_json::from_str(&fixture_text("opencode_session_rows.json")).unwrap();
        let home = TempHome::new("opencode-sqlite");
        let db_path = home.path().join(".local/share/opencode/opencode.db");
        std::fs::create_dir_all(db_path.parent().unwrap()).unwrap();
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "CREATE TABLE session (
                    id TEXT PRIMARY KEY, project_id TEXT NOT NULL, workspace_id TEXT,
                    parent_id TEXT, slug TEXT, directory TEXT NOT NULL, path TEXT,
                    title TEXT, version TEXT, cost REAL, tokens_input INTEGER,
                    tokens_output INTEGER, tokens_reasoning INTEGER,
                    tokens_cache_read INTEGER, tokens_cache_write INTEGER,
                    agent TEXT, model TEXT, time_created INTEGER, time_updated INTEGER
                );
                CREATE TABLE message (
                    id TEXT PRIMARY KEY, session_id TEXT NOT NULL,
                    time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL,
                    data TEXT NOT NULL
                );
                CREATE TABLE part (
                    id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, data TEXT
                );",
            )
            .unwrap();
            for session in rows["sessions"].as_array().unwrap() {
                conn.execute(
                    "INSERT INTO session (id, project_id, workspace_id, parent_id, slug, directory, path, title, version, cost, tokens_input, tokens_output, tokens_reasoning, tokens_cache_read, tokens_cache_write, agent, model, time_created, time_updated) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19)",
                    rusqlite::params![
                        session["id"].as_str(),
                        session["project_id"].as_str(),
                        session["workspace_id"].as_str(),
                        session["parent_id"].as_str(),
                        session["slug"].as_str(),
                        session["directory"].as_str(),
                        session["path"].as_str(),
                        session["title"].as_str(),
                        session["version"].as_str(),
                        session["cost"].as_f64(),
                        session["tokens_input"].as_i64(),
                        session["tokens_output"].as_i64(),
                        session["tokens_reasoning"].as_i64(),
                        session["tokens_cache_read"].as_i64(),
                        session["tokens_cache_write"].as_i64(),
                        session["agent"].as_str(),
                        session["model"].to_string(),
                        session["time_created"].as_i64(),
                        session["time_updated"].as_i64(),
                    ],
                )
                .unwrap();
            }
            for message in rows["messages"].as_array().unwrap() {
                conn.execute(
                    "INSERT INTO message (id, session_id, time_created, time_updated, data) VALUES (?1,?2,?3,?4,?5)",
                    rusqlite::params![
                        message["id"].as_str(),
                        message["session_id"].as_str(),
                        message["time_created"].as_i64(),
                        message["time_updated"].as_i64(),
                        message["data"].to_string(),
                    ],
                )
                .unwrap();
            }
            // Parts table carries the canary content; must never be read.
            conn.execute(
                "INSERT INTO part (id, message_id, session_id, data) VALUES (?1,?2,?3,?4)",
                rusqlite::params![
                    "part_synth_0001",
                    "msg_synth_ca1",
                    "ses_synth_child_0001",
                    rows["parts"][0]["data"].to_string(),
                ],
            )
            .unwrap();
        }

        assert_eq!(detect_in(home.path()).status, DetectionStatus::Available);
        let detection = detect_in(home.path());
        assert_eq!(
            detection.source_path.as_deref(),
            Some(db_path.to_string_lossy().as_ref())
        );

        let batch = import_in(home.path()).unwrap();
        assert_eq!(batch.events.len(), 2);
        assert_eq!(batch.skipped, 2);
        assert!(batch.diagnostics.is_empty(), "{:#?}", batch.diagnostics);
        assert!(batch.events.iter().all(|e| e.validate().is_ok()));

        let parent = usage_of(&batch.events[0]);
        assert_eq!(parent.session_id.as_deref(), Some("ses_synth_parent_0001"));
        assert_eq!(parent.parent_session_id, None);
        assert_eq!(parent.project_id.as_deref(), Some("prj_synth_0001"));
        assert_eq!(parent.agent_role.as_deref(), Some("build"));
        assert_eq!(parent.model_id.as_deref(), Some("example-model-alpha"));
        assert_eq!(parent.model_provider.as_deref(), Some("opencode-go"));
        assert_eq!(parent.input_tokens, Some(1200));
        assert_eq!(parent.duration_ms, Some(8000));
        assert_eq!(parent.estimated_cost_nanos, Some(386_400));

        let child = usage_of(&batch.events[1]);
        assert_eq!(
            child.parent_session_id.as_deref(),
            Some("ses_synth_parent_0001")
        );
        assert_eq!(child.input_tokens, Some(1500));
        assert_eq!(child.cache_read_tokens, Some(900));
        assert_eq!(child.duration_ms, Some(2200));

        // The `part` canary must never surface in events or diagnostics.
        let serialized = serde_json::to_string(&batch.events).unwrap();
        let diag_serialized = serde_json::to_string(&batch.diagnostics).unwrap();
        assert!(!serialized.contains("UMR_PROMPT_CANARY_SYNTHETIC"));
        assert!(!serialized.contains("part content"));
        assert!(!diag_serialized.contains("UMR_PROMPT_CANARY_SYNTHETIC"));

        // Direct SQLite parse and import_from_path match import_in.
        let direct = parse_sqlite(&db_path);
        assert_eq!(direct.events.len(), 2);
        let from_path = import_from_path(&db_path).unwrap();
        assert_eq!(from_path.events.len(), 2);

        // Since/limit filters through AgentUsageAdapter::import.
        let adapter = OpencodeUsageAdapter;
        let limited = adapter
            .import(&ImportContext {
                home: home.path().to_path_buf(),
                since: Some(epoch_ms_to_rfc3339(1766134860000i64).unwrap()),
                dry_run: true,
                limit: Some(1),
            })
            .unwrap();
        assert_eq!(limited.events.len(), 1);
        assert_eq!(
            usage_of(&limited.events[0]).session_id.as_deref(),
            Some("ses_synth_child_0001")
        );
    }

    #[test]
    fn sqlite_errors_and_missing_table_become_diagnostics_not_panics() {
        let home = TempHome::new("opencode-bad-sqlite");
        let bad = home.create_file(".local/share/opencode/opencode.db", "not a sqlite file");
        let outcome = parse_sqlite(&bad);
        assert!(outcome.events.is_empty());
        assert!(outcome.malformed >= 1);
        assert!(!outcome.diagnostics.is_empty());
        // Health reflects the degraded error count without echoing content.
        let health = outcome.health(ADAPTER_ID, SHARED_SCHEMA_VERSION, "2026-12-20T12:00:00Z");
        assert_eq!(health.error_count, outcome.malformed as u64);
        assert_eq!(health.status.as_deref(), Some("degraded"));
        assert!(!health
            .last_error
            .unwrap_or_default()
            .contains("not a sqlite"));

        // Empty-but-valid database missing both tables: diagnostics + no panic.
        let empty_home = TempHome::new("opencode-empty-sqlite");
        let empty_db = empty_home.path().join(".local/share/opencode/opencode.db");
        std::fs::create_dir_all(empty_db.parent().unwrap()).unwrap();
        Connection::open(&empty_db).unwrap();
        let outcome = parse_sqlite(&empty_db);
        assert!(outcome.events.is_empty());
        assert!(outcome.malformed >= 2);
        assert!(outcome
            .diagnostics
            .iter()
            .any(|d| d.message.contains("session table unavailable")));
        assert!(outcome
            .diagnostics
            .iter()
            .any(|d| d.message.contains("message table unavailable")));
    }

    #[test]
    fn schema_drift_fixture_keeps_nulls_and_lowers_capabilities() {
        let outcome = parse_text(&fixture_text("opencode_schema_drift.json"));
        assert_eq!(outcome.events.len(), 1, "events: {:#?}", outcome.events);
        assert_eq!(outcome.skipped, 1, "user message skipped");
        assert_eq!(outcome.malformed, 0);

        let event = &outcome.events[0];
        event.validate().unwrap();
        let usage = usage_of(event);
        usage.validate().unwrap();

        assert_eq!(
            usage.idempotency_key.as_deref(),
            Some("opencode:msg_synth_drift_a1")
        );
        assert_eq!(usage.session_id.as_deref(), Some("ses_synth_drift_0001"));
        assert_eq!(usage.project_id.as_deref(), Some("prj_synth_0001"));
        assert_eq!(usage.cwd.as_deref(), Some("/home/dev/demo-project"));
        // Session `model` arrived as a JSON string; parsed structurally.
        assert_eq!(usage.model_id.as_deref(), Some("example-model-alpha"));
        assert_eq!(usage.model_provider.as_deref(), Some("opencode-go"));
        assert_eq!(usage.agent_role.as_deref(), Some("build"));

        // Missing fields are null, never fabricated zeros.
        assert_eq!(usage.input_tokens, None);
        assert_eq!(usage.output_tokens, None);
        assert_eq!(usage.reasoning_tokens, None);
        assert_eq!(usage.cache_read_tokens, None);
        assert_eq!(usage.cache_write_tokens, None);
        assert_eq!(usage.duration_ms, None);
        assert_eq!(usage.ttft_ms, None);
        assert_eq!(usage.actual_cost_nanos, None);
        assert_eq!(usage.estimated_cost_nanos, None);
        assert_eq!(usage.currency, None);
        assert_eq!(usage.billing_source, BillingSource::Unknown);
        assert_eq!(usage.cost_provenance, CostProvenance::Unknown);
        assert_eq!(usage.cost_confidence, CostConfidence::Unknown);
        assert_eq!(usage.completeness, Completeness::Unknown);
        assert!(usage
            .usage_metadata_json
            .as_ref()
            .unwrap()
            .get("usage")
            .is_none());

        // Drift diagnostics + lowered capability declaration.
        assert!(outcome
            .diagnostics
            .iter()
            .any(|d| d.message.contains("schema drift")));
        assert!(outcome
            .diagnostics
            .iter()
            .any(|d| d.message.contains("message tokens missing")));
        assert!(outcome
            .diagnostics
            .iter()
            .any(|d| d.message.contains("message completion time missing")));

        let base = capabilities();
        assert_eq!(
            base.state(RequiredCapability::TokenUsage),
            CapabilityState::Supported
        );
        let degraded = capabilities_for_outcome(&outcome);
        degraded.validate().unwrap();
        assert_eq!(
            degraded.state(RequiredCapability::TokenUsage),
            CapabilityState::PartiallySupported
        );
        assert_eq!(degraded.tokens_input, CapabilityState::PartiallySupported);
        assert_eq!(degraded.tokens_output, CapabilityState::PartiallySupported);
        assert_eq!(degraded.cache_read, CapabilityState::PartiallySupported);
        assert_eq!(
            degraded.state(RequiredCapability::RequestLifecycle),
            CapabilityState::PartiallySupported
        );
    }

    #[test]
    fn explicit_zero_stays_zero_while_absent_fields_stay_null() {
        let zero = parse_json(&json!({
            "info": {
                "id": "ses_zero",
                "time": {"created": 1766136000000i64, "updated": 1766136001000i64},
                "location": {"directory": "/work/zero"}
            },
            "messages": [{
                "id": "msg_zero_a1",
                "type": "assistant",
                "time": {"created": 1766136000000i64, "completed": 1766136000100i64},
                "tokens": {"input": 0, "output": 0, "cache": {"read": 0, "write": 0}},
                "cost": 0.0
            }]
        }));
        assert_eq!(zero.events.len(), 1, "{:#?}", zero.diagnostics);
        let usage = usage_of(&zero.events[0]);
        assert_eq!(usage.input_tokens, Some(0));
        assert_eq!(usage.output_tokens, Some(0));
        assert_eq!(usage.reasoning_tokens, None);
        assert_eq!(usage.cache_read_tokens, Some(0));
        assert_eq!(usage.cache_write_tokens, Some(0));
        assert_eq!(usage.duration_ms, Some(100));
        assert_eq!(usage.estimated_cost_nanos, Some(0));
        assert_eq!(usage.actual_cost_nanos, None);
        assert_eq!(usage.currency.as_deref(), Some("USD"));
        assert_eq!(usage.completeness, Completeness::Complete);

        let sparse = parse_json(&json!({
            "sessions": [{
                "id": "ses_sparse",
                "directory": "/work/sparse",
                "time_created": 1766136100000i64
            }],
            "messages": [{
                "id": "msg_sparse_a1",
                "session_id": "ses_sparse",
                "data": {
                    "role": "assistant",
                    "time": {"created": 1766136100000i64}
                }
            }]
        }));
        assert_eq!(sparse.events.len(), 1, "{:#?}", sparse.diagnostics);
        let usage = usage_of(&sparse.events[0]);
        assert_eq!(usage.input_tokens, None);
        assert_eq!(usage.output_tokens, None);
        assert_eq!(usage.reasoning_tokens, None);
        assert_eq!(usage.cache_read_tokens, None);
        assert_eq!(usage.cache_write_tokens, None);
        assert_eq!(usage.duration_ms, None);
        assert_eq!(usage.estimated_cost_nanos, None);
        assert_eq!(usage.currency, None);
        assert_eq!(usage.completeness, Completeness::Unknown);
        // Missing project id falls back to session directory.
        assert_eq!(usage.project_id.as_deref(), Some("/work/sparse"));
    }

    #[test]
    fn session_total_fallback_when_no_assistant_messages() {
        let outcome = parse_json(&json!({
            "info": {
                "id": "ses_total_only",
                "projectID": "prj_total",
                "agent": "build",
                "model": {"id": "example-model-alpha", "providerID": "opencode-go"},
                "cost": 0.0001,
                "tokens": {"input": 10, "output": 20, "reasoning": 2, "cache": {"read": 5, "write": 0}},
                "time": {"created": 1766136200000i64, "updated": 1766136205000i64},
                "location": {"directory": "/work/total"}
            },
            "messages": [{
                "id": "msg_total_u1",
                "type": "user",
                "time": {"created": 1766136200000i64}
            }]
        }));
        assert_eq!(outcome.events.len(), 1, "{:#?}", outcome.diagnostics);
        assert_eq!(outcome.skipped, 1);
        let usage = usage_of(&outcome.events[0]);
        assert_eq!(
            usage.idempotency_key.as_deref(),
            Some("opencode:ses_total_only:session-total")
        );
        assert_eq!(usage.session_id.as_deref(), Some("ses_total_only"));
        assert_eq!(usage.input_tokens, Some(10));
        assert_eq!(usage.output_tokens, Some(20));
        assert_eq!(usage.reasoning_tokens, Some(2));
        assert_eq!(usage.cache_read_tokens, Some(5));
        assert_eq!(usage.cache_write_tokens, Some(0));
        assert_eq!(usage.estimated_cost_nanos, Some(100_000));
        assert_eq!(usage.agent_role.as_deref(), Some("build"));
        assert_eq!(usage.completeness, Completeness::Complete);
        assert_eq!(
            usage.usage_metadata_json.as_ref().unwrap()["kind"],
            "session_total"
        );
    }

    #[test]
    fn multi_project_concurrent_and_nested_child_sessions_attribute_separately() {
        let outcome = parse_json(&json!({
            "sessions": [
                {
                    "id": "ses_a_parent",
                    "project_id": "prj_a",
                    "directory": "/work/a",
                    "agent": "build",
                    "model": "{\"id\":\"model-a\",\"providerID\":\"provider-a\"}",
                    "tokens_input": 100, "tokens_output": 10,
                    "cost": 0.01,
                    "time_created": 1766136300000i64, "time_updated": 1766136305000i64
                },
                {
                    "id": "ses_a_child",
                    "project_id": "prj_a",
                    "parent_id": "ses_a_parent",
                    "directory": "/work/a",
                    "agent": "explore",
                    "time_created": 1766136301000i64, "time_updated": 1766136304000i64
                },
                {
                    "id": "ses_b",
                    "project_id": "prj_b",
                    "directory": "/work/b",
                    "agent": "build",
                    "model": "plain-model",
                    "time_created": 1766136400000i64, "time_updated": 1766136401000i64
                }
            ],
            "messages": [
                {
                    "id": "msg_a_pa1", "session_id": "ses_a_parent",
                    "data": {
                        "role": "assistant", "agent": "build",
                        "path": {"cwd": "/work/a"},
                        "modelID": "model-a", "providerID": "provider-a",
                        "cost": 0.01,
                        "tokens": {"input": 100, "output": 10, "cache": {"read": 0, "write": 0}},
                        "time": {"created": 1766136300000i64, "completed": 1766136300500i64},
                        "finish": "stop"
                    }
                },
                {
                    "id": "msg_a_ca1", "session_id": "ses_a_child",
                    "data": {
                        "role": "assistant", "agent": "explore",
                        "path": {"cwd": "/work/a"},
                        "cost": 0.002,
                        "tokens": {"input": 20, "output": 5},
                        "time": {"created": 1766136301000i64, "completed": 1766136301400i64},
                        "finish": "stop"
                    }
                },
                {
                    "id": "msg_b_a1", "session_id": "ses_b",
                    "data": {
                        "role": "assistant", "agent": "build",
                        "modelID": "plain-model", "providerID": "provider-b",
                        "path": {"cwd": "/work/b"},
                        "cost": 0.003,
                        "tokens": {"input": 30, "output": 7},
                        "time": {"created": 1766136400000i64, "completed": 1766136400100i64},
                        "finish": "stop"
                    }
                }
            ]
        }));
        assert_eq!(outcome.events.len(), 3, "{:#?}", outcome.diagnostics);
        let events: Vec<&UsageEvent> = outcome.events.iter().map(usage_of).collect();
        assert_eq!(events[0].project_id.as_deref(), Some("prj_a"));
        assert_eq!(events[0].cwd.as_deref(), Some("/work/a"));
        assert_eq!(events[0].parent_session_id, None);
        assert_eq!(events[0].provider_id.as_deref(), Some("provider-a"));
        assert_eq!(events[1].parent_session_id.as_deref(), Some("ses_a_parent"));
        assert_eq!(events[1].project_id.as_deref(), Some("prj_a"));
        assert_eq!(events[2].session_id.as_deref(), Some("ses_b"));
        assert_eq!(events[2].project_id.as_deref(), Some("prj_b"));
        assert_eq!(events[2].cwd.as_deref(), Some("/work/b"));
        assert_eq!(events[2].parent_session_id, None);
        // Plain model string from the session row is used when message omits it.
        assert_eq!(events[2].model_id.as_deref(), Some("plain-model"));
        // Explicit zero cache values stay Some(0), omitted stay None.
        assert_eq!(events[0].cache_read_tokens, Some(0));
        assert_eq!(events[1].cache_read_tokens, None);
        // No events share an idempotency key.
        let mut keys = BTreeSet::new();
        for event in &outcome.events {
            assert!(keys.insert(event.idempotency_key.clone().unwrap()));
        }
    }

    #[test]
    fn malformed_and_unrecognized_input_never_panics() {
        let empty = parse_text("");
        assert_eq!(empty, ParseOutcome::default());
        let garbage = parse_text("not json\n\n{\"info\":");
        assert!(garbage.events.is_empty());
        assert_eq!(garbage.malformed, 1);
        assert_eq!(garbage.diagnostics.len(), 1);

        let array = parse_json(&json!([1, 2, 3]));
        assert!(array.events.is_empty());
        assert_eq!(array.malformed, 1);

        let unknown_shape = parse_json(&json!({"hello": "world"}));
        assert!(unknown_shape.events.is_empty());
        assert_eq!(unknown_shape.malformed, 1);
        assert!(unknown_shape.diagnostics[0]
            .message
            .contains("unrecognized OpenCode JSON shape"));

        // Assistant message with unparseable timestamp is malformed, not panic.
        let bad_ts = parse_json(&json!({
            "info": {"id": "ses_bad", "time": {"created": 1766136000000i64}},
            "messages": [{
                "id": "msg_bad_a1",
                "type": "assistant",
                "time": {},
                "tokens": {"input": 1},
                "cost": 0.0
            }]
        }));
        assert!(bad_ts.events.is_empty());
        assert_eq!(bad_ts.malformed, 1);

        // Rows message with invalid `data` string is malformed.
        let bad_data = parse_json(&json!({
            "sessions": [{"id": "ses_x", "time_created": 1766136000000i64}],
            "messages": [{"id": "m1", "session_id": "ses_x", "data": "not json"}]
        }));
        assert!(bad_data.events.is_empty());
        assert_eq!(bad_data.malformed, 1);
    }

    #[test]
    fn reimport_is_idempotent_and_prepares_for_ingest() {
        for fixture in [
            "opencode_export.json",
            "opencode_session_rows.json",
            "opencode_schema_drift.json",
        ] {
            let text = fixture_text(fixture);
            let first = parse_text(&text);
            let second = parse_text(&text);
            assert_eq!(first, second, "{fixture}: re-parse must be identical");
            let mut keys = BTreeSet::new();
            for event in &first.events {
                let key = event
                    .idempotency_key
                    .clone()
                    .expect("explicit idempotency key");
                assert!(keys.insert(key.clone()), "{fixture}: duplicate key {key}");
                assert!(key.len() <= 512);
                assert!(key.starts_with("opencode:"));
                let prepared =
                    prepare_integration_event(event.clone()).expect("prepares for ingest");
                assert_eq!(prepared.idempotency_key(), key);
            }
        }
    }

    #[test]
    fn canary_prompt_and_parts_content_never_appears() {
        let canaries = [
            "UMR_PROMPT_CANARY_SYNTHETIC",
            "Synthetic prompt",
            "Synthetic assistant content",
            "Synthetic child session",
            "Synthetic parent session",
            "Synthetic user turn",
            "title synthetic",
            "part content",
            "Synthetic prompt summary",
        ];
        for fixture in [
            "opencode_export.json",
            "opencode_session_rows.json",
            "opencode_schema_drift.json",
        ] {
            let outcome = parse_text(&fixture_text(fixture));
            let serialized = serde_json::to_string(&outcome.events).unwrap();
            let diagnostics = serde_json::to_string(&outcome.diagnostics).unwrap();
            for canary in canaries {
                assert!(
                    !serialized.contains(canary),
                    "{fixture}: canary {canary} leaked into events"
                );
                assert!(
                    !diagnostics.contains(canary),
                    "{fixture}: canary {canary} leaked into diagnostics"
                );
            }
            for forbidden in [
                "\"content\"",
                "\"parts\"",
                "\"text\"",
                "\"summary\"",
                "\"title\"",
            ] {
                assert!(
                    !serialized.contains(forbidden),
                    "{fixture}: forbidden key {forbidden} present"
                );
            }
        }
    }

    #[test]
    fn detect_absent_home_is_no_data_and_capabilities_declared() {
        let home = TempHome::new("opencode-absent");
        let detection = detect_in(home.path());
        assert_eq!(detection.status, DetectionStatus::NoData);
        assert_eq!(detection.adapter_id, ADAPTER_ID);
        assert!(detection.source_path.is_none());
        assert!(detection.detail.is_some());
        let adapter = OpencodeUsageAdapter;
        assert_eq!(adapter.detect(home.path()).status, DetectionStatus::NoData);

        let batch = import_in(home.path()).unwrap();
        assert!(batch.events.is_empty());
        assert!(!batch.diagnostics.is_empty());

        // Directory exists but has only a credential file -> NoData.
        let empty_home = TempHome::new("opencode-creds-only");
        empty_home.create_file(".local/share/opencode/auth.json", "{}");
        let detection = detect_in(empty_home.path());
        assert_eq!(detection.status, DetectionStatus::NoData);
        assert!(detection.detail.unwrap().contains("no OpenCode SQLite"));

        let caps = capabilities();
        assert!(caps.validate().is_ok());
        for required in RequiredCapability::ALL {
            assert!(
                caps.required.contains_key(&required),
                "missing {}",
                required.as_str()
            );
        }
        assert_eq!(
            caps.state(RequiredCapability::TokenUsage),
            CapabilityState::Supported
        );
        assert_eq!(caps.tokens_input, CapabilityState::Supported);
        assert_eq!(caps.tokens_output, CapabilityState::Supported);
        assert_eq!(caps.tokens_reasoning, CapabilityState::Supported);
        assert_eq!(caps.cache_read, CapabilityState::Supported);
        assert_eq!(caps.cache_write, CapabilityState::Supported);
        assert_eq!(caps.cost_actual, CapabilityState::PartiallySupported);
        assert_eq!(caps.cost_estimated, CapabilityState::PartiallySupported);
        assert!(caps.historical_import);
        assert!(!caps.live_events);

        let compat = compatibility();
        assert!(compat.validate().is_ok());
        assert_eq!(compat.agent_id, "opencode");
        assert_eq!(compat.integration_status, IntegrationStatus::Experimental);
        assert!(!compat.docs_links.is_empty());
        assert!(compat.last_verified.is_some());

        assert_eq!(IntegrationAdapter::adapter_id(&adapter), "opencode");
        assert_eq!(IntegrationAdapter::display_name(&adapter), "OpenCode");
        assert_eq!(
            IntegrationAdapter::schema_version(&adapter),
            SHARED_SCHEMA_VERSION
        );
        assert_eq!(
            SessionLogImporter::schema_version(&adapter),
            SHARED_SCHEMA_VERSION
        );
        assert_eq!(
            AgentUsageAdapter::supported_formats(&adapter),
            SOURCE_FORMATS
        );
        assert_eq!(
            IntegrationAdapter::health(&adapter).schema_version,
            SHARED_SCHEMA_VERSION
        );
        assert!(IntegrationAdapter::capabilities(&adapter)
            .validate()
            .is_ok());
        assert!(SessionLogImporter::capabilities(&adapter)
            .validate()
            .is_ok());
    }

    #[test]
    fn detect_and_import_temp_home_with_export_json() {
        let home = TempHome::new("opencode-export-home");
        let export = fixture_text("opencode_export.json");
        let path = home.create_file(".local/share/opencode/export.json", &export);
        let detection = detect_in(home.path());
        assert_eq!(detection.status, DetectionStatus::Available);
        assert_eq!(
            detection.source_path.as_deref(),
            Some(path.to_string_lossy().as_ref())
        );

        let batch = import_in(home.path()).unwrap();
        assert_eq!(batch.events.len(), 1);
        assert_eq!(
            usage_of(&batch.events[0]).idempotency_key.as_deref(),
            Some("opencode:msg_synth_a1")
        );

        // import_from_path supports the export file and the parent directory.
        assert_eq!(import_from_path(&path).unwrap().events.len(), 1);
        assert_eq!(
            import_from_path(&home.path().join(".local/share/opencode"))
                .unwrap()
                .events
                .len(),
            1
        );

        // SessionLogImporter::parse_session_log matches parse_text.
        let adapter = OpencodeUsageAdapter;
        let parsed = adapter
            .parse_session_log(&SessionLogInput::new(export))
            .unwrap();
        assert_eq!(parsed.events.len(), 1);
    }

    #[test]
    fn explicit_provider_reported_cost_upgrades_to_actual() {
        let outcome = parse_json(&json!({
            "sessions": [{
                "id": "ses_actual",
                "project_id": "prj_actual",
                "directory": "/work/actual",
                "version": "1.18.21",
                "time_created": 1766136500000i64
            }],
            "messages": [{
                "id": "msg_actual_a1",
                "session_id": "ses_actual",
                "data": {
                    "role": "assistant",
                    "agent": "build",
                    "modelID": "example-model-beta",
                    "providerID": "openrouter",
                    "path": {"cwd": "/work/actual"},
                    "cost": 0.0006504,
                    "totalFromProvider": true,
                    "billingSource": "pay_as_you_go",
                    "tokens": {"input": 10, "output": 20, "reasoning": 0, "cache": {"read": 0, "write": 0}},
                    "time": {"created": 1766136500000i64, "completed": 1766136501000i64},
                    "finish": "stop"
                }
            }]
        }));
        assert_eq!(outcome.events.len(), 1, "{:#?}", outcome.diagnostics);
        let usage = usage_of(&outcome.events[0]);
        assert_eq!(usage.actual_cost_nanos, Some(650_400));
        assert_eq!(usage.estimated_cost_nanos, Some(650_400));
        assert_eq!(usage.currency.as_deref(), Some("USD"));
        assert_eq!(usage.billing_source, BillingSource::PayAsYouGo);
        assert_eq!(
            usage.cost_provenance,
            CostProvenance::ProviderReportedActual
        );
        assert_eq!(usage.cost_confidence, CostConfidence::High);
        assert_eq!(usage.completeness, Completeness::Complete);
        assert_eq!(usage.agent_version.as_deref(), Some("1.18.21"));
    }
}
