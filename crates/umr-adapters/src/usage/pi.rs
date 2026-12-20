//! Pi v3 session JSONL usage importer (Inc-3a, tickets USAGE-3.1/3.2).
//!
//! Pure parser [`parse_text`] over Pi `session-format` v3 JSONL plus a thin
//! filesystem wrapper ([`import_from_path`] / [`import_in`] / [`detect_in`]).
//!
//! ## What is read (structural only)
//!
//! Pi v3 sessions live under `~/.pi/agent/sessions/<cwd-encoded>/<file>.jsonl`
//! (subagent children under `<cwd-encoded>/<parent-session-id>/<file>.jsonl`).
//! Each line is one JSON entry with `type` (`session`, `model_change`,
//! `session_info`, `message`, `usage`, `branch_summary`, `compaction`, `custom`,
//! …). Only structural fields are mapped:
//!
//! * `session` header: `id` → `session_id`, `cwd` → `cwd`/`project_id`,
//!   `parentSession` path → `parent_session_id` (last `_`-delimited stem
//!   segment, matching the Pi extension), `version` consumed as format check.
//! * `model_change`: updates the ambient `(provider, model)` context inherited
//!   by later entries that omit their own.
//! * `message` with `role: "assistant"`: one `UsageEvent` per line carrying
//!   `message.usage`; `message.content` is never read. Assistant messages
//!   without `usage` are skipped and diagnosed (not malformed).
//! * `usage` entries (`kind` such as `cache_warm` or `subagent`, or any future
//!   kind): one `UsageEvent` with `usage_metadata_json.kind`. Unknown kinds
//!   are still normal usage.
//! * `branch_summary` / `compaction`: emitted iff they carry a `usage` object;
//!   `summary`/`firstKeptEntryId` text is never read.
//! * `custom` `subagents:record`: `data.{id,type}` → `agent_instance_id` /
//!   `agent_role` when its `sessionFile` refers to this session (`description`
//!   is never read).
//!
//! ## Mapping rules
//!
//! * **Tokens** (`usage.{input,output,reasoning,cacheRead,cacheWrite}`) are
//!   null-preserving: absent → `None`; explicit `0` stays `Some(0)`.
//! * **Cost** (`usage.cost.{total,totalFromProvider}`):
//!   * `totalFromProvider == true` → provider-reported actual:
//!     `actual_cost_nanos = estimated_cost_nanos = round(total * 1e9)`,
//!     `currency = "USD"`, `cost_provenance = provider_reported_actual`,
//!     `cost_confidence = high`, `billing_source = pay_as_you_go` (or an
//!     explicit source).
//!   * `totalFromProvider == false` or absent → catalog estimate only:
//!     `estimated_cost_nanos`, `currency = "USD"`,
//!     `cost_provenance = catalog_estimate`, `cost_confidence = medium`,
//!     `actual_cost_nanos = None`; `billing_source` is `free_tier` for known
//!     local providers else `unknown` (or an explicit source).
//!   * no cost object → all cost/currency fields `None`, provenance
//!     `unknown`; local providers report `billing_source = free_tier`.
//! * **Completeness**: from `stopReason` (`aborted`/`interrupted` →
//!   `interrupted`, `error`/`pending`/`deferred` → `partial`, otherwise
//!   `complete` when usage is present). Usage/branch/compaction entries are
//!   `complete` when their usage object is non-empty.
//! * **Timestamps**: entry top-level `timestamp` (RFC3339 UTC preserved
//!   verbatim) or fallback `message.timestamp` epoch ms. A usage-bearing entry
//!   with no valid timestamp is skipped as *malformed*.
//! * **Malformed lines**: invalid JSON / truncated lines / non-object lines
//!   are counted in `malformed`, diagnosed by line number only (never echoing
//!   source text), and never abort the parse.
//!
//! ## Idempotency fingerprint
//!
//! * Assistant messages use the **shared Pi extension fingerprint**
//!   (`extensions/pi/umr-usage-telemetry/src/fingerprint.js`,
//!   [`assistant_fingerprint_key`]): key `pi:<session_id>:<sha256[:32]>` where
//!   the digest is over the compact key-sorted JSON of
//!   `{v:1, adapter:"pi", kind:"assistant_message", session_id,
//!   parent_session_id, agent_instance_id:"", agent_role:"", timestamp_ms,
//!   model_identifier, model_provider, response_id, source_entry_id:""}`.
//!   This makes a live `message_end` event (adapter `pi-extension`) dedupe to
//!   the same record as the JSONL import (T-PI-06). `model_identifier` is
//!   `responseModel ?? model`, `model_provider` is the raw message `provider`,
//!   `timestamp_ms` is `message.timestamp` (ms).
//! * Other entries (usage entries, `branch_summary`, `compaction`) use
//!   `pi:<session_id>:<entry_id>` ([`entry_idempotency_key`]), matching the
//!   canonical plan convention (`pi:<session_id>:<entry_id>`; subagent events
//!   use the child session id). Entries without an `id` fall back to
//!   `<entry_type>-<line_no>` so keys stay deterministic on append-only reads.
//!
//! Note: `example_usage_event.json` illustrates the entry-id form
//! `pi:<session>:<entry_id>` and the source-format tag
//! `adapter_schema_version`, while the extension emitter (already landed in
//! Inc-3b) computes the structural fingerprint above. The importer adopts the
//! extension fingerprint for assistant messages and keeps the source-format tag
//! `pi-session-jsonl-v3` (fixture/storage convention).
//!
//! ## Subagent attribution
//!
//! `parent_session_id` comes from the child header `parentSession` path (or,
//! when absent, from the `<cwd-encoded>/<parent-session-id>/<child>.jsonl`
//! folder layout when importing from the filesystem). `agent_instance_id` /
//! `agent_role` come only from a matching `custom` `subagents:record` entry;
//! when neither exists they stay `null` — never fabricated.

use std::path::Path;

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
    is_valid_rfc3339_utc, parse_rfc3339_utc_epoch_secs, BillingSource, Completeness,
    CostConfidence, CostProvenance, IntegrationEvent, UsageEvent,
};
use umr_usage::health::AdapterHealth;
use umr_usage::UsageError;

use super::{
    base_compatibility_record, collect_jsonl_files, entry_idempotency_key, epoch_ms_to_rfc3339,
    json_bool, json_f64, json_u64, json_u64_alias, looks_like_session_id, major_units_to_nanos,
    non_empty_string, normalize_timestamp, sanitize_structural, stable_json_sha256_hex,
    structural_object, ParseOutcome, PI_SCHEMA_VERSION,
};

/// Stable adapter id.
pub const ADAPTER_ID: &str = "pi";
/// Human-readable adapter name.
pub const DISPLAY_NAME: &str = "Pi";
/// Adapter implementation version.
pub const ADAPTER_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Supported source format / adapter schema tag.
pub const SOURCE_FORMAT: &str = PI_SCHEMA_VERSION;

/// Pi v3 session JSONL agent usage adapter.
#[derive(Debug, Default, Clone, Copy)]
pub struct PiUsageAdapter;

/// Stable adapter id (free-function form used by all usage modules).
pub fn adapter_id() -> &'static str {
    ADAPTER_ID
}

/// Pi v3 JSONL pure parser: text → events + skipped/malformed counts +
/// diagnostics. Never touches the filesystem or environment and never panics
/// on malformed text.
pub fn parse_text(text: &str) -> ParseOutcome {
    parse_text_with_hint(text, &ParseHint::default())
}

/// Pi capability declaration (explicit state for all 13 required capabilities
/// plus usage fine-grained flags).
pub fn capabilities() -> AdapterCapabilities {
    use CapabilityState::{NotSupported, PartiallySupported, Supported, Unknown};
    let mut caps = AdapterCapabilities::default();
    caps.required
        .insert(RequiredCapability::AgentIdentification, Supported);
    // Pi's CLI version is not present in the v3 session header (only the
    // extension context may supply it).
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
    // Per-entry request/response with stopReason/durationMs, no explicit start.
    caps.required
        .insert(RequiredCapability::RequestLifecycle, PartiallySupported);
    caps.required
        .insert(RequiredCapability::TokenUsage, Supported);
    // Cost is actual (totalFromProvider) or catalog estimate with provenance.
    caps.required
        .insert(RequiredCapability::CostMetadata, PartiallySupported);
    // toolResult/tool entries exist in JSONL but the inference parser does not
    // emit tool lifecycle envelopes.
    caps.required
        .insert(RequiredCapability::ToolExecutionEvents, PartiallySupported);
    caps.required
        .insert(RequiredCapability::SubagentRelationships, Supported);
    // No task/outcome field in Pi session logs.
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
    caps.ttft = Unknown;
    caps.task_id = NotSupported;
    caps.historical_import = true;
    caps.live_events = true;
    caps.completed()
}

/// Pi compatibility row based on the shared default registry, promoted to
/// `Experimental` because fixture-driven import is implemented.
pub fn compatibility() -> CompatibilityRecord {
    let mut record = base_compatibility_record(ADAPTER_ID);
    record.integration_status = IntegrationStatus::Experimental;
    record
}

/// Read-only detection over an explicit home: Pi session data exists iff
/// `<home>/.pi/agent/sessions` contains at least one `.jsonl` file.
pub fn detect_in(home: &Path) -> AdapterDetection {
    let sessions_root = home.join(".pi").join("agent").join("sessions");
    if !sessions_root.is_dir() {
        return AdapterDetection::no_data(ADAPTER_ID, "~/.pi/agent/sessions not found");
    }
    match collect_jsonl_files(&sessions_root) {
        Ok(files) if !files.is_empty() => {
            AdapterDetection::available(ADAPTER_ID, sessions_root.to_string_lossy().into_owned())
        }
        Ok(_) => AdapterDetection::no_data(
            ADAPTER_ID,
            "no Pi session JSONL files under ~/.pi/agent/sessions",
        ),
        Err(err) => AdapterDetection::no_data(
            ADAPTER_ID,
            format!("cannot read ~/.pi/agent/sessions: {err}"),
        ),
    }
}

/// Import Pi session JSONL from a file or directory tree (recursive `.jsonl`
/// discovery, deterministic sorted order).
pub fn import_from_path(path: &Path) -> Result<ImportBatch, UsageError> {
    if path.is_file() {
        return import_file(path);
    }
    if path.is_dir() {
        let files = collect_jsonl_files(path)
            .map_err(|err| UsageError::Io(format!("cannot read Pi session directory: {err}")))?;
        let mut batch = ImportBatch::default();
        for file in files {
            let one = import_file(&file)?;
            batch.events.extend(one.events);
            batch.diagnostics.extend(one.diagnostics);
            batch.skipped += one.skipped;
        }
        return Ok(batch);
    }
    Ok(ImportBatch {
        diagnostics: vec![ParseDiagnostic {
            line: None,
            message: "Pi session path not found".to_string(),
        }],
        ..ImportBatch::default()
    })
}

/// Import Pi session JSONL under an explicit home (`<home>/.pi/agent/sessions`).
pub fn import_in(home: &Path) -> Result<ImportBatch, UsageError> {
    let sessions_root = home.join(".pi").join("agent").join("sessions");
    if !sessions_root.is_dir() {
        return Ok(ImportBatch {
            diagnostics: vec![ParseDiagnostic {
                line: None,
                message: "no Pi session data under ~/.pi/agent/sessions".to_string(),
            }],
            ..ImportBatch::default()
        });
    }
    import_from_path(&sessions_root)
}

fn import_file(path: &Path) -> Result<ImportBatch, UsageError> {
    let text = std::fs::read_to_string(path)
        .map_err(|err| UsageError::Io(format!("cannot read Pi session file: {err}")))?;
    let hint = hint_from_path(path);
    let outcome = parse_text_with_hint(&text, &hint);
    Ok(ImportBatch {
        events: outcome.events,
        diagnostics: outcome.diagnostics,
        skipped: outcome.skipped + outcome.malformed,
    })
}

impl IntegrationAdapter for PiUsageAdapter {
    fn adapter_id(&self) -> &str {
        ADAPTER_ID
    }

    fn display_name(&self) -> &str {
        DISPLAY_NAME
    }

    fn schema_version(&self) -> &str {
        PI_SCHEMA_VERSION
    }

    fn integration_methods(&self) -> &[umr_usage::capability::IntegrationMethod] {
        const METHODS: [umr_usage::capability::IntegrationMethod; 3] = [
            umr_usage::capability::IntegrationMethod::NativeExtension,
            umr_usage::capability::IntegrationMethod::LifecycleHooks,
            umr_usage::capability::IntegrationMethod::StructuredSessionLog,
        ];
        &METHODS
    }

    fn capabilities(&self) -> AdapterCapabilities {
        capabilities()
    }

    fn compatibility(&self) -> CompatibilityRecord {
        compatibility()
    }

    fn health(&self) -> AdapterHealth {
        AdapterHealth::new(ADAPTER_ID, PI_SCHEMA_VERSION)
    }

    fn detect(&self, home: &Path) -> AdapterDetection {
        detect_in(home)
    }
}

impl SessionLogImporter for PiUsageAdapter {
    fn parse_session_log(&self, input: &SessionLogInput) -> Result<ParsedEvents, UsageError> {
        let hint = hint_from_source_name(input.source_name.as_deref());
        Ok(parse_text_with_hint(&input.content, &hint).into_parsed_events())
    }

    fn schema_version(&self) -> &str {
        PI_SCHEMA_VERSION
    }

    fn capabilities(&self) -> AdapterCapabilities {
        capabilities()
    }
}

impl AgentUsageAdapter for PiUsageAdapter {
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
        const FORMATS: [&str; 1] = [SOURCE_FORMAT];
        &FORMATS
    }
}

// ---------------------------------------------------------------------------
// Parse hints (pure parser input, no ambient fs/env reads)
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone)]
struct ParseHint {
    /// File name for diagnostics (never source text).
    source_name: Option<String>,
    /// Parent session id derived from the folder layout by the fs wrapper.
    parent_session_hint: Option<String>,
}

fn hint_from_source_name(source_name: Option<&str>) -> ParseHint {
    let Some(name) = source_name.map(str::trim).filter(|s| !s.is_empty()) else {
        return ParseHint::default();
    };
    let path = Path::new(name);
    ParseHint {
        source_name: path
            .file_name()
            .and_then(|s| s.to_str())
            .map(str::to_string)
            .or_else(|| Some(name.to_string())),
        parent_session_hint: parent_session_hint_from_path(path),
    }
}

fn hint_from_path(path: &Path) -> ParseHint {
    ParseHint {
        source_name: path
            .file_name()
            .and_then(|s| s.to_str())
            .map(str::to_string)
            .or_else(|| path.to_str().map(str::to_string)),
        parent_session_hint: parent_session_hint_from_path(path),
    }
}

/// `<...>/sessions/<cwd-encoded>/<parent-session-id>/<child>.jsonl` → parent
/// session id from the immediate parent folder when it is under a `sessions`
/// directory and looks like a session id (not a `--cwd--` encoded folder).
fn parent_session_hint_from_path(path: &Path) -> Option<String> {
    let parent = path.parent()?;
    let dir_name = parent.file_name()?.to_str()?;
    if !looks_like_session_id(dir_name) {
        return None;
    }
    let under_sessions = path
        .components()
        .any(|c| c.as_os_str().to_str() == Some("sessions"));
    if !under_sessions {
        return None;
    }
    Some(dir_name.to_string())
}

// ---------------------------------------------------------------------------
// Parser internals
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone)]
struct SessionContext {
    session_id: Option<String>,
    cwd: Option<String>,
    parent_session_id: Option<String>,
    agent_instance_id: Option<String>,
    agent_role: Option<String>,
}

enum EntryError {
    /// Valid line intentionally ignored, optional diagnostic message.
    Skip(Option<String>),
    /// Unusable usage-bearing line (counted in `malformed` + diagnosed).
    Malformed(String),
}

fn parse_text_with_hint(text: &str, hint: &ParseHint) -> ParseOutcome {
    let source = hint.source_name.as_deref();
    let mut parsed_lines: Vec<(usize, Value)> = Vec::new();
    let mut skipped = 0usize;
    let mut malformed = 0usize;
    let mut diagnostics: Vec<ParseDiagnostic> = Vec::new();

    for (idx, raw) in text.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(trimmed) {
            Ok(value) if value.is_object() => parsed_lines.push((line_no, value)),
            Ok(_) => {
                malformed += 1;
                diagnostics.push(make_diag(source, line_no, "non-object JSON line skipped"));
            }
            Err(_) => {
                // Never echo the raw line: it may contain prompt canary text.
                malformed += 1;
                diagnostics.push(make_diag(source, line_no, "invalid JSON line skipped"));
            }
        }
    }

    let ctx = build_context(&parsed_lines, hint);

    let mut events: Vec<IntegrationEvent> = Vec::new();
    let mut current_provider: Option<String> = None;
    let mut current_model: Option<String> = None;

    for (line_no, value) in &parsed_lines {
        let entry_type = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        match entry_type {
            "session" | "session_info" | "custom" => {
                // Header/info/subagent-record lines are context, never events.
                // `custom` data (including `description`) is never stored here.
                skipped += 1;
            }
            "model_change" => {
                if let Some(provider) = non_empty_string(value.get("provider")) {
                    current_provider = Some(provider);
                }
                if let Some(model) =
                    non_empty_string(first_value(value, &["modelId", "model_id", "model"]))
                {
                    current_model = Some(model);
                }
                skipped += 1;
            }
            "message" => {
                let result = map_usage_entry(
                    *line_no,
                    value,
                    "message",
                    &ctx,
                    current_provider.as_deref(),
                    current_model.as_deref(),
                );
                apply_result(
                    result,
                    *line_no,
                    source,
                    &mut events,
                    &mut skipped,
                    &mut malformed,
                    &mut diagnostics,
                );
                // Only assistant messages update ambient model/provider context.
                if let Some(message) = value.get("message").filter(|v| v.is_object()) {
                    if message.get("role").and_then(Value::as_str) == Some("assistant") {
                        update_context(message, &mut current_provider, &mut current_model);
                    }
                }
            }
            "usage" | "branch_summary" | "compaction" => {
                let result = map_usage_entry(
                    *line_no,
                    value,
                    entry_type,
                    &ctx,
                    current_provider.as_deref(),
                    current_model.as_deref(),
                );
                let produced = result.is_ok();
                apply_result(
                    result,
                    *line_no,
                    source,
                    &mut events,
                    &mut skipped,
                    &mut malformed,
                    &mut diagnostics,
                );
                if produced {
                    update_context(value, &mut current_provider, &mut current_model);
                }
            }
            other => {
                skipped += 1;
                let label = sanitize_type_label(other);
                diagnostics.push(make_diag(
                    source,
                    *line_no,
                    format!("unknown entry type '{label}' skipped"),
                ));
            }
        }
    }

    diagnostics.sort_by_key(|d| d.line.unwrap_or(0));

    ParseOutcome::new(events, skipped, malformed, diagnostics)
}

fn apply_result(
    result: Result<IntegrationEvent, EntryError>,
    line_no: usize,
    source: Option<&str>,
    events: &mut Vec<IntegrationEvent>,
    skipped: &mut usize,
    malformed: &mut usize,
    diagnostics: &mut Vec<ParseDiagnostic>,
) {
    match result {
        Ok(event) => events.push(event),
        Err(EntryError::Skip(message)) => {
            *skipped += 1;
            if let Some(message) = message {
                diagnostics.push(make_diag(source, line_no, message));
            }
        }
        Err(EntryError::Malformed(message)) => {
            *malformed += 1;
            diagnostics.push(make_diag(source, line_no, message));
        }
    }
}

fn make_diag(source: Option<&str>, line_no: usize, message: impl Into<String>) -> ParseDiagnostic {
    let message = message.into();
    ParseDiagnostic {
        line: Some(line_no),
        message: match source {
            Some(source) => format!("{source}: {message}"),
            None => message,
        },
    }
}

fn build_context(parsed_lines: &[(usize, Value)], hint: &ParseHint) -> SessionContext {
    let mut ctx = SessionContext::default();
    if let Some((_, header)) = parsed_lines
        .iter()
        .find(|(_, value)| value.get("type").and_then(Value::as_str) == Some("session"))
    {
        ctx.session_id = non_empty_string(header.get("id"));
        ctx.cwd = non_empty_string(header.get("cwd"));
        let parent_raw =
            non_empty_string(first_value(header, &["parentSession", "parent_session"]));
        ctx.parent_session_id = parent_raw.as_deref().and_then(parse_parent_session_id);
    }
    if ctx.session_id.is_none() {
        ctx.session_id = hint
            .source_name
            .as_deref()
            .and_then(session_id_from_source_name);
    }
    if ctx.parent_session_id.is_none() {
        ctx.parent_session_id = hint.parent_session_hint.clone();
    }

    // Subagent attribution: a `custom` `subagents:record` whose `sessionFile`
    // refers to this session (or that carries no `sessionFile`) supplies
    // `agent_instance_id`/`agent_role`. `description` is never read.
    for (_, value) in parsed_lines {
        if value.get("type").and_then(Value::as_str) != Some("custom") {
            continue;
        }
        if non_empty_string(first_value(value, &["customType", "custom_type"])).as_deref()
            != Some("subagents:record")
        {
            continue;
        }
        let Some(data) = value.get("data").filter(|v| v.is_object()) else {
            continue;
        };
        let session_file = non_empty_string(first_value(data, &["sessionFile", "session_file"]));
        let matches = match (&session_file, &ctx.session_id) {
            (Some(file), Some(session_id)) => file.replace('\\', "/").contains(session_id.as_str()),
            (None, _) => true,
            (Some(_), None) => false,
        };
        if !matches {
            continue;
        }
        ctx.agent_instance_id = non_empty_string(data.get("id"));
        ctx.agent_role = non_empty_string(data.get("type"));
        break;
    }

    ctx
}

fn sanitize_type_label(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "<missing>".to_string();
    }
    let label: String = trimmed
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(48)
        .collect();
    if label.is_empty() {
        "<unknown>".to_string()
    } else {
        label
    }
}

fn first_value<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .find_map(|key| value.get(*key))
        .filter(|v| !v.is_null())
}

fn update_context(
    object: &Value,
    current_provider: &mut Option<String>,
    current_model: &mut Option<String>,
) {
    if let Some(provider) = non_empty_string(object.get("provider")) {
        *current_provider = Some(provider);
    }
    if let Some(model) = non_empty_string(first_value(object, &["model", "modelId", "model_id"])) {
        *current_model = Some(model);
    } else if let Some(model) =
        non_empty_string(first_value(object, &["responseModel", "response_model"]))
    {
        *current_model = Some(model);
    }
}

fn map_usage_entry(
    line_no: usize,
    value: &Value,
    entry_type: &str,
    ctx: &SessionContext,
    current_provider: Option<&str>,
    current_model: Option<&str>,
) -> Result<IntegrationEvent, EntryError> {
    // --- Locate the usage object and the (optional) assistant message object.
    let message_ref: Option<&Value>;
    let usage_ref: &Value;
    let kind: String;

    if entry_type == "message" {
        let Some(message) = value.get("message").filter(|v| v.is_object()) else {
            return Err(EntryError::Skip(Some(
                "message entry missing message object".to_string(),
            )));
        };
        if message.get("role").and_then(Value::as_str) != Some("assistant") {
            // User/system/tool messages carry no usage; never read content.
            return Err(EntryError::Skip(None));
        }
        let Some(usage) = message.get("usage").filter(|v| v.is_object()) else {
            return Err(EntryError::Skip(Some(
                "assistant message without usage skipped".to_string(),
            )));
        };
        message_ref = Some(message);
        usage_ref = usage;
        kind = "assistant_message".to_string();
    } else {
        let Some(usage) = value.get("usage").filter(|v| v.is_object()) else {
            return if entry_type == "usage" {
                Err(EntryError::Malformed(
                    "usage entry missing usage object".to_string(),
                ))
            } else {
                Err(EntryError::Skip(None))
            };
        };
        message_ref = None;
        usage_ref = usage;
        kind = if entry_type == "usage" {
            non_empty_string(value.get("kind"))
                .map(|k| sanitize_type_label(&k))
                .unwrap_or_else(|| "unknown".to_string())
        } else {
            entry_type.to_string()
        };
    }

    // --- Timestamp: entry top-level, then message.timestamp (epoch ms).
    let occurred_at = resolve_timestamp(value, message_ref).ok_or_else(|| {
        EntryError::Malformed("usage-bearing entry missing valid timestamp".to_string())
    })?;

    let entry_id = non_empty_string(value.get("id"));
    let source_obj = message_ref.unwrap_or(value);

    // --- Raw provider/model identifiers from this entry.
    let provider_raw = non_empty_string(source_obj.get("provider"));
    let model_requested_raw =
        non_empty_string(first_value(source_obj, &["model", "modelId", "model_id"]));
    let response_model_raw = non_empty_string(first_value(
        source_obj,
        &["responseModel", "response_model"],
    ));

    // --- Effective provider/model (entry value, else ambient context).
    let provider = provider_raw
        .clone()
        .or_else(|| current_provider.map(str::to_string));
    let model_identifier = response_model_raw
        .clone()
        .or_else(|| model_requested_raw.clone())
        .or_else(|| current_model.map(str::to_string));
    let model_id = model_requested_raw
        .clone()
        .or_else(|| response_model_raw.clone())
        .or_else(|| current_model.map(str::to_string));

    // --- Assistant-specific structural fields.
    let stop_reason =
        message_ref.and_then(|m| non_empty_string(first_value(m, &["stopReason", "stop_reason"])));
    let duration_ms =
        message_ref.and_then(|m| json_u64(first_value(m, &["durationMs", "duration_ms"])));
    let ttft_ms = message_ref
        .and_then(|m| json_u64(first_value(m, &["ttftMs", "ttft_ms"])))
        .or_else(|| json_u64(first_value(usage_ref, &["ttftMs", "ttft_ms"])));
    let thinking_level = message_ref
        .and_then(|m| non_empty_string(first_value(m, &["thinkingLevel", "thinking_level"])));
    let api = message_ref.and_then(|m| non_empty_string(m.get("api")));
    let response_id =
        message_ref.and_then(|m| non_empty_string(first_value(m, &["responseId", "response_id"])));

    // --- Null-preserving token mapping.
    let input_tokens = json_u64_alias(usage_ref, ["input", "input_tokens", "inputTokens"]);
    let output_tokens = json_u64_alias(usage_ref, ["output", "output_tokens", "outputTokens"]);
    let reasoning_tokens = json_u64_alias(usage_ref, ["reasoning", "reasoning_tokens"]);
    let cache_read_tokens = json_u64_alias(usage_ref, ["cacheRead", "cache_read"]);
    let cache_write_tokens = json_u64_alias(usage_ref, ["cacheWrite", "cache_write"]);
    let total_tokens = json_u64_alias(usage_ref, ["totalTokens", "total_tokens"]);

    // --- Cost classification (totalFromProvider → actual vs catalog estimate).
    let cost = map_cost(usage_ref, provider.as_deref());
    let total_from_provider = total_from_provider_flag(usage_ref);

    // --- Completeness.
    let completeness = if entry_type == "message" {
        completeness_for_message(message_ref, true)
    } else if usage_ref
        .as_object()
        .map(|map| !map.is_empty())
        .unwrap_or(false)
    {
        Completeness::Complete
    } else {
        Completeness::Unknown
    };

    // --- Structural metadata (only allow-listed keys; prompts never enter).
    let usage_struct = structural_usage(usage_ref);
    let cost_struct = structural_cost(usage_ref);
    let session_id = ctx.session_id.clone();
    let parent_session_id = ctx.parent_session_id.clone();
    let cwd = ctx.cwd.clone();

    let usage_metadata_json = structural_object(vec![
        ("kind", Some(json!(kind))),
        ("type", Some(json!(entry_type))),
        ("id", entry_id.clone().map(Value::String)),
        (
            "role",
            message_ref.map(|_| Value::String("assistant".to_string())),
        ),
        ("session_id", session_id.clone().map(Value::String)),
        (
            "parent_session_id",
            parent_session_id.clone().map(Value::String),
        ),
        ("cwd", cwd.clone().map(Value::String)),
        ("provider", provider.clone().map(Value::String)),
        (
            "model",
            model_requested_raw
                .clone()
                .or_else(|| model_id.clone())
                .map(Value::String),
        ),
        ("api", api.clone().map(Value::String)),
        ("responseid", response_id.clone().map(Value::String)),
        (
            "responsemodel",
            response_model_raw.clone().map(Value::String),
        ),
        ("stop_reason", stop_reason.clone().map(Value::String)),
        ("duration_ms", duration_ms.map(|v| json!(v))),
        ("ttft_ms", ttft_ms.map(|v| json!(v))),
        ("thinkinglevel", thinking_level.clone().map(Value::String)),
        ("total_tokens", total_tokens.map(|v| json!(v))),
        ("total_from_provider", total_from_provider.map(|v| json!(v))),
        ("usage", usage_struct.clone()),
        ("cost", cost_struct.clone()),
    ]);

    let raw_source_json = structural_object(vec![
        ("type", Some(json!(entry_type))),
        ("id", entry_id.clone().map(Value::String)),
        ("kind", Some(json!(kind))),
        ("session_id", session_id.clone().map(Value::String)),
        (
            "parent_session_id",
            parent_session_id.clone().map(Value::String),
        ),
        ("timestamp", Some(json!(occurred_at))),
        ("provider", provider.clone().map(Value::String)),
        (
            "model",
            model_requested_raw
                .clone()
                .or_else(|| model_id.clone())
                .map(Value::String),
        ),
        ("api", api.clone().map(Value::String)),
        ("responseid", response_id.clone().map(Value::String)),
        (
            "responsemodel",
            response_model_raw.clone().map(Value::String),
        ),
        ("stop_reason", stop_reason.clone().map(Value::String)),
        ("duration_ms", duration_ms.map(|v| json!(v))),
        ("usage", usage_struct),
        ("cost", cost_struct),
    ]);

    // --- Idempotency key.
    let idempotency_key = if entry_type == "message" {
        assistant_fingerprint_key(
            session_id.as_deref(),
            parent_session_id.as_deref(),
            message_timestamp_ms(message_ref, value),
            response_model_raw
                .as_deref()
                .or(model_requested_raw.as_deref()),
            provider_raw.as_deref(),
            response_id.as_deref(),
        )
    } else {
        let fallback = format!("{entry_type}-{line_no}");
        entry_idempotency_key(
            ADAPTER_ID,
            session_id.as_deref(),
            Some(entry_id.as_deref().unwrap_or(fallback.as_str())),
        )
    };

    let event = UsageEvent {
        id: String::new(),
        idempotency_key: Some(idempotency_key),
        occurred_at,
        ingested_at: String::new(),
        source: "agent".to_string(),
        adapter_id: ADAPTER_ID.to_string(),
        adapter_version: Some(ADAPTER_VERSION.to_string()),
        adapter_schema_version: Some(PI_SCHEMA_VERSION.to_string()),
        provider_id: provider.clone(),
        provider_endpoint: None,
        model_id,
        model_version: None,
        agent_id: Some(ADAPTER_ID.to_string()),
        agent_version: None,
        agent_role: ctx.agent_role.clone(),
        project_id: cwd.clone(),
        cwd,
        session_id,
        parent_session_id,
        agent_instance_id: ctx.agent_instance_id.clone(),
        task_id: None,
        agent_vendor: Some("open-source".to_string()),
        agent_application: Some(DISPLAY_NAME.to_string()),
        model_provider: provider,
        inference_endpoint: None,
        model_identifier,
        billing_provider: None,
        input_tokens,
        output_tokens,
        reasoning_tokens,
        cache_read_tokens,
        cache_write_tokens,
        request_count: 1,
        duration_ms,
        ttft_ms,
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
        completeness,
    };

    Ok(IntegrationEvent::from_usage(
        ADAPTER_ID,
        PI_SCHEMA_VERSION,
        event,
    ))
}

fn resolve_timestamp(value: &Value, message_ref: Option<&Value>) -> Option<String> {
    if let Some(timestamp) = value.get("timestamp").and_then(normalize_timestamp) {
        return Some(timestamp);
    }
    message_ref
        .and_then(|message| message.get("timestamp"))
        .and_then(normalize_timestamp)
}

fn completeness_for_message(message_ref: Option<&Value>, usage_present: bool) -> Completeness {
    let stop = message_ref
        .and_then(|message| non_empty_string(first_value(message, &["stopReason", "stop_reason"])));
    match stop.as_deref() {
        Some("aborted") | Some("interrupted") => Completeness::Interrupted,
        Some("error") | Some("pending") | Some("deferred") => Completeness::Partial,
        _ if !usage_present => Completeness::Unknown,
        _ => Completeness::Complete,
    }
}

// ---------------------------------------------------------------------------
// Fingerprints
// ---------------------------------------------------------------------------

/// Shared Pi extension fingerprint key:
/// `pi:<session_id>:<sha256[:32]>` over the structural payload documented in
/// the module header (matches `extensions/pi/umr-usage-telemetry/src/fingerprint.js`).
pub fn assistant_fingerprint_key(
    session_id: Option<&str>,
    parent_session_id: Option<&str>,
    timestamp_ms: Option<i64>,
    model_identifier: Option<&str>,
    model_provider: Option<&str>,
    response_id: Option<&str>,
) -> String {
    let mut payload = Map::new();
    payload.insert("v".to_string(), json!(1));
    payload.insert("adapter".to_string(), json!("pi"));
    payload.insert("kind".to_string(), json!("assistant_message"));
    payload.insert("session_id".to_string(), json!(session_id.unwrap_or("")));
    payload.insert(
        "parent_session_id".to_string(),
        json!(parent_session_id.unwrap_or("")),
    );
    payload.insert("agent_instance_id".to_string(), json!(""));
    payload.insert("agent_role".to_string(), json!(""));
    payload.insert(
        "timestamp_ms".to_string(),
        match timestamp_ms {
            Some(ms) => json!(ms),
            None => json!(""),
        },
    );
    payload.insert(
        "model_identifier".to_string(),
        json!(model_identifier.unwrap_or("")),
    );
    payload.insert(
        "model_provider".to_string(),
        json!(model_provider.unwrap_or("")),
    );
    payload.insert("response_id".to_string(), json!(response_id.unwrap_or("")));
    payload.insert("source_entry_id".to_string(), json!(""));
    let hex = stable_json_sha256_hex(&Value::Object(payload));
    let short: String = hex.chars().take(32).collect();
    let session_segment = session_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown-session");
    format!("pi:{session_segment}:{short}")
}

fn message_timestamp_ms(message_ref: Option<&Value>, entry: &Value) -> Option<i64> {
    if let Some(ms) = message_ref
        .and_then(|message| message.get("timestamp"))
        .and_then(value_to_epoch_ms)
    {
        return Some(ms);
    }
    entry.get("timestamp").and_then(value_to_epoch_ms)
}

fn value_to_epoch_ms(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|v| v.trunc() as i64)),
        Value::String(s) => parse_rfc3339_ms(s),
        _ => None,
    }
}

/// Parse an RFC3339 UTC string to epoch milliseconds (fractional digits beyond
/// millisecond precision are truncated).
fn parse_rfc3339_ms(raw: &str) -> Option<i64> {
    let trimmed = raw.trim();
    if !is_valid_rfc3339_utc(trimmed) {
        return None;
    }
    let secs = parse_rfc3339_utc_epoch_secs(trimmed)?;
    let mut millis = 0i64;
    if trimmed.as_bytes().get(19) == Some(&b'.') {
        let frac: String = trimmed[20..]
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .take(3)
            .collect();
        if !frac.is_empty() {
            let padded = format!("{frac:0<3}");
            millis = padded.parse().ok()?;
        }
    }
    Some(secs.saturating_mul(1000).saturating_add(millis))
}

// ---------------------------------------------------------------------------
// Cost / metadata mapping
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct CostFields {
    actual_cost_nanos: Option<i64>,
    estimated_cost_nanos: Option<i64>,
    currency: Option<String>,
    billing_source: BillingSource,
    cost_provenance: CostProvenance,
    cost_confidence: CostConfidence,
}

fn map_cost(usage: &Value, provider: Option<&str>) -> CostFields {
    let cost_obj = usage.get("cost").and_then(Value::as_object);
    let total = cost_obj
        .and_then(|cost| {
            cost.get("total")
                .or_else(|| cost.get("cost_total"))
                .or_else(|| cost.get("total_cost"))
        })
        .and_then(|value| json_f64(Some(value)));
    let from_provider = total_from_provider_flag(usage);
    let explicit_billing = explicit_billing_source(usage);
    let local = is_local_provider(provider);

    let mut out = CostFields {
        actual_cost_nanos: None,
        estimated_cost_nanos: None,
        currency: None,
        billing_source: BillingSource::Unknown,
        cost_provenance: CostProvenance::Unknown,
        cost_confidence: CostConfidence::Unknown,
    };

    if let Some(total) = total {
        if let Some(nanos) = major_units_to_nanos(total) {
            out.currency = Some("USD".to_string());
            if from_provider == Some(true) {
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
    }

    if let Some(billing) = explicit_billing {
        out.billing_source = billing;
    } else if local {
        out.billing_source = BillingSource::FreeTier;
        out.cost_provenance = CostProvenance::FreeTier;
    }
    out
}

fn explicit_billing_source(usage: &Value) -> Option<BillingSource> {
    let cost = usage.get("cost");
    let raw = non_empty_string(first_value(usage, &["billingSource", "billing_source"])).or_else(
        || {
            cost.and_then(|c| {
                non_empty_string(first_value(c, &["billingSource", "billing_source"]))
            })
        },
    )?;
    BillingSource::parse_str(&raw).filter(|source| *source != BillingSource::Unknown)
}

fn total_from_provider_flag(usage: &Value) -> Option<bool> {
    let cost = usage.get("cost")?;
    json_bool(first_value(
        cost,
        &["totalFromProvider", "total_from_provider"],
    ))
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

fn structural_usage(usage: &Value) -> Option<Value> {
    let input = json_u64_alias(usage, ["input", "input_tokens", "inputTokens"]);
    let output = json_u64_alias(usage, ["output", "output_tokens", "outputTokens"]);
    let reasoning = json_u64_alias(usage, ["reasoning", "reasoning_tokens"]);
    let cache_read = json_u64_alias(usage, ["cacheRead", "cache_read"]);
    let cache_write = json_u64_alias(usage, ["cacheWrite", "cache_write"]);
    let total_tokens = json_u64_alias(usage, ["totalTokens", "total_tokens"]);
    let cost = structural_cost(usage);
    structural_object(vec![
        ("input", input.map(|v| json!(v))),
        ("output", output.map(|v| json!(v))),
        ("reasoning", reasoning.map(|v| json!(v))),
        ("cache_read", cache_read.map(|v| json!(v))),
        ("cache_write", cache_write.map(|v| json!(v))),
        ("total_tokens", total_tokens.map(|v| json!(v))),
        ("cost", cost),
    ])
}

fn structural_cost(usage: &Value) -> Option<Value> {
    let cost = usage.get("cost")?.as_object()?;
    let mut map = Map::new();
    let numeric = [
        ("input", json_f64(cost.get("input"))),
        ("output", json_f64(cost.get("output"))),
        (
            "cache_read",
            json_f64(cost.get("cacheRead").or_else(|| cost.get("cache_read"))),
        ),
        (
            "cache_write",
            json_f64(cost.get("cacheWrite").or_else(|| cost.get("cache_write"))),
        ),
        ("total", json_f64(cost.get("total"))),
    ];
    for (key, value) in numeric {
        if let Some(value) = value {
            map.insert(key.to_string(), json!(value));
        }
    }
    if let Some(from_provider) = json_bool(first_value(
        &Value::Object(cost.clone()),
        &["totalFromProvider", "total_from_provider"],
    )) {
        map.insert("total_from_provider".to_string(), json!(from_provider));
    }
    if map.is_empty() {
        None
    } else {
        sanitize_structural(Value::Object(map))
    }
}

// ---------------------------------------------------------------------------
// Session/parent id parsing helpers
// ---------------------------------------------------------------------------

/// Extract a parent session id from a Pi `parentSession` header value: either
/// a plain id or a path `.../<timestamp>_<session-id>.jsonl` (matches the Pi
/// extension's `parseParentSessionId`).
pub fn parse_parent_session_id(raw: &str) -> Option<String> {
    parse_id_from_pi_path(raw)
}

fn parse_id_from_pi_path(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let normalized = raw.replace('\\', "/");
    let base = normalized.rsplit('/').next().unwrap_or(normalized.as_str());
    if base.is_empty() {
        return None;
    }
    let has_separator = normalized.contains('/');
    let is_jsonl = base.to_ascii_lowercase().ends_with(".jsonl");
    if !has_separator && !is_jsonl {
        // Bare id string.
        return Some(base.to_string());
    }
    let stem = if is_jsonl {
        &base[..base.len() - ".jsonl".len()]
    } else {
        base
    };
    if stem.is_empty() {
        return None;
    }
    match stem.rfind('_') {
        Some(idx) if idx + 1 < stem.len() => Some(stem[idx + 1..].to_string()),
        _ => Some(stem.to_string()),
    }
}

fn session_id_from_source_name(name: &str) -> Option<String> {
    let path = Path::new(name);
    let base = path.file_name().and_then(|s| s.to_str()).unwrap_or(name);
    parse_id_from_pi_path(base)
}

/// Epoch-ms helper re-exported for tests/other adapters.
pub fn epoch_ms_to_timestamp(ms: i64) -> Option<String> {
    epoch_ms_to_rfc3339(ms)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::test_support::{fixture_text, TempHome};
    use serde_json::Value as Json;
    use umr_usage::adapter::DetectionStatus;
    use umr_usage::ingest::prepare_integration_event;

    fn usage_of(event: &IntegrationEvent) -> &UsageEvent {
        event.usage.as_ref().expect("inference event carries usage")
    }

    #[test]
    fn main_fixture_maps_assistant_usage_context_and_provenance() {
        let outcome = parse_text(&fixture_text("pi_v3_main.jsonl"));
        assert_eq!(outcome.events.len(), 5, "events: {:#?}", outcome.events);
        assert_eq!(outcome.skipped, 5);
        assert_eq!(outcome.malformed, 0);
        assert!(outcome.diagnostics.is_empty());

        for event in &outcome.events {
            event.validate().expect("valid integration event");
            usage_of(event).validate().expect("valid usage event");
        }

        // a0000001 — estimate (totalFromProvider=false), shared extension fingerprint.
        let first = usage_of(&outcome.events[0]);
        assert_eq!(
            first.idempotency_key.as_deref(),
            Some("pi:11111111-1111-4111-8111-111111111111:5216e55cc77337f59d357cb49bc62f33")
        );
        assert_eq!(first.occurred_at, "2026-12-20T09:00:05.000Z");
        assert_eq!(first.adapter_id, "pi");
        assert_eq!(
            first.adapter_schema_version.as_deref(),
            Some(PI_SCHEMA_VERSION)
        );
        assert_eq!(first.agent_id.as_deref(), Some("pi"));
        assert_eq!(first.agent_application.as_deref(), Some("Pi"));
        assert_eq!(
            first.session_id.as_deref(),
            Some("11111111-1111-4111-8111-111111111111")
        );
        assert_eq!(first.parent_session_id, None);
        assert_eq!(first.cwd.as_deref(), Some("/home/dev/demo-project"));
        assert_eq!(first.project_id.as_deref(), Some("/home/dev/demo-project"));
        assert_eq!(first.model_provider.as_deref(), Some("opencode-go"));
        assert_eq!(first.provider_id.as_deref(), Some("opencode-go"));
        assert_eq!(first.model_id.as_deref(), Some("example-model-alpha"));
        assert_eq!(
            first.model_identifier.as_deref(),
            Some("example-model-alpha")
        );
        assert_eq!(first.input_tokens, Some(1200));
        assert_eq!(first.output_tokens, Some(340));
        assert_eq!(first.reasoning_tokens, Some(120));
        assert_eq!(first.cache_read_tokens, Some(800));
        assert_eq!(first.cache_write_tokens, Some(0));
        assert_eq!(first.duration_ms, Some(1450));
        assert_eq!(first.actual_cost_nanos, None);
        assert_eq!(first.estimated_cost_nanos, Some(386_400));
        assert_eq!(first.currency.as_deref(), Some("USD"));
        assert_eq!(first.billing_source, BillingSource::Unknown);
        assert_eq!(first.cost_provenance, CostProvenance::CatalogEstimate);
        assert_eq!(first.cost_confidence, CostConfidence::Medium);
        assert_eq!(first.completeness, Completeness::Complete);
        let meta = first.usage_metadata_json.as_ref().unwrap();
        assert_eq!(meta["kind"], "assistant_message");
        assert_eq!(meta["type"], "message");
        assert_eq!(meta["id"], "a0000001");
        assert_eq!(meta["stop_reason"], "stop");
        assert_eq!(meta["thinkinglevel"], "medium");
        assert_eq!(meta["total_tokens"], 2340);
        assert_eq!(meta["total_from_provider"], false);
        assert_eq!(meta["responseid"], "resp_synth_0001");
        let raw = first.raw_source_json.as_ref().unwrap();
        assert_eq!(raw["type"], "message");
        assert_eq!(raw["id"], "a0000001");
        assert_eq!(raw["provider"], "opencode-go");

        // us000001 — usage entry kind cache_warm.
        let cache_warm = usage_of(&outcome.events[1]);
        assert_eq!(
            cache_warm.idempotency_key.as_deref(),
            Some("pi:11111111-1111-4111-8111-111111111111:us000001")
        );
        assert_eq!(cache_warm.input_tokens, Some(0));
        assert_eq!(cache_warm.output_tokens, Some(0));
        assert_eq!(cache_warm.cache_read_tokens, Some(50_000));
        assert_eq!(cache_warm.reasoning_tokens, None);
        assert_eq!(cache_warm.estimated_cost_nanos, Some(150_000));
        assert_eq!(cache_warm.actual_cost_nanos, None);
        assert_eq!(
            cache_warm.usage_metadata_json.as_ref().unwrap()["kind"],
            "cache_warm"
        );
        assert_eq!(
            cache_warm.usage_metadata_json.as_ref().unwrap()["type"],
            "usage"
        );
        assert_eq!(cache_warm.completeness, Completeness::Complete);

        // us000002 — usage entry kind subagent.
        let subagent_usage = usage_of(&outcome.events[2]);
        assert_eq!(
            subagent_usage.idempotency_key.as_deref(),
            Some("pi:11111111-1111-4111-8111-111111111111:us000002")
        );
        assert_eq!(subagent_usage.input_tokens, Some(300));
        assert_eq!(subagent_usage.output_tokens, Some(80));
        assert_eq!(subagent_usage.reasoning_tokens, Some(20));
        assert_eq!(subagent_usage.cache_read_tokens, Some(0));
        assert_eq!(subagent_usage.estimated_cost_nanos, Some(93_000));
        assert_eq!(
            subagent_usage.usage_metadata_json.as_ref().unwrap()["kind"],
            "subagent"
        );

        // a0000002 — provider-reported actual after model_change to openrouter.
        let actual = usage_of(&outcome.events[3]);
        assert_eq!(
            actual.idempotency_key.as_deref(),
            Some("pi:11111111-1111-4111-8111-111111111111:86ef0ce417c4bec964b65c0631a3e0ba")
        );
        assert_eq!(actual.occurred_at, "2026-12-20T09:02:30.000Z");
        assert_eq!(actual.model_provider.as_deref(), Some("openrouter"));
        assert_eq!(actual.model_id.as_deref(), Some("example-model-beta"));
        assert_eq!(actual.input_tokens, Some(1500));
        assert_eq!(actual.output_tokens, Some(420));
        assert_eq!(actual.reasoning_tokens, Some(150));
        assert_eq!(actual.cache_read_tokens, Some(900));
        assert_eq!(actual.cache_write_tokens, Some(0));
        assert_eq!(actual.duration_ms, Some(1620));
        assert_eq!(actual.actual_cost_nanos, Some(650_400));
        assert_eq!(actual.estimated_cost_nanos, Some(650_400));
        assert_eq!(actual.currency.as_deref(), Some("USD"));
        assert_eq!(actual.billing_source, BillingSource::PayAsYouGo);
        assert_eq!(
            actual.cost_provenance,
            CostProvenance::ProviderReportedActual
        );
        assert_eq!(actual.cost_confidence, CostConfidence::High);
        assert_eq!(actual.completeness, Completeness::Complete);
        assert_eq!(
            actual.usage_metadata_json.as_ref().unwrap()["total_from_provider"],
            true
        );

        // bs000001 — branch_summary with usage, inherits openrouter context.
        let branch = usage_of(&outcome.events[4]);
        assert_eq!(
            branch.idempotency_key.as_deref(),
            Some("pi:11111111-1111-4111-8111-111111111111:bs000001")
        );
        assert_eq!(branch.input_tokens, Some(200));
        assert_eq!(branch.output_tokens, Some(50));
        assert_eq!(branch.cache_read_tokens, Some(0));
        assert_eq!(branch.estimated_cost_nanos, Some(50_000));
        assert_eq!(branch.actual_cost_nanos, None);
        assert_eq!(branch.model_provider.as_deref(), Some("openrouter"));
        assert_eq!(
            branch.usage_metadata_json.as_ref().unwrap()["kind"],
            "branch_summary"
        );
        assert_eq!(branch.completeness, Completeness::Complete);
    }

    #[test]
    fn example_usage_event_reference_matches_actual_case_fields() {
        let outcome = parse_text(&fixture_text("pi_v3_main.jsonl"));
        let ours = usage_of(&outcome.events[3]);
        let reference: Json =
            serde_json::from_str(&fixture_text("example_usage_event.json")).unwrap();
        assert_eq!(reference["input_tokens"], ours.input_tokens.unwrap());
        assert_eq!(reference["output_tokens"], ours.output_tokens.unwrap());
        assert_eq!(
            reference["reasoning_tokens"],
            ours.reasoning_tokens.unwrap()
        );
        assert_eq!(
            reference["cache_read_tokens"],
            ours.cache_read_tokens.unwrap()
        );
        assert_eq!(
            reference["cache_write_tokens"],
            ours.cache_write_tokens.unwrap()
        );
        assert_eq!(reference["duration_ms"], ours.duration_ms.unwrap());
        assert_eq!(
            reference["actual_cost_nanos"],
            ours.actual_cost_nanos.unwrap()
        );
        assert_eq!(
            reference["estimated_cost_nanos"],
            ours.estimated_cost_nanos.unwrap()
        );
        assert_eq!(reference["currency"], ours.currency.as_deref().unwrap());
        assert_eq!(reference["billing_source"], "pay_as_you_go");
        assert_eq!(reference["cost_provenance"], "provider_reported_actual");
        assert_eq!(reference["cost_confidence"], "high");
        assert_eq!(reference["completeness"], "complete");
        assert_eq!(reference["session_id"], ours.session_id.as_deref().unwrap());
        assert_eq!(reference["cwd"], ours.cwd.as_deref().unwrap());
        assert_eq!(
            reference["model_provider"],
            ours.model_provider.as_deref().unwrap()
        );
        assert_eq!(reference["model_id"], ours.model_id.as_deref().unwrap());
        // Fingerprint/schema reconciliation is documented in the module docs:
        // the importer uses the shared extension structural fingerprint and the
        // crate-standard Pi source-format tag.
        assert_eq!(
            ours.adapter_schema_version.as_deref(),
            Some(PI_SCHEMA_VERSION)
        );
        assert!(ours
            .idempotency_key
            .as_deref()
            .unwrap()
            .starts_with("pi:11111111-1111-4111-8111-111111111111:"));
    }

    #[test]
    fn subagent_fixture_attributes_parent_and_agent_role() {
        let outcome = parse_text(&fixture_text("pi_v3_subagent.jsonl"));
        assert_eq!(outcome.events.len(), 2);
        assert_eq!(outcome.skipped, 3);
        assert_eq!(outcome.malformed, 0);

        let assistant = usage_of(&outcome.events[0]);
        assert_eq!(
            assistant.session_id.as_deref(),
            Some("22222222-2222-4222-8222-222222222222")
        );
        assert_eq!(
            assistant.parent_session_id.as_deref(),
            Some("11111111-1111-4111-8111-111111111111")
        );
        assert_eq!(
            assistant.agent_instance_id.as_deref(),
            Some("agent_synth_0001")
        );
        assert_eq!(assistant.agent_role.as_deref(), Some("explore"));
        assert_eq!(assistant.model_provider.as_deref(), Some("local-llama"));
        assert_eq!(
            assistant.model_identifier.as_deref(),
            Some("example-local-model")
        );
        assert_eq!(assistant.input_tokens, Some(900));
        assert_eq!(assistant.output_tokens, Some(210));
        assert_eq!(assistant.reasoning_tokens, Some(40));
        assert_eq!(assistant.cache_read_tokens, Some(0));
        assert_eq!(assistant.actual_cost_nanos, None);
        assert_eq!(assistant.estimated_cost_nanos, Some(120_000));
        assert_eq!(assistant.currency.as_deref(), Some("USD"));
        assert_eq!(assistant.billing_source, BillingSource::FreeTier);
        assert_eq!(assistant.cost_provenance, CostProvenance::CatalogEstimate);
        assert_eq!(assistant.completeness, Completeness::Complete);
        // Shared extension fingerprint for the child assistant message.
        assert_eq!(
            assistant.idempotency_key.as_deref(),
            Some("pi:22222222-2222-4222-8222-222222222222:9c961ac25a8f9c0493bbde248076002b")
        );

        let entry = usage_of(&outcome.events[1]);
        assert_eq!(
            entry.idempotency_key.as_deref(),
            Some("pi:22222222-2222-4222-8222-222222222222:sus00001")
        );
        assert_eq!(entry.input_tokens, Some(150));
        assert_eq!(entry.output_tokens, Some(30));
        assert_eq!(entry.estimated_cost_nanos, Some(10_000));
        assert_eq!(entry.agent_instance_id.as_deref(), Some("agent_synth_0001"));
        assert_eq!(entry.agent_role.as_deref(), Some("explore"));
        assert_eq!(
            entry.usage_metadata_json.as_ref().unwrap()["kind"],
            "subagent"
        );
    }

    #[test]
    fn missing_parent_and_folder_layout_attribution() {
        // Child file without parentSession header → parent stays null (pure).
        let child_no_parent = concat!(
            r#"{"type":"session","version":3,"id":"child-aaaa-1111","timestamp":"2026-12-20T09:01:00.000Z","cwd":"/home/dev/demo-project"}"#,
            "\n",
            r#"{"type":"message","id":"sa1","parentId":null,"timestamp":"2026-12-20T09:01:08.000Z","message":{"role":"assistant","provider":"p","model":"m","usage":{"input":1,"output":2},"stopReason":"stop","timestamp":1766134868000}}"#
        );
        let pure = parse_text(child_no_parent);
        assert_eq!(usage_of(&pure.events[0]).parent_session_id, None);
        assert_eq!(usage_of(&pure.events[0]).agent_instance_id, None);
        assert_eq!(usage_of(&pure.events[0]).agent_role, None);

        // Same file under <sessions>/<cwd>/<parent-id>/<file>.jsonl → parent
        // derived from the folder layout by the fs wrapper.
        let home = TempHome::new("pi-folder");
        let parent_id = "11111111-1111-4111-8111-111111111111";
        let path = home.create_file(
            &format!(
                ".pi/agent/sessions/--home-dev-demo-project--/{parent_id}/2026-12-20T09-01-00-000Z_child-aaaa-1111.jsonl"
            ),
            child_no_parent,
        );
        let batch = import_from_path(&path).unwrap();
        let event = usage_of(&batch.events[0]);
        assert_eq!(event.parent_session_id.as_deref(), Some(parent_id));
        assert_eq!(event.session_id.as_deref(), Some("child-aaaa-1111"));
        assert_eq!(event.cwd.as_deref(), Some("/home/dev/demo-project"));
        assert_eq!(event.agent_instance_id, None);
    }

    #[test]
    fn malformed_fixture_skips_and_counts_without_panicking() {
        let outcome = parse_text(&fixture_text("pi_v3_malformed.jsonl"));
        assert_eq!(outcome.events.len(), 2);
        assert_eq!(outcome.skipped, 4);
        assert_eq!(outcome.malformed, 2);
        // Diagnosed: assistant without usage (line 3), unknown entry type
        // (line 5), truncated JSON (line 7), junk line (line 8).
        let lines: Vec<Option<usize>> = outcome.diagnostics.iter().map(|d| d.line).collect();
        assert_eq!(lines, vec![Some(3), Some(5), Some(7), Some(8)]);
        assert!(outcome
            .diagnostics
            .iter()
            .any(|d| d.message.contains("without usage")));
        assert!(outcome
            .diagnostics
            .iter()
            .any(|d| d.message.contains("unknown entry type")));
        assert!(outcome
            .diagnostics
            .iter()
            .any(|d| d.message.contains("invalid JSON")));

        // ma000002 — partial usage, stopReason interrupted, nulls preserved.
        let interrupted = usage_of(&outcome.events[0]);
        assert_eq!(
            interrupted.idempotency_key.as_deref(),
            Some("pi:33333333-3333-4333-8333-333333333333:11b316787bf8420e4fe096fae59055b6")
        );
        assert_eq!(interrupted.input_tokens, Some(450));
        assert_eq!(interrupted.output_tokens, Some(90));
        assert_eq!(interrupted.reasoning_tokens, None);
        assert_eq!(interrupted.cache_read_tokens, None);
        assert_eq!(interrupted.cache_write_tokens, None);
        assert_eq!(interrupted.actual_cost_nanos, None);
        assert_eq!(interrupted.estimated_cost_nanos, None);
        assert_eq!(interrupted.currency, None);
        assert_eq!(interrupted.billing_source, BillingSource::Unknown);
        assert_eq!(interrupted.cost_provenance, CostProvenance::Unknown);
        assert_eq!(interrupted.cost_confidence, CostConfidence::Unknown);
        assert_eq!(interrupted.completeness, Completeness::Interrupted);
        assert_eq!(interrupted.duration_ms, Some(300));
        assert_eq!(interrupted.model_provider.as_deref(), Some("opencode-go"));
        assert_eq!(
            interrupted.usage_metadata_json.as_ref().unwrap()["stop_reason"],
            "interrupted"
        );

        // cp000001 — compaction with usage (no cost, no model context).
        let compaction = usage_of(&outcome.events[1]);
        assert_eq!(
            compaction.idempotency_key.as_deref(),
            Some("pi:33333333-3333-4333-8333-333333333333:cp000001")
        );
        assert_eq!(compaction.input_tokens, Some(300));
        assert_eq!(compaction.output_tokens, Some(40));
        assert_eq!(compaction.cache_read_tokens, Some(0));
        assert_eq!(compaction.cache_write_tokens, Some(0));
        assert_eq!(compaction.reasoning_tokens, None);
        assert_eq!(compaction.actual_cost_nanos, None);
        assert_eq!(compaction.estimated_cost_nanos, None);
        assert_eq!(compaction.currency, None);
        // Ambient context inherited from the preceding assistant message.
        assert_eq!(compaction.model_provider.as_deref(), Some("opencode-go"));
        assert_eq!(compaction.model_id.as_deref(), Some("example-model-alpha"));
        assert_eq!(compaction.completeness, Completeness::Complete);
        assert_eq!(
            compaction.usage_metadata_json.as_ref().unwrap()["kind"],
            "compaction"
        );
        assert_eq!(
            compaction.usage_metadata_json.as_ref().unwrap()["type"],
            "compaction"
        );

        // Health reports the malformed count without echoing source text.
        let health = outcome.health(ADAPTER_ID, PI_SCHEMA_VERSION, "2026-12-20T12:00:00Z");
        assert_eq!(health.ok_count, 2);
        assert_eq!(health.error_count, 2);
        assert_eq!(health.status.as_deref(), Some("degraded"));
    }

    #[test]
    fn estimate_to_actual_cost_classification() {
        let outcome = parse_text(&fixture_text("pi_v3_main.jsonl"));
        let estimate = usage_of(&outcome.events[0]);
        assert_eq!(estimate.actual_cost_nanos, None);
        assert_eq!(estimate.estimated_cost_nanos, Some(386_400));
        assert_eq!(estimate.cost_provenance, CostProvenance::CatalogEstimate);

        let actual = usage_of(&outcome.events[3]);
        assert_eq!(actual.actual_cost_nanos, Some(650_400));
        assert_eq!(actual.estimated_cost_nanos, Some(650_400));
        assert_eq!(actual.currency.as_deref(), Some("USD"));
        assert_eq!(
            actual.cost_provenance,
            CostProvenance::ProviderReportedActual
        );
        assert_eq!(actual.billing_source, BillingSource::PayAsYouGo);
        assert_eq!(actual.cost_confidence, CostConfidence::High);
    }

    #[test]
    fn unknown_usage_kind_is_normal_usage_and_missing_fields_stay_null() {
        let text = concat!(
            r#"{"type":"session","version":3,"id":"sess-x","timestamp":"2026-12-20T10:00:00.000Z","cwd":"/work/x"}"#,
            "\n",
            r#"{"type":"usage","id":"u1","timestamp":"2026-12-20T10:00:01.000Z","kind":"future_kind","provider":"p","model":"m","usage":{"input":10}}"#,
            "\n",
            r#"{"type":"message","id":"a1","timestamp":"2026-12-20T10:00:02.000Z","message":{"role":"assistant","provider":"p","model":"m","usage":{"input":5,"output":7},"stopReason":"aborted","timestamp":1766138402000}}"#,
            "\n",
            r#"{"type":"mystery_entry","id":"z1","timestamp":"2026-12-20T10:00:03.000Z"}"#
        );
        let outcome = parse_text(text);
        assert_eq!(outcome.events.len(), 2);
        assert_eq!(outcome.skipped, 2); // header + unknown entry
        assert_eq!(outcome.malformed, 0);
        assert!(outcome
            .diagnostics
            .iter()
            .any(|d| d.message.contains("mystery_entry")));

        let unknown_kind = usage_of(&outcome.events[0]);
        assert_eq!(
            unknown_kind.idempotency_key.as_deref(),
            Some("pi:sess-x:u1")
        );
        assert_eq!(unknown_kind.input_tokens, Some(10));
        assert_eq!(unknown_kind.output_tokens, None);
        assert_eq!(unknown_kind.reasoning_tokens, None);
        assert_eq!(unknown_kind.cache_read_tokens, None);
        assert_eq!(unknown_kind.cache_write_tokens, None);
        assert_eq!(unknown_kind.actual_cost_nanos, None);
        assert_eq!(unknown_kind.estimated_cost_nanos, None);
        assert_eq!(unknown_kind.currency, None);
        assert_eq!(
            unknown_kind.usage_metadata_json.as_ref().unwrap()["kind"],
            "future_kind"
        );
        assert_eq!(unknown_kind.completeness, Completeness::Complete);

        let interrupted = usage_of(&outcome.events[1]);
        assert_eq!(interrupted.input_tokens, Some(5));
        assert_eq!(interrupted.output_tokens, Some(7));
        assert_eq!(interrupted.reasoning_tokens, None);
        assert_eq!(interrupted.cache_read_tokens, None);
        assert_eq!(interrupted.cache_write_tokens, None);
        assert_eq!(interrupted.currency, None);
        assert_eq!(interrupted.completeness, Completeness::Interrupted);
        assert!(interrupted
            .idempotency_key
            .as_deref()
            .unwrap()
            .starts_with("pi:sess-x:"));
    }

    #[test]
    fn prompt_completion_and_summary_canaries_never_appear() {
        let canaries = [
            "UMR_PROMPT_CANARY_SYNTHETIC",
            "Synthetic answer",
            "Synthetic prompt",
            "Synthetic subagent",
            "Synthetic branch summary",
            "Synthetic compaction summary",
        ];
        for fixture in [
            "pi_v3_main.jsonl",
            "pi_v3_subagent.jsonl",
            "pi_v3_malformed.jsonl",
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
            assert!(
                !serialized.contains("\"content\""),
                "{fixture}: message content key present"
            );
            assert!(
                !serialized.contains("\"summary\""),
                "{fixture}: summary key present"
            );
            assert!(
                !serialized.contains("\"description\""),
                "{fixture}: description key present"
            );
        }
    }

    #[test]
    fn reimport_is_idempotent_unique_keys_and_prepares_for_ingest() {
        for fixture in [
            "pi_v3_main.jsonl",
            "pi_v3_subagent.jsonl",
            "pi_v3_malformed.jsonl",
        ] {
            let text = fixture_text(fixture);
            let first = parse_text(&text);
            let second = parse_text(&text);
            assert_eq!(first, second, "{fixture}: re-parse must be identical");
            let mut keys = std::collections::BTreeSet::new();
            for event in &first.events {
                let key = event
                    .idempotency_key
                    .clone()
                    .expect("explicit idempotency key");
                assert!(keys.insert(key.clone()), "{fixture}: duplicate key {key}");
                assert!(key.len() <= 512);
                let prepared =
                    prepare_integration_event(event.clone()).expect("prepares for ingest");
                assert_eq!(prepared.idempotency_key(), key);
            }
        }
    }

    #[test]
    fn detect_absent_home_is_no_data_and_capabilities_declared() {
        let home = TempHome::new("pi-absent");
        let detection = detect_in(home.path());
        assert_eq!(detection.status, DetectionStatus::NoData);
        assert_eq!(detection.adapter_id, ADAPTER_ID);
        assert!(detection.source_path.is_none());
        assert!(detection.detail.is_some());
        let adapter = PiUsageAdapter;
        assert_eq!(adapter.detect(home.path()).status, DetectionStatus::NoData);

        let batch = import_in(home.path()).unwrap();
        assert!(batch.events.is_empty());
        assert!(!batch.diagnostics.is_empty());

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
        assert!(caps.live_events);

        let compat = compatibility();
        assert!(compat.validate().is_ok());
        assert_eq!(compat.agent_id, "pi");
        assert_eq!(compat.integration_status, IntegrationStatus::Experimental);
        assert!(!compat.docs_links.is_empty());
        assert!(compat.last_verified.is_some());

        let adapter = PiUsageAdapter;
        assert_eq!(IntegrationAdapter::adapter_id(&adapter), "pi");
        assert_eq!(IntegrationAdapter::display_name(&adapter), "Pi");
        assert_eq!(
            IntegrationAdapter::schema_version(&adapter),
            PI_SCHEMA_VERSION
        );
        assert_eq!(
            SessionLogImporter::schema_version(&adapter),
            PI_SCHEMA_VERSION
        );
        assert_eq!(
            AgentUsageAdapter::supported_formats(&adapter),
            &[PI_SCHEMA_VERSION]
        );
        assert!(!IntegrationAdapter::integration_methods(&adapter).is_empty());
        assert_eq!(
            IntegrationAdapter::health(&adapter).schema_version,
            PI_SCHEMA_VERSION
        );
        assert!(IntegrationAdapter::capabilities(&adapter)
            .validate()
            .is_ok());
        assert!(SessionLogImporter::capabilities(&adapter)
            .validate()
            .is_ok());
    }

    #[test]
    fn detect_and_import_temp_home_multiproject_and_subagent() {
        let home = TempHome::new("pi-home");
        let main = fixture_text("pi_v3_main.jsonl");
        let child = fixture_text("pi_v3_subagent.jsonl");
        home.create_file(
            ".pi/agent/sessions/--home-dev-demo-project--/2026-12-20T09-00-00-000Z_11111111-1111-4111-8111-111111111111.jsonl",
            &main,
        );
        home.create_file(
            ".pi/agent/sessions/--home-dev-demo-project--/11111111-1111-4111-8111-111111111111/2026-12-20T09-01-00-000Z_22222222-2222-4222-8222-222222222222.jsonl",
            &child,
        );
        // Second project/session in the same home.
        let other_project = concat!(
            r#"{"type":"session","version":3,"id":"44444444-4444-4444-8444-444444444444","timestamp":"2026-12-20T09:10:00.000Z","cwd":"/home/dev/other-project"}"#,
            "\n",
            r#"{"type":"message","id":"oa1","parentId":null,"timestamp":"2026-12-20T09:10:05.000Z","message":{"role":"assistant","provider":"openrouter","model":"example-model-gamma","usage":{"input":10,"output":20},"stopReason":"stop","timestamp":1766135405000}}"#
        );
        home.create_file(
            ".pi/agent/sessions/--home-dev-other-project--/2026-12-20T09-10-00-000Z_44444444-4444-4444-8444-444444444444.jsonl",
            other_project,
        );

        let detection = detect_in(home.path());
        assert_eq!(detection.status, DetectionStatus::Available);
        assert!(detection.source_path.is_some());

        let batch = import_in(home.path()).unwrap();
        assert_eq!(batch.events.len(), 5 + 2 + 1);
        assert_eq!(batch.skipped, 5 + 3 + 1);
        let mut by_session: std::collections::BTreeMap<String, Vec<&UsageEvent>> =
            Default::default();
        for event in &batch.events {
            let usage = usage_of(event);
            by_session
                .entry(usage.session_id.clone().unwrap_or_default())
                .or_default()
                .push(usage);
        }
        assert_eq!(by_session.len(), 3);
        let child_events = &by_session["22222222-2222-4222-8222-222222222222"];
        assert!(child_events.iter().all(
            |u| u.parent_session_id.as_deref() == Some("11111111-1111-4111-8111-111111111111")
        ));
        assert!(child_events
            .iter()
            .all(|u| u.cwd.as_deref() == Some("/home/dev/demo-project")));
        let other_events = &by_session["44444444-4444-4444-8444-444444444444"];
        assert_eq!(other_events.len(), 1);
        assert_eq!(
            other_events[0].cwd.as_deref(),
            Some("/home/dev/other-project")
        );
        assert_eq!(
            other_events[0].project_id.as_deref(),
            Some("/home/dev/other-project")
        );
        assert_eq!(other_events[0].parent_session_id, None);
        assert_eq!(
            other_events[0].model_provider.as_deref(),
            Some("openrouter")
        );

        // Limit/since/dry_run contract through AgentUsageAdapter::import.
        let adapter = PiUsageAdapter;
        let limited = adapter
            .import(&ImportContext {
                home: home.path().to_path_buf(),
                since: Some("2026-12-20T09:02:00Z".to_string()),
                dry_run: true,
                limit: Some(1),
            })
            .unwrap();
        assert_eq!(limited.events.len(), 1);

        // SessionLogImporter parse_session_log matches parse_text.
        let parsed = adapter
            .parse_session_log(&SessionLogInput::new(main))
            .unwrap();
        assert_eq!(parsed.events.len(), 5);
        let named = adapter
            .parse_session_log(&SessionLogInput::with_name(
                "2026-12-20T09-00-00-000Z_11111111-1111-4111-8111-111111111111.jsonl",
                child,
            ))
            .unwrap();
        assert_eq!(named.events.len(), 2);
    }

    #[test]
    fn parent_and_session_id_path_parsing() {
        assert_eq!(
            parse_parent_session_id(
                "/home/dev/.pi/agent/sessions/--home-dev-demo-project--/2026-12-20T09-00-00-000Z_11111111-1111-4111-8111-111111111111.jsonl"
            )
            .as_deref(),
            Some("11111111-1111-4111-8111-111111111111")
        );
        assert_eq!(
            parse_parent_session_id("plain-session-id").as_deref(),
            Some("plain-session-id")
        );
        assert_eq!(parse_parent_session_id("   "), None);
        assert_eq!(parse_parent_session_id(""), None);
        assert!(parent_session_hint_from_path(Path::new(
            "/tmp/x/.pi/agent/sessions/--home-dev-demo-project--/file.jsonl"
        ))
        .is_none());
        assert_eq!(
            parent_session_hint_from_path(Path::new(
                "/tmp/x/.pi/agent/sessions/--home-dev-demo-project--/11111111-1111-4111-8111-111111111111/child.jsonl"
            ))
            .as_deref(),
            Some("11111111-1111-4111-8111-111111111111")
        );
    }

    #[test]
    fn empty_and_unparseable_input_never_panics() {
        let empty = parse_text("");
        assert_eq!(empty, ParseOutcome::default());
        let garbage = parse_text("not json\n\n{\"type\":\n");
        assert_eq!(garbage.events.len(), 0);
        assert_eq!(garbage.malformed, 2);
    }
}
