//! Claude Code transcript JSONL usage importer (Inc-5 / USAGE-5.2).
//!
//! Pure parser [`parse_text`] over Claude Code project-session transcripts
//! (`~/.claude/projects/<encoded-path>/<session-uuid>.jsonl`, recursive
//! `<session>/subagents/*.jsonl` tolerated) plus a thin filesystem wrapper
//! ([`import_from_path`] / [`import_in`] / [`detect_in`]). Contract: doc 19 §2
//! (Claude Code adapter `claude-code`).
//!
//! ## What is read (structural only)
//!
//! One `UsageEvent` per `type == "assistant"` line that carries a
//! `message.usage` object. Prompt/response text, `message.content` blocks,
//! `toolUseResult` and every other content field are never deserialized into
//! events or diagnostics. The structural allow-list is:
//!
//! * `sessionId` (alias `session_id`) → `session_id`; fallback: file stem from
//!   the source name hint, else `null`.
//! * `cwd` → `cwd` (empty/absent → `null`; `gitBranch` is never used as cwd).
//!   The pure parser leaves `project_id` `null`; the filesystem wrapper fills
//!   it via [`resolve_project_key`] (git toplevel else normalised absolute cwd
//!   — doc 19 §1.7).
//! * `version` → `agent_version` (`null` when absent).
//! * `message.model` → `model_identifier` and `model_id` (same string).
//! * `message.provider` / `modelProvider` (alias) → `model_provider`. The
//!   Anthropic/Bedrock/Vertex provider is never inferred; absent → `null`.
//!   `provider_id` stays `null` (no registry lookup in the pure parser).
//! * `message.usage.{input_tokens,output_tokens}` → `input_tokens` /
//!   `output_tokens`; `cache_creation_input_tokens` (alias
//!   `cacheCreationInputTokens`) → `cache_write_tokens`;
//!   `cache_read_input_tokens` (alias `cacheReadInputTokens`) →
//!   `cache_read_tokens`. All null-preserving (absent → `None`, explicit `0`
//!   stays `Some(0)`).
//! * `message.usage.cache_creation.{ephemeral_5m_input_tokens,ephemeral_1h_input_tokens}`
//!   → `usage_metadata_json.cache_write_breakdown` only.
//! * `reasoning_tokens` is always `null` (`NotSupported`).
//! * `timestamp` (RFC3339 UTC preserved verbatim) → `occurred_at`; a
//!   usage-bearing assistant line with a missing/invalid timestamp is skipped
//!   and counted in `malformed`.
//! * `durationMs` / `duration_ms` → `duration_ms` (`ttft_ms` always `null`).
//! * `uuid` → idempotency component + metadata; `requestId` (alias
//!   `request_id`) → metadata `request_id` + idempotency fallback.
//! * `type == "result"` lines are never emitted as `UsageEvent` rows. Their
//!   structural outcome (`duration_ms`, `is_error`, `subtype`) is attached to
//!   the session's events as `usage_metadata_json.result_*`; `total_cost_usd`
//!   becomes `actual_cost_nanos` only for an unambiguous single-usage session
//!   (currency `USD`, `provider_reported_actual`, confidence `medium`, billing
//!   source `unknown`). Multi-usage sessions never attribute the aggregate:
//!   the cost stays `null` and the aggregate is stored flagged but
//!   unattributed as `usage_metadata_json.session_total_cost_usd`.
//! * `type == "user"`, `message`, `summary`, `system`, unknown/meta lines are
//!   skipped (unknown types are diagnosed by sanitized label, never content).
//!
//! ## Subagent / sidechain attribution (never fabricated)
//!
//! * `isSidechain` is treated as true only when it is the JSON boolean `true`.
//!   For a sidechain line the `parentUuid` chain is walked through the parsed
//!   entries to its root; when resolvable, `parent_session_id` = the chain
//!   root's `sessionId` (doc 19 §2.2 example: a sidechain child shares the
//!   root session id). A dangling `parentUuid` (missing target) or a cycle
//!   leaves `parent_session_id` `null` unless the filesystem hint supplies the
//!   parent from the `<session>/subagents/*.jsonl` folder layout.
//! * `agent_instance_id` = `agentId` / `agent_id` alias when present, else
//!   the topmost sidechain ancestor uuid (the subagent root uuid) for a
//!   resolvable sidechain, else the subagent file's first entry uuid when the
//!   folder hint identifies a subagent file; otherwise `null`.
//! * `agent_role` = `subagent_type` / `subagentType` alias when present.
//! * Direct-from-main children without any link keep all parent/agent fields
//!   `null`; absence is never guessed from directory names, timing or file
//!   naming outside the subagents layout above.
//!
//! ## Completeness
//!
//! Events are per request: `complete` when the usage object carries both
//! `input_tokens` and `output_tokens`; `partial` when the usage object is
//! incomplete (one of the two missing) or `stop_reason` is an error-like
//! value; `interrupted` when `stop_reason` is `interrupted`/`aborted`;
//! `unknown` when the usage object carries no recognised token field.
//!
//! ## Idempotency fingerprint
//!
//! `claude-code:<sessionId>:<uuid>`, falling back to
//! `claude-code:<sessionId>:r:<requestId>`, then
//! `claude-code:<sessionId>:<ordinal>` (1-based ordinal of emitted usage
//! events in the session), via the shared [`entry_idempotency_key`] helper
//! (deterministic, ≤ 512 chars, no content).
//!
//! ## Metadata key note
//!
//! Contract-documented structural keys `session_total_cost_usd`, `result_*`
//! and `cache_write_breakdown` are not in the shared metadata key allow-list,
//! so they are inserted after sanitising the allow-listed base object. Their
//! values are numbers, booleans or sanitized labels only — never content.
//! The shared sanitizer remains the gate for every other key.

use std::collections::{BTreeMap, HashMap};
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
    parse_rfc3339_utc_epoch_secs, BillingSource, Completeness, CostConfidence, CostProvenance,
    IntegrationEvent, UsageEvent,
};
use umr_usage::health::AdapterHealth;
use umr_usage::UsageError;

use super::{
    base_compatibility_record, collect_jsonl_files, entry_idempotency_key, json_bool, json_f64,
    json_u64, json_u64_alias, looks_like_session_id, major_units_to_nanos, non_empty_string,
    normalize_timestamp, structural_object, ParseOutcome, SHARED_SCHEMA_VERSION,
};

/// Stable adapter id.
pub const ADAPTER_ID: &str = "claude-code";
/// Human-readable display name.
pub const DISPLAY_NAME: &str = "Claude Code";
/// Adapter implementation version.
pub const ADAPTER_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Source-format tag (compatibility `supported_versions`, doc 19 §1.1).
pub const SOURCE_FORMAT: &str = "claude-code-jsonl";
/// Supported source format tags.
pub const SOURCE_FORMATS: &[&str] = &[SOURCE_FORMAT];

/// Claude Code transcript JSONL usage adapter.
#[derive(Debug, Default, Clone, Copy)]
pub struct ClaudeUsageAdapter;

/// Stable adapter id (free-function form used by all usage modules).
pub fn adapter_id() -> &'static str {
    ADAPTER_ID
}

/// Claude Code transcript JSONL pure parser: text → events + skipped/malformed
/// counts + diagnostics. Never touches the filesystem or environment and never
/// panics on malformed text.
pub fn parse_text(text: &str) -> ParseOutcome {
    parse_text_with_hint(text, &ParseHint::default())
}

// ---------------------------------------------------------------------------
// Capabilities / compatibility
// ---------------------------------------------------------------------------

/// Claude Code capability declaration (doc 19 §2.3): an explicit state for all
/// 13 required capabilities plus the usage fine-grained flags.
pub fn capabilities() -> AdapterCapabilities {
    use CapabilityState::{NotSupported, PartiallySupported, Supported};
    let mut caps = AdapterCapabilities::default();
    caps.required
        .insert(RequiredCapability::AgentIdentification, Supported);
    caps.required
        .insert(RequiredCapability::AgentVersion, PartiallySupported);
    caps.required
        .insert(RequiredCapability::ProjectIdentification, Supported);
    caps.required
        .insert(RequiredCapability::SessionIdentification, Supported);
    caps.required.insert(
        RequiredCapability::ParentSessionIdentification,
        PartiallySupported,
    );
    caps.required
        .insert(RequiredCapability::ModelIdentification, Supported);
    caps.required.insert(
        RequiredCapability::ProviderIdentification,
        PartiallySupported,
    );
    caps.required
        .insert(RequiredCapability::RequestLifecycle, PartiallySupported);
    caps.required
        .insert(RequiredCapability::TokenUsage, Supported);
    caps.required
        .insert(RequiredCapability::CostMetadata, PartiallySupported);
    caps.required
        .insert(RequiredCapability::ToolExecutionEvents, PartiallySupported);
    caps.required.insert(
        RequiredCapability::SubagentRelationships,
        PartiallySupported,
    );
    caps.required
        .insert(RequiredCapability::TaskOutcome, PartiallySupported);

    caps.tokens_input = Supported;
    caps.tokens_output = Supported;
    caps.tokens_reasoning = NotSupported;
    caps.cache_read = Supported;
    caps.cache_write = Supported;
    caps.cost_actual = PartiallySupported;
    caps.cost_estimated = PartiallySupported;
    caps.currency = PartiallySupported;
    caps.allowance_consumption = NotSupported;
    caps.ttft = NotSupported;
    caps.task_id = NotSupported;
    caps.historical_import = true;
    caps.live_events = false;
    caps.completed()
}

/// Claude Code compatibility row: the shared default registry row promoted to
/// `Experimental` because fixture-driven import is implemented (real-log
/// verification is still pending, doc 19 §2.1/§2.3).
pub fn compatibility() -> CompatibilityRecord {
    let mut record = base_compatibility_record(ADAPTER_ID);
    record.integration_status = IntegrationStatus::Experimental;
    record
}

// ---------------------------------------------------------------------------
// Detection / filesystem wrappers
// ---------------------------------------------------------------------------

/// Read-only detection over an explicit home (never ambient `$HOME`):
/// `<home>/.claude/projects/**/*.jsonl` present → `Available`; `~/.claude`
/// present without transcripts → `NoData`; absent → `NoData`.
pub fn detect_in(home: &Path) -> AdapterDetection {
    let claude_root = home.join(".claude");
    let projects_root = claude_root.join("projects");
    if !claude_root.is_dir() {
        return AdapterDetection::no_data(ADAPTER_ID, "~/.claude not found");
    }
    if !projects_root.is_dir() {
        return AdapterDetection::no_data(ADAPTER_ID, "no session transcripts under ~/.claude");
    }
    match collect_jsonl_files(&projects_root) {
        Ok(files) if !files.is_empty() => {
            AdapterDetection::available(ADAPTER_ID, projects_root.to_string_lossy().into_owned())
        }
        Ok(_) => AdapterDetection::no_data(
            ADAPTER_ID,
            "no session transcripts under ~/.claude/projects",
        ),
        Err(err) => {
            AdapterDetection::no_data(ADAPTER_ID, format!("cannot read ~/.claude/projects: {err}"))
        }
    }
}

/// Import Claude Code transcript JSONL from a file or directory tree
/// (recursive `.jsonl` discovery in deterministic sorted order).
pub fn import_from_path(path: &Path) -> Result<ImportBatch, UsageError> {
    if path.is_file() {
        return import_file(path);
    }
    if path.is_dir() {
        let files = collect_jsonl_files(path).map_err(|err| {
            UsageError::Io(format!(
                "cannot read Claude Code transcript directory: {err}"
            ))
        })?;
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
            message: "Claude Code usage path not found".to_string(),
        }],
        ..ImportBatch::default()
    })
}

/// Import Claude Code transcripts under an explicit home
/// (`<home>/.claude/projects`).
pub fn import_in(home: &Path) -> Result<ImportBatch, UsageError> {
    let projects_root = home.join(".claude").join("projects");
    if !projects_root.is_dir() {
        return Ok(ImportBatch {
            diagnostics: vec![ParseDiagnostic {
                line: None,
                message: "no Claude Code session transcripts under ~/.claude/projects".to_string(),
            }],
            ..ImportBatch::default()
        });
    }
    import_from_path(&projects_root)
}

fn import_file(path: &Path) -> Result<ImportBatch, UsageError> {
    let text = std::fs::read_to_string(path)
        .map_err(|err| UsageError::Io(format!("cannot read Claude Code transcript file: {err}")))?;
    let hint = hint_from_path(path);
    let mut outcome = parse_text_with_hint(&text, &hint);
    // Wrapper project key fill (doc 19 §1.7): per-event cwd → project key.
    for event in &mut outcome.events {
        if let Some(usage) = event.usage.as_mut() {
            if usage.project_id.is_none() {
                if let Some(cwd) = usage.cwd.clone() {
                    usage.project_id = Some(resolve_project_key(&cwd));
                }
            }
        }
    }
    Ok(ImportBatch {
        events: outcome.events,
        diagnostics: outcome.diagnostics,
        skipped: outcome.skipped + outcome.malformed,
    })
}

/// Resolve a project key for a source-reported `cwd` (doc 19 §1.7): nearest
/// ancestor containing a `.git` directory/file, else the normalised absolute
/// cwd (trailing separators trimmed). Pure string/fs-metadata read, no writes.
pub fn resolve_project_key(cwd: &str) -> String {
    let normalized = normalize_cwd(cwd);
    if normalized.is_empty() {
        return normalized;
    }
    let path = Path::new(&normalized);
    if path.is_absolute() {
        for ancestor in path.ancestors() {
            if ancestor.join(".git").exists() {
                return normalize_cwd(&ancestor.to_string_lossy());
            }
        }
    }
    normalized
}

fn normalize_cwd(cwd: &str) -> String {
    let trimmed = cwd.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let replaced = trimmed.replace('\\', "/");
    let stripped = replaced.trim_end_matches('/');
    if stripped.is_empty() {
        "/".to_string()
    } else {
        stripped.to_string()
    }
}

// ---------------------------------------------------------------------------
// Trait implementations
// ---------------------------------------------------------------------------

impl IntegrationAdapter for ClaudeUsageAdapter {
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

impl SessionLogImporter for ClaudeUsageAdapter {
    fn parse_session_log(&self, input: &SessionLogInput) -> Result<ParsedEvents, UsageError> {
        let hint = hint_from_source_name(input.source_name.as_deref());
        Ok(parse_text_with_hint(&input.content, &hint).into_parsed_events())
    }

    fn schema_version(&self) -> &str {
        SHARED_SCHEMA_VERSION
    }

    fn capabilities(&self) -> AdapterCapabilities {
        capabilities()
    }
}

impl AgentUsageAdapter for ClaudeUsageAdapter {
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

// ---------------------------------------------------------------------------
// Parse hints (pure parser input, no ambient fs/env reads)
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone)]
struct ParseHint {
    /// File name for diagnostics (never source text).
    source_name: Option<String>,
    /// Session id fallback from the file stem (`.jsonl` stripped).
    session_id_hint: Option<String>,
    /// Parent session id derived from a `<session>/subagents/<file>.jsonl`
    /// folder layout by the fs wrapper.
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
        session_id_hint: session_id_from_source_name(name),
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
        session_id_hint: session_id_from_source_name(&path.to_string_lossy()),
        parent_session_hint: parent_session_hint_from_path(path),
    }
}

fn session_id_from_source_name(name: &str) -> Option<String> {
    let path = Path::new(name);
    let base = path.file_name().and_then(|s| s.to_str()).unwrap_or(name);
    let stem = if base.len() > ".jsonl".len()
        && base[base.len() - ".jsonl".len()..].eq_ignore_ascii_case(".jsonl")
    {
        &base[..base.len() - ".jsonl".len()]
    } else {
        base
    };
    let trimmed = stem.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// `<...>/<session-id>/subagents/<agent>.jsonl` → parent session id from the
/// grandparent folder when it looks like a session id.
fn parent_session_hint_from_path(path: &Path) -> Option<String> {
    let parent = path.parent()?;
    let dir_name = parent.file_name()?.to_str()?;
    if !dir_name.eq_ignore_ascii_case("subagents") {
        return None;
    }
    let candidate = parent.parent()?.file_name()?.to_str()?;
    if looks_like_session_id(candidate) {
        Some(candidate.to_string())
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// Parser internals
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct NodeInfo {
    uuid: String,
    session_id: Option<String>,
    parent_uuid: Option<String>,
    is_sidechain: bool,
}

#[derive(Debug, Default, Clone)]
struct ResultInfo {
    total_cost_usd: Option<f64>,
    duration_ms: Option<u64>,
    is_error: Option<bool>,
    subtype: Option<String>,
}

#[derive(Debug, Default, Clone)]
struct CostFields {
    actual_cost_nanos: Option<i64>,
    estimated_cost_nanos: Option<i64>,
    currency: Option<String>,
    billing_source: BillingSource,
    cost_provenance: CostProvenance,
    cost_confidence: CostConfidence,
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

    // Pass 1: structural context (uuid graph, result entries, usage counts).
    let mut nodes: HashMap<String, NodeInfo> = HashMap::new();
    let mut results: BTreeMap<Option<String>, ResultInfo> = BTreeMap::new();
    let mut usage_counts: BTreeMap<Option<String>, usize> = BTreeMap::new();
    let mut first_entry_uuid: Option<String> = None;

    for (_, value) in &parsed_lines {
        let entry_type = entry_type_of(value);
        let session_id = line_session_id(value, hint);

        if let Some(uuid) = non_empty_string(first_value(value, &["uuid"])) {
            if first_entry_uuid.is_none() {
                first_entry_uuid = Some(uuid.clone());
            }
            let node = NodeInfo {
                uuid: uuid.clone(),
                session_id: session_id.clone(),
                parent_uuid: non_empty_string(first_value(value, &["parentUuid", "parent_uuid"])),
                is_sidechain: json_bool(first_value(value, &["isSidechain", "is_sidechain"]))
                    == Some(true),
            };
            nodes.insert(uuid, node);
        }

        match entry_type {
            "result" => {
                let info = ResultInfo {
                    total_cost_usd: json_f64(first_value(
                        value,
                        &["total_cost_usd", "totalCostUsd"],
                    )),
                    duration_ms: json_u64_alias(value, ["duration_ms", "durationMs"]),
                    is_error: json_bool(first_value(value, &["is_error", "isError"])),
                    subtype: non_empty_string(first_value(value, &["subtype"])),
                };
                results.insert(session_id.clone(), info);
            }
            "assistant" if has_message_usage(value) && resolve_timestamp(value).is_some() => {
                *usage_counts.entry(session_id).or_insert(0) += 1;
            }
            _ => {}
        }
    }

    // Pass 2: emit one UsageEvent per usage-bearing assistant line.
    let mut events: Vec<IntegrationEvent> = Vec::new();
    let mut ordinal_counts: BTreeMap<Option<String>, u64> = BTreeMap::new();

    for (line_no, value) in &parsed_lines {
        let entry_type = entry_type_of(value);
        let result = match entry_type {
            "assistant" => map_assistant_line(
                value,
                hint,
                &nodes,
                &results,
                &usage_counts,
                first_entry_uuid.as_deref(),
                &mut ordinal_counts,
            ),
            "result" => Err(EntryError::Skip(None)),
            "user" | "message" | "summary" | "system" | "meta" => Err(EntryError::Skip(None)),
            other => {
                let label = sanitize_type_label(other);
                Err(EntryError::Skip(Some(format!(
                    "unknown entry type '{label}' skipped"
                ))))
            }
        };
        apply_result(
            result,
            *line_no,
            source,
            &mut events,
            &mut skipped,
            &mut malformed,
            &mut diagnostics,
        );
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

fn entry_type_of(value: &Value) -> &str {
    value
        .get("type")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
}

fn line_session_id(value: &Value, hint: &ParseHint) -> Option<String> {
    non_empty_string(first_value(value, &["sessionId", "session_id"]))
        .or_else(|| hint.session_id_hint.clone())
}

fn has_message_usage(value: &Value) -> bool {
    value
        .get("message")
        .and_then(|m| m.get("usage"))
        .map(Value::is_object)
        .unwrap_or(false)
}

fn resolve_timestamp(value: &Value) -> Option<String> {
    value.get("timestamp").and_then(normalize_timestamp)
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

// ---------------------------------------------------------------------------
// Attribution helpers
// ---------------------------------------------------------------------------

/// Walk `parentUuid` links to the chain root. Returns `(root_session_id,
/// resolved)`; a cycle, dangling parent reference or overlong chain is
/// unresolvable (`(None, false)`), never guessed.
fn resolve_chain_root(
    nodes: &HashMap<String, NodeInfo>,
    node: &NodeInfo,
) -> (Option<String>, bool) {
    let mut current = node;
    let mut visited: Vec<String> = vec![node.uuid.clone()];
    for _ in 0..128 {
        match current.parent_uuid.as_deref() {
            None => return (current.session_id.clone(), true),
            Some(parent) => {
                if visited.iter().any(|u| u == parent) {
                    return (None, false);
                }
                visited.push(parent.to_string());
                match nodes.get(parent) {
                    Some(next) => current = next,
                    None => return (None, false),
                }
            }
        }
    }
    (None, false)
}

/// Subagent root uuid for a sidechain node without an explicit `agentId`: the
/// topmost (root-most) sidechain ancestor in the chain, including `node`
/// itself when no sidechain ancestor exists.
fn sidechain_root_uuid(nodes: &HashMap<String, NodeInfo>, node: &NodeInfo) -> Option<String> {
    let mut root: Option<&NodeInfo> = if node.is_sidechain { Some(node) } else { None };
    let mut current = node;
    let mut visited: Vec<String> = vec![node.uuid.clone()];
    for _ in 0..128 {
        match current.parent_uuid.as_deref() {
            Some(parent) => {
                if visited.iter().any(|u| u == parent) {
                    break;
                }
                visited.push(parent.to_string());
                match nodes.get(parent) {
                    Some(next) => {
                        if next.is_sidechain {
                            root = Some(next);
                        }
                        current = next;
                    }
                    None => break,
                }
            }
            None => break,
        }
    }
    root.map(|n| n.uuid.clone())
}

fn attribution_for(
    entry: &Value,
    nodes: &HashMap<String, NodeInfo>,
    hint: &ParseHint,
    first_entry_uuid: Option<&str>,
) -> (Option<String>, Option<String>, Option<String>) {
    // (parent_session_id, agent_instance_id, agent_role)
    let agent_role = non_empty_string(first_value(entry, &["subagent_type", "subagentType"]));
    let explicit_agent_id = non_empty_string(first_value(entry, &["agentId", "agent_id"]));
    let is_sidechain =
        json_bool(first_value(entry, &["isSidechain", "is_sidechain"])) == Some(true);
    let node = non_empty_string(first_value(entry, &["uuid"])).and_then(|uuid| nodes.get(&uuid));

    let mut parent_session_id: Option<String> = None;
    let mut agent_instance_id: Option<String> = None;

    match node {
        Some(node) if is_sidechain => {
            let (root_session, resolved) = resolve_chain_root(nodes, node);
            if resolved {
                parent_session_id = root_session;
                agent_instance_id = explicit_agent_id
                    .clone()
                    .or_else(|| sidechain_root_uuid(nodes, node));
            } else {
                // Dangling/cyclic chain is unresolvable: only the folder hint
                // and an explicit source-reported agentId may populate fields.
                agent_instance_id = explicit_agent_id.clone();
            }
            if parent_session_id.is_none() {
                parent_session_id = hint.parent_session_hint.clone();
            }
        }
        Some(node) => {
            if let Some(parent) = &hint.parent_session_hint {
                // `<parent-session>/subagents/<file>.jsonl` layout: the parent
                // link is explicit in the folder structure; the subagent root
                // uuid is the file's first entry uuid.
                parent_session_id = Some(parent.clone());
                agent_instance_id = explicit_agent_id
                    .clone()
                    .or_else(|| first_entry_uuid.map(str::to_string))
                    .or_else(|| Some(node.uuid.clone()));
            } else if let Some(id) = &explicit_agent_id {
                agent_instance_id = Some(id.clone());
            }
        }
        None => {
            if is_sidechain {
                parent_session_id = hint.parent_session_hint.clone();
            } else if let Some(parent) = &hint.parent_session_hint {
                parent_session_id = Some(parent.clone());
            }
            agent_instance_id = explicit_agent_id.clone();
        }
    }

    (parent_session_id, agent_instance_id, agent_role)
}

// ---------------------------------------------------------------------------
// Event mapping
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn map_assistant_line(
    value: &Value,
    hint: &ParseHint,
    nodes: &HashMap<String, NodeInfo>,
    results: &BTreeMap<Option<String>, ResultInfo>,
    usage_counts: &BTreeMap<Option<String>, usize>,
    first_entry_uuid: Option<&str>,
    ordinal_counts: &mut BTreeMap<Option<String>, u64>,
) -> Result<IntegrationEvent, EntryError> {
    let Some(message) = value.get("message").filter(|v| v.is_object()) else {
        return Err(EntryError::Skip(Some(
            "assistant entry missing message object skipped".to_string(),
        )));
    };
    let Some(usage) = message.get("usage").filter(|v| v.is_object()) else {
        return Err(EntryError::Skip(Some(
            "assistant message without usage skipped".to_string(),
        )));
    };
    let occurred_at = resolve_timestamp(value).ok_or_else(|| {
        EntryError::Malformed("usage-bearing entry missing valid timestamp".to_string())
    })?;

    let session_id = line_session_id(value, hint);
    let (parent_session_id, agent_instance_id, agent_role) =
        attribution_for(value, nodes, hint, first_entry_uuid);

    let uuid = non_empty_string(first_value(value, &["uuid"]));
    let request_id = non_empty_string(first_value(value, &["requestId", "request_id"]));
    let message_id = non_empty_string(first_value(message, &["id"]));
    let cwd = non_empty_string(value.get("cwd"));
    let agent_version = non_empty_string(value.get("version"));
    let model = non_empty_string(first_value(message, &["model", "modelId", "model_id"]));
    let provider = non_empty_string(first_value(
        message,
        &["provider", "modelProvider", "model_provider"],
    ))
    .or_else(|| non_empty_string(first_value(value, &["modelProvider", "model_provider"])));
    let stop_reason = non_empty_string(first_value(
        message,
        &["stop_reason", "stopReason", "finish_reason"],
    ))
    .or_else(|| non_empty_string(value.get("stop_reason")));
    let duration_ms = json_u64_alias(value, ["durationMs", "duration_ms"]);

    // Null-preserving token mapping (aliases tolerated per doc 19 §9.2).
    let input_tokens = json_u64_alias(usage, ["input_tokens", "inputTokens"]);
    let output_tokens = json_u64_alias(usage, ["output_tokens", "outputTokens"]);
    let cache_read_tokens = json_u64_alias(
        usage,
        [
            "cache_read_input_tokens",
            "cacheReadInputTokens",
            "cache_read",
        ],
    );
    let cache_write_tokens = json_u64_alias(
        usage,
        [
            "cache_creation_input_tokens",
            "cacheCreationInputTokens",
            "cache_write",
        ],
    );

    // Cost resolution.
    let entry_actual = json_f64(first_value(
        value,
        &["total_cost_usd", "totalCostUsd", "cost_usd", "costUsd"],
    ))
    .or_else(|| {
        json_f64(first_value(
            usage,
            &["total_cost_usd", "totalCostUsd", "cost_usd"],
        ))
    });
    let entry_estimated = json_f64(first_value(
        value,
        &["estimated_cost_usd", "estimatedCostUsd"],
    ))
    .or_else(|| {
        json_f64(first_value(
            usage,
            &["estimated_cost_usd", "estimatedCostUsd"],
        ))
    });

    let session_result = results.get(&session_id);
    let session_usage_count = usage_counts.get(&session_id).copied().unwrap_or(1).max(1);

    let mut cost = CostFields::default();
    let mut attributed_total_cost_usd: Option<f64> = None;
    if let Some(usd) = entry_actual {
        if let Some(nanos) = major_units_to_nanos(usd) {
            cost.actual_cost_nanos = Some(nanos);
            cost.currency = Some("USD".to_string());
            cost.cost_provenance = CostProvenance::ProviderReportedActual;
            cost.cost_confidence = CostConfidence::Medium;
            attributed_total_cost_usd = Some(usd);
        }
    }
    if let Some(usd) = entry_estimated {
        if let Some(nanos) = major_units_to_nanos(usd) {
            cost.estimated_cost_nanos = Some(nanos);
            if cost.cost_provenance == CostProvenance::Unknown {
                cost.cost_provenance = CostProvenance::CatalogEstimate;
                cost.cost_confidence = CostConfidence::Medium;
            }
            if cost.currency.is_none() {
                cost.currency = Some("USD".to_string());
            }
        }
    }
    let mut session_total_cost_usd: Option<f64> = None;
    if cost.actual_cost_nanos.is_none() {
        if let Some(total) = session_result.and_then(|r| r.total_cost_usd) {
            if session_usage_count == 1 {
                if let Some(nanos) = major_units_to_nanos(total) {
                    cost.actual_cost_nanos = Some(nanos);
                    cost.currency = Some("USD".to_string());
                    cost.cost_provenance = CostProvenance::ProviderReportedActual;
                    cost.cost_confidence = CostConfidence::Medium;
                    attributed_total_cost_usd = Some(total);
                }
            } else {
                // Multi-request session: aggregate cost is flagged in metadata
                // and never attributed to a single request row.
                session_total_cost_usd = Some(total);
            }
        }
    }

    let completeness = completeness_for(usage, stop_reason.as_deref());

    // Idempotency key: uuid → r:<requestId> → 1-based session ordinal.
    let ordinal = {
        let counter = ordinal_counts.entry(session_id.clone()).or_insert(0);
        *counter += 1;
        *counter
    };
    let component = if let Some(uuid) = &uuid {
        uuid.clone()
    } else if let Some(request_id) = &request_id {
        format!("r:{request_id}")
    } else {
        ordinal.to_string()
    };
    let idempotency_key =
        entry_idempotency_key(ADAPTER_ID, session_id.as_deref(), Some(component.as_str()));

    // Structural usage blob (null-preserving; only mapped numeric fields).
    let usage_struct = structural_usage(
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens,
    );

    // Result outcome metadata (evidence only; never a UsageEvent row).
    let result_duration_ms = session_result.and_then(|r| r.duration_ms);
    let result_is_error = session_result.and_then(|r| r.is_error);
    let result_subtype = session_result
        .and_then(|r| r.subtype.clone())
        .map(|s| sanitize_type_label(&s));

    let metadata = claude_metadata(
        vec![
            ("kind", Some(json!("assistant_message"))),
            ("type", Some(json!("assistant"))),
            ("id", uuid.clone().map(Value::String)),
            ("message_id", message_id.clone().map(Value::String)),
            ("role", Some(json!("assistant"))),
            ("session_id", session_id.clone().map(Value::String)),
            (
                "parent_session_id",
                parent_session_id.clone().map(Value::String),
            ),
            (
                "agent_instance_id",
                agent_instance_id.clone().map(Value::String),
            ),
            ("agent_role", agent_role.clone().map(Value::String)),
            ("cwd", cwd.clone().map(Value::String)),
            ("version", agent_version.clone().map(Value::String)),
            ("provider", provider.clone().map(Value::String)),
            ("model", model.clone().map(Value::String)),
            ("request_id", request_id.clone().map(Value::String)),
            ("stop_reason", stop_reason.clone().map(Value::String)),
            ("duration_ms", duration_ms.map(|v| json!(v))),
            ("usage", usage_struct.clone()),
            (
                "total_cost_usd",
                attributed_total_cost_usd.map(|v| json!(v)),
            ),
        ],
        vec![
            ("cache_write_breakdown", cache_write_breakdown(usage)),
            (
                "session_total_cost_usd",
                session_total_cost_usd.map(|v| json!(v)),
            ),
            ("result_duration_ms", result_duration_ms.map(|v| json!(v))),
            ("result_is_error", result_is_error.map(|v| json!(v))),
            ("result_subtype", result_subtype.map(Value::String)),
        ],
    );

    let raw_source_json = structural_object(vec![
        ("type", Some(json!("assistant"))),
        ("id", uuid.map(Value::String)),
        ("session_id", session_id.clone().map(Value::String)),
        (
            "parent_session_id",
            parent_session_id.clone().map(Value::String),
        ),
        ("cwd", cwd.clone().map(Value::String)),
        ("version", agent_version.clone().map(Value::String)),
        ("timestamp", Some(json!(occurred_at))),
        ("model", model.clone().map(Value::String)),
        ("role", Some(json!("assistant"))),
        ("request_id", request_id.map(Value::String)),
        ("message_id", message_id.map(Value::String)),
        ("stop_reason", stop_reason.clone().map(Value::String)),
        ("duration_ms", duration_ms.map(|v| json!(v))),
        ("usage", usage_struct),
        (
            "total_cost_usd",
            attributed_total_cost_usd.map(|v| json!(v)),
        ),
    ]);

    let event = UsageEvent {
        id: String::new(),
        idempotency_key: Some(idempotency_key),
        occurred_at,
        ingested_at: String::new(),
        source: "agent".to_string(),
        adapter_id: ADAPTER_ID.to_string(),
        adapter_version: Some(ADAPTER_VERSION.to_string()),
        adapter_schema_version: Some(SHARED_SCHEMA_VERSION.to_string()),
        provider_id: None,
        provider_endpoint: None,
        model_id: model.clone(),
        model_version: None,
        agent_id: Some(ADAPTER_ID.to_string()),
        agent_version,
        agent_role,
        project_id: None,
        cwd,
        session_id,
        parent_session_id,
        agent_instance_id,
        task_id: None,
        agent_vendor: Some("Anthropic".to_string()),
        agent_application: Some(DISPLAY_NAME.to_string()),
        model_provider: provider,
        inference_endpoint: None,
        model_identifier: model,
        billing_provider: None,
        input_tokens,
        output_tokens,
        reasoning_tokens: None,
        cache_read_tokens,
        cache_write_tokens,
        request_count: 1,
        duration_ms,
        ttft_ms: None,
        tokens_per_second: None,
        actual_cost_nanos: cost.actual_cost_nanos,
        estimated_cost_nanos: cost.estimated_cost_nanos,
        currency: cost.currency,
        billing_source: cost.billing_source,
        cost_provenance: cost.cost_provenance,
        cost_confidence: cost.cost_confidence,
        allowance_consumption: None,
        usage_metadata_json: metadata,
        raw_source_json,
        completeness,
    };

    Ok(IntegrationEvent::from_usage(
        ADAPTER_ID,
        SHARED_SCHEMA_VERSION,
        event,
    ))
}

fn structural_usage(
    input: Option<u64>,
    output: Option<u64>,
    cache_read: Option<u64>,
    cache_write: Option<u64>,
) -> Option<Value> {
    structural_object(vec![
        ("input", input.map(|v| json!(v))),
        ("output", output.map(|v| json!(v))),
        ("cache_read", cache_read.map(|v| json!(v))),
        ("cache_write", cache_write.map(|v| json!(v))),
    ])
}

fn cache_write_breakdown(usage: &Value) -> Option<Value> {
    let cache_creation = usage
        .get("cache_creation")
        .or_else(|| usage.get("cacheCreation"))?
        .as_object()?;
    let five_min = json_u64(cache_creation.get("ephemeral_5m_input_tokens"));
    let one_hour = json_u64(cache_creation.get("ephemeral_1h_input_tokens"));
    let mut map = Map::new();
    if let Some(value) = five_min {
        map.insert("ephemeral_5m_input_tokens".to_string(), json!(value));
    }
    if let Some(value) = one_hour {
        map.insert("ephemeral_1h_input_tokens".to_string(), json!(value));
    }
    if map.is_empty() {
        None
    } else {
        Some(Value::Object(map))
    }
}

/// Build sanitized structural metadata from allow-listed pairs, then append
/// contract-documented structural extras (numbers/booleans/sanitized labels).
fn claude_metadata(
    allowlisted: Vec<(&str, Option<Value>)>,
    extras: Vec<(&str, Option<Value>)>,
) -> Option<Value> {
    let mut map = match structural_object(allowlisted) {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    for (key, value) in extras {
        if let Some(value) = value {
            if !value.is_null() {
                map.insert(key.to_string(), value);
            }
        }
    }
    if map.is_empty() {
        None
    } else {
        Some(Value::Object(map))
    }
}

fn completeness_for(usage: &Value, stop_reason: Option<&str>) -> Completeness {
    match stop_reason {
        Some("interrupted") | Some("aborted") => return Completeness::Interrupted,
        Some("error") | Some("pending") | Some("deferred") => return Completeness::Partial,
        _ => {}
    }
    let input = json_u64_alias(usage, ["input_tokens", "inputTokens"]);
    let output = json_u64_alias(usage, ["output_tokens", "outputTokens"]);
    let has_any_cache = json_u64_alias(
        usage,
        [
            "cache_read_input_tokens",
            "cacheReadInputTokens",
            "cache_creation_input_tokens",
            "cacheCreationInputTokens",
        ],
    )
    .is_some();
    match (input.is_some(), output.is_some()) {
        (true, true) => Completeness::Complete,
        (false, false) if !has_any_cache => Completeness::Unknown,
        _ => Completeness::Partial,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::test_support::{fixture_text, TempHome};
    use umr_usage::adapter::DetectionStatus;
    use umr_usage::event::IntegrationEvent as Event;
    use umr_usage::ingest::prepare_integration_event;

    fn usage_of(event: &Event) -> &UsageEvent {
        event.usage.as_ref().expect("inference event carries usage")
    }

    const MAIN_SESSION: &str = "c1111111-1111-4111-8111-111111111111";

    #[test]
    fn main_fixture_maps_tokens_cache_model_cwd_and_sidechain() {
        let outcome = parse_text(&fixture_text("claude_code.jsonl"));
        assert_eq!(outcome.events.len(), 2, "events: {:#?}", outcome.events);
        assert_eq!(outcome.skipped, 2, "user + result skipped");
        assert_eq!(outcome.malformed, 0);
        assert!(outcome.diagnostics.is_empty());

        for event in &outcome.events {
            event.validate().expect("valid integration event");
            usage_of(event).validate().expect("valid usage event");
            assert_eq!(event.event_kind.as_str(), "inference");
            assert_eq!(event.adapter_id, "claude-code");
            assert_eq!(event.adapter_schema_version, SHARED_SCHEMA_VERSION);
        }

        // Assistant request 1 (main chain).
        let first = usage_of(&outcome.events[0]);
        assert_eq!(
            first.idempotency_key.as_deref(),
            Some("claude-code:c1111111-1111-4111-8111-111111111111:c0000002-0000-4000-8000-000000000002")
        );
        assert_eq!(first.occurred_at, "2026-12-20T09:10:03.000Z");
        assert_eq!(first.source, "agent");
        assert_eq!(first.adapter_id, "claude-code");
        assert_eq!(
            first.adapter_schema_version.as_deref(),
            Some(SHARED_SCHEMA_VERSION)
        );
        assert_eq!(first.agent_id.as_deref(), Some("claude-code"));
        assert_eq!(first.agent_vendor.as_deref(), Some("Anthropic"));
        assert_eq!(first.agent_application.as_deref(), Some("Claude Code"));
        assert_eq!(first.agent_version.as_deref(), Some("2.1.268"));
        assert_eq!(first.session_id.as_deref(), Some(MAIN_SESSION));
        assert_eq!(first.parent_session_id, None);
        assert_eq!(first.agent_instance_id, None);
        assert_eq!(first.agent_role, None);
        assert_eq!(first.cwd.as_deref(), Some("/home/dev/demo-project"));
        assert_eq!(first.project_id, None, "pure parser leaves project_id null");
        assert_eq!(
            first.model_identifier.as_deref(),
            Some("claude-example-sonnet")
        );
        assert_eq!(first.model_id.as_deref(), Some("claude-example-sonnet"));
        assert_eq!(first.model_provider, None);
        assert_eq!(first.provider_id, None);
        assert_eq!(first.input_tokens, Some(1200));
        assert_eq!(first.output_tokens, Some(340));
        assert_eq!(first.cache_write_tokens, Some(500));
        assert_eq!(first.cache_read_tokens, Some(800));
        assert_eq!(first.reasoning_tokens, None);
        assert_eq!(first.request_count, 1);
        assert_eq!(first.duration_ms, None);
        assert_eq!(first.ttft_ms, None);
        assert_eq!(
            first.actual_cost_nanos, None,
            "multi-request result cost not attributed"
        );
        assert_eq!(first.estimated_cost_nanos, None);
        assert_eq!(first.currency, None);
        assert_eq!(first.billing_source, BillingSource::Unknown);
        assert_eq!(first.cost_provenance, CostProvenance::Unknown);
        assert_eq!(first.cost_confidence, CostConfidence::Unknown);
        assert_eq!(first.completeness, Completeness::Complete);

        let meta = first.usage_metadata_json.as_ref().unwrap();
        assert_eq!(meta["kind"], "assistant_message");
        assert_eq!(meta["type"], "assistant");
        assert_eq!(meta["id"], "c0000002-0000-4000-8000-000000000002");
        assert_eq!(meta["message_id"], "msg_synth_claude_0001");
        assert_eq!(meta["request_id"], "req_synth_claude_0001");
        assert_eq!(meta["role"], "assistant");
        assert_eq!(meta["stop_reason"], "end_turn");
        assert_eq!(meta["session_id"], MAIN_SESSION);
        assert_eq!(meta["cwd"], "/home/dev/demo-project");
        assert_eq!(meta["version"], "2.1.268");
        assert_eq!(meta["model"], "claude-example-sonnet");
        let total = meta["session_total_cost_usd"].as_f64().unwrap();
        assert!((total - 0.0123).abs() < 1e-9, "total was {total}");
        assert_eq!(meta["result_duration_ms"], 1800);
        assert_eq!(meta["result_is_error"], false);
        assert_eq!(meta["result_subtype"], "success");
        assert!(meta.get("total_cost_usd").is_none());
        let raw = first.raw_source_json.as_ref().unwrap();
        assert_eq!(raw["type"], "assistant");
        assert_eq!(raw["id"], "c0000002-0000-4000-8000-000000000002");
        assert_eq!(raw["session_id"], MAIN_SESSION);
        assert_eq!(raw["request_id"], "req_synth_claude_0001");
        assert_eq!(raw["timestamp"], "2026-12-20T09:10:03.000Z");

        // Assistant request 2 (sidechain).
        let second = usage_of(&outcome.events[1]);
        assert_eq!(
            second.idempotency_key.as_deref(),
            Some("claude-code:c1111111-1111-4111-8111-111111111111:c0000003-0000-4000-8000-000000000003")
        );
        assert_eq!(second.occurred_at, "2026-12-20T09:10:05.000Z");
        assert_eq!(second.session_id.as_deref(), Some(MAIN_SESSION));
        assert_eq!(second.parent_session_id.as_deref(), Some(MAIN_SESSION));
        assert_eq!(second.agent_instance_id.as_deref(), Some("sub_synth_0001"));
        assert_eq!(second.agent_role, None);
        assert_eq!(
            second.model_identifier.as_deref(),
            Some("claude-example-haiku")
        );
        assert_eq!(second.model_id.as_deref(), Some("claude-example-haiku"));
        assert_eq!(second.input_tokens, Some(300));
        assert_eq!(second.output_tokens, Some(90));
        assert_eq!(
            second.cache_write_tokens,
            Some(0),
            "explicit zero preserved"
        );
        assert_eq!(second.cache_read_tokens, Some(120));
        assert_eq!(second.reasoning_tokens, None);
        assert_eq!(second.completeness, Completeness::Complete);
        let meta = second.usage_metadata_json.as_ref().unwrap();
        assert_eq!(meta["request_id"], "req_synth_claude_0002");
        assert_eq!(meta["session_total_cost_usd"], 0.0123);
        assert_eq!(meta["result_is_error"], false);
    }

    #[test]
    fn missing_fixture_preserves_nulls_and_skips_non_usage_lines() {
        let outcome = parse_text(&fixture_text("claude_code_missing.jsonl"));
        assert_eq!(outcome.events.len(), 1);
        assert_eq!(outcome.skipped, 3); // assistant without usage, unknown type, result
        assert_eq!(outcome.malformed, 0);
        let diag_lines: Vec<Option<usize>> = outcome.diagnostics.iter().map(|d| d.line).collect();
        assert_eq!(diag_lines, vec![Some(2), Some(3)]);
        assert!(outcome
            .diagnostics
            .iter()
            .any(|d| d.message.contains("without usage")));
        assert!(outcome
            .diagnostics
            .iter()
            .any(|d| d.message.contains("unknown entry type")));

        let event = usage_of(&outcome.events[0]);
        assert_eq!(
            event.idempotency_key.as_deref(),
            Some("claude-code:d1111111-1111-4111-8111-111111111111:d0000001-0000-4000-8000-000000000001")
        );
        assert_eq!(
            event.session_id.as_deref(),
            Some("d1111111-1111-4111-8111-111111111111")
        );
        assert_eq!(event.cwd.as_deref(), Some("/home/dev/demo-project"));
        assert_eq!(event.agent_version, None);
        assert_eq!(
            event.model_identifier.as_deref(),
            Some("claude-example-sonnet")
        );
        assert_eq!(event.model_id.as_deref(), Some("claude-example-sonnet"));
        assert_eq!(event.model_provider, None);
        assert_eq!(event.input_tokens, Some(400));
        assert_eq!(event.output_tokens, Some(80));
        assert_eq!(
            event.cache_read_tokens, None,
            "absent cache read stays null"
        );
        assert_eq!(
            event.cache_write_tokens, None,
            "absent cache write stays null"
        );
        assert_eq!(event.reasoning_tokens, None);
        assert_eq!(event.actual_cost_nanos, None);
        assert_eq!(event.estimated_cost_nanos, None);
        assert_eq!(event.currency, None);
        assert_eq!(event.billing_source, BillingSource::Unknown);
        assert_eq!(event.cost_provenance, CostProvenance::Unknown);
        assert_eq!(event.cost_confidence, CostConfidence::Unknown);
        assert_eq!(event.completeness, Completeness::Complete);
        let meta = event.usage_metadata_json.as_ref().unwrap();
        assert_eq!(meta["kind"], "assistant_message");
        assert_eq!(meta["result_subtype"], "error_during_execution");
        assert_eq!(meta["result_is_error"], true);
        assert!(meta.get("session_total_cost_usd").is_none());
    }

    #[test]
    fn sidechain_chain_attribution_and_unresolvable_parent() {
        let text = concat!(
            r#"{"type":"user","uuid":"u1","parentUuid":null,"sessionId":"s-main","timestamp":"2026-12-20T09:00:00.000Z","cwd":"/work/a"}"#,
            "\n",
            r#"{"type":"assistant","uuid":"m1","parentUuid":"u1","sessionId":"s-main","timestamp":"2026-12-20T09:00:01.000Z","cwd":"/work/a","isSidechain":false,"message":{"role":"assistant","model":"claude-a","usage":{"input_tokens":10,"output_tokens":5}}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"sc1","parentUuid":"m1","sessionId":"s-main","timestamp":"2026-12-20T09:00:02.000Z","cwd":"/work/a","isSidechain":true,"subagent_type":"explore","message":{"role":"assistant","model":"claude-b","usage":{"input_tokens":20,"output_tokens":6}}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"sc2","parentUuid":"sc1","sessionId":"s-main","timestamp":"2026-12-20T09:00:03.000Z","cwd":"/work/a","isSidechain":true,"message":{"role":"assistant","model":"claude-b","usage":{"input_tokens":21,"output_tokens":7}}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"sc3","parentUuid":"dangling-uuid","sessionId":"s-main","timestamp":"2026-12-20T09:00:04.000Z","cwd":"/work/a","isSidechain":true,"message":{"role":"assistant","model":"claude-b","usage":{"input_tokens":22,"output_tokens":8}}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"m2","parentUuid":"sc1","sessionId":"s-main","timestamp":"2026-12-20T09:00:05.000Z","cwd":"/work/a","isSidechain":false,"message":{"role":"assistant","model":"claude-a","usage":{"input_tokens":11,"output_tokens":4}}}"#
        );
        let outcome = parse_text(text);
        assert_eq!(outcome.events.len(), 5);
        assert_eq!(outcome.skipped, 1);
        assert_eq!(outcome.malformed, 0);

        // m1: main chain, no parent/agent attribution.
        let m1 = usage_of(&outcome.events[0]);
        assert_eq!(m1.parent_session_id, None);
        assert_eq!(m1.agent_instance_id, None);
        assert_eq!(m1.agent_role, None);

        // sc1: root session chain resolves; agent_instance = own uuid (root
        // sidechain ancestor), role from subagent_type.
        let sc1 = usage_of(&outcome.events[1]);
        assert_eq!(sc1.parent_session_id.as_deref(), Some("s-main"));
        assert_eq!(sc1.agent_instance_id.as_deref(), Some("sc1"));
        assert_eq!(sc1.agent_role.as_deref(), Some("explore"));

        // sc2: child of sc1 shares the same subagent root uuid (sc1).
        let sc2 = usage_of(&outcome.events[2]);
        assert_eq!(sc2.parent_session_id.as_deref(), Some("s-main"));
        assert_eq!(sc2.agent_instance_id.as_deref(), Some("sc1"));
        assert_eq!(sc2.agent_role, None);

        // sc3: dangling parentUuid → unresolvable → parent/agent stay null
        // (never guessed from time or naming).
        let sc3 = usage_of(&outcome.events[3]);
        assert_eq!(sc3.parent_session_id, None);
        assert_eq!(sc3.agent_instance_id, None);

        // m2: non-sidechain main entry never inherits a parent link even when
        // its parentUuid points into a sidechain.
        let m2 = usage_of(&outcome.events[4]);
        assert_eq!(m2.parent_session_id, None);
        assert_eq!(m2.agent_instance_id, None);
    }

    #[test]
    fn subagent_folder_layout_sets_parent_from_hint() {
        let home = TempHome::new("claude-subagent");
        let parent = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let line = r#"{"type":"assistant","uuid":"sa1","parentUuid":null,"timestamp":"2026-12-20T09:01:00.000Z","cwd":"/work/a","isSidechain":false,"message":{"role":"assistant","model":"claude-b","usage":{"input_tokens":5,"output_tokens":2}}}"#;
        let path = home.create_file(
            &format!(".claude/projects/-work-a/{parent}/subagents/agent-001.jsonl"),
            line,
        );
        let batch = import_from_path(&path).unwrap();
        assert_eq!(batch.events.len(), 1);
        let event = usage_of(&batch.events[0]);
        assert_eq!(event.parent_session_id.as_deref(), Some(parent));
        assert_eq!(event.session_id.as_deref(), Some("agent-001"));
        assert_eq!(event.agent_instance_id.as_deref(), Some("sa1"));
        assert_eq!(event.project_id.as_deref(), Some("/work/a"));
    }

    #[test]
    fn malformed_and_truncated_lines_are_skipped_counted_and_diagnosed() {
        let text = concat!(
            r#"{"type":"assistant","uuid":"ok1","sessionId":"s-m","timestamp":"2026-12-20T09:00:01.000Z","message":{"role":"assistant","model":"claude-a","usage":{"input_tokens":1,"output_tokens":2}}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"bad-ts","sessionId":"s-m","timestamp":"not-a-time","message":{"role":"assistant","model":"claude-a","usage":{"input_tokens":3,"output_tokens":4}}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"no-ts","sessionId":"s-m","message":{"role":"assistant","model":"claude-a","usage":{"input_tokens":5,"output_tokens":6}}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"truncated","sessionId":"s-m","timestamp":"2026-12-20T09:00:05.000Z","message":{"role":"assistant","usage":{"input_tokens":7"#,
            "\n",
            "junk line not json",
            "\n",
            r#"[1,2,3]"#
        );
        let outcome = parse_text(text);
        assert_eq!(outcome.events.len(), 1);
        assert_eq!(outcome.malformed, 5);
        assert_eq!(outcome.skipped, 0);
        assert!(outcome
            .diagnostics
            .iter()
            .any(|d| d.message.contains("missing valid timestamp")));
        assert!(outcome
            .diagnostics
            .iter()
            .any(|d| d.message.contains("invalid JSON")));
        assert!(outcome
            .diagnostics
            .iter()
            .any(|d| d.message.contains("non-object JSON")));
        // Diagnostics never echo source text.
        let diags = serde_json::to_string(&outcome.diagnostics).unwrap();
        assert!(!diags.contains("junk line"));
        let event = usage_of(&outcome.events[0]);
        assert_eq!(event.input_tokens, Some(1));
        assert_eq!(event.output_tokens, Some(2));

        let health = outcome.health(ADAPTER_ID, SHARED_SCHEMA_VERSION, "2026-12-20T12:00:00Z");
        assert_eq!(health.ok_count, 1);
        assert_eq!(health.error_count, 5);
        assert_eq!(health.status.as_deref(), Some("degraded"));
    }

    #[test]
    fn reimport_is_idempotent_with_unique_keys_and_prepares_for_ingest() {
        for fixture in ["claude_code.jsonl", "claude_code_missing.jsonl"] {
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
                assert!(key.starts_with("claude-code:"));
                let prepared =
                    prepare_integration_event(event.clone()).expect("prepares for ingest");
                assert_eq!(prepared.idempotency_key(), key);
            }
        }
    }

    #[test]
    fn idempotency_fallbacks_request_id_then_session_ordinal() {
        let text = concat!(
            r#"{"type":"assistant","sessionId":"s-f","timestamp":"2026-12-20T09:00:01.000Z","requestId":"req_1","message":{"role":"assistant","model":"m","usage":{"input_tokens":1,"output_tokens":2}}}"#,
            "\n",
            r#"{"type":"assistant","sessionId":"s-f","timestamp":"2026-12-20T09:00:02.000Z","message":{"role":"assistant","model":"m","usage":{"input_tokens":2,"output_tokens":3}}}"#,
            "\n",
            r#"{"type":"assistant","sessionId":"s-f","timestamp":"2026-12-20T09:00:03.000Z","message":{"role":"assistant","model":"m","usage":{"input_tokens":3,"output_tokens":4}}}"#
        );
        let outcome = parse_text(text);
        assert_eq!(outcome.events.len(), 3);
        assert_eq!(
            usage_of(&outcome.events[0]).idempotency_key.as_deref(),
            Some("claude-code:s-f:r:req_1")
        );
        assert_eq!(
            usage_of(&outcome.events[1]).idempotency_key.as_deref(),
            Some("claude-code:s-f:2")
        );
        assert_eq!(
            usage_of(&outcome.events[2]).idempotency_key.as_deref(),
            Some("claude-code:s-f:3")
        );

        // Session id fallback from the source file stem when absent on lines.
        let adapter = ClaudeUsageAdapter;
        let parsed = adapter
            .parse_session_log(&SessionLogInput::with_name(
                "sess-stem.jsonl",
                r#"{"type":"assistant","timestamp":"2026-12-20T09:00:01.000Z","message":{"role":"assistant","usage":{"input_tokens":1,"output_tokens":2}}}"#,
            ))
            .unwrap();
        assert_eq!(parsed.events.len(), 1);
        let event = usage_of(&parsed.events[0]);
        assert_eq!(event.session_id.as_deref(), Some("sess-stem"));
        assert_eq!(
            event.idempotency_key.as_deref(),
            Some("claude-code:sess-stem:1")
        );
    }

    #[test]
    fn single_usage_result_total_cost_becomes_actual_with_provenance() {
        let text = concat!(
            r#"{"type":"assistant","uuid":"u-cost","parentUuid":null,"sessionId":"s-cost","timestamp":"2026-12-20T10:02:44.000Z","cwd":"/work/c","version":"2.1.268","requestId":"req_cost","message":{"role":"assistant","model":"claude-sonnet-4-5","usage":{"input_tokens":900,"output_tokens":210,"cache_creation_input_tokens":0,"cache_read_input_tokens":0},"stop_reason":"end_turn"}}"#,
            "\n",
            r#"{"type":"result","subtype":"success","is_error":false,"duration_ms":950,"sessionId":"s-cost","total_cost_usd":0.0042,"uuid":"r-cost","timestamp":"2026-12-20T10:02:45.000Z"}"#
        );
        let outcome = parse_text(text);
        assert_eq!(outcome.events.len(), 1);
        let event = usage_of(&outcome.events[0]);
        assert_eq!(
            event.idempotency_key.as_deref(),
            Some("claude-code:s-cost:u-cost")
        );
        assert_eq!(event.actual_cost_nanos, Some(4_200_000));
        assert_eq!(event.estimated_cost_nanos, None);
        assert_eq!(event.currency.as_deref(), Some("USD"));
        assert_eq!(event.billing_source, BillingSource::Unknown);
        assert_eq!(
            event.cost_provenance,
            CostProvenance::ProviderReportedActual
        );
        assert_eq!(event.cost_confidence, CostConfidence::Medium);
        assert_eq!(event.completeness, Completeness::Complete);
        assert_eq!(event.cache_write_tokens, Some(0));
        assert_eq!(event.cache_read_tokens, Some(0));
        let meta = event.usage_metadata_json.as_ref().unwrap();
        assert_eq!(meta["total_cost_usd"], 0.0042);
        assert!(meta.get("session_total_cost_usd").is_none());
        assert_eq!(meta["result_duration_ms"], 950);
        assert_eq!(meta["result_is_error"], false);
        assert_eq!(meta["result_subtype"], "success");
    }

    #[test]
    fn partial_usage_and_aliases_map_without_fabricated_zeros() {
        let text = concat!(
            r#"{"type":"assistant","uuid":"p1","sessionId":"s-p","timestamp":"2026-12-20T11:00:00.000Z","cwd":"/work/p","durationMs":250,"modelProvider":"anthropic-direct","subagent_type":"planner","requestId":"req_p1","message":{"role":"assistant","model":"claude-x","usage":{"inputTokens":640,"cacheCreationInputTokens":12,"cacheReadInputTokens":8,"cache_creation":{"ephemeral_5m_input_tokens":7,"ephemeral_1h_input_tokens":5}},"stop_reason":"max_tokens"}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"p2","sessionId":"s-p","timestamp":"2026-12-20T11:00:01.000Z","cwd":"/work/p","message":{"role":"assistant","model":"claude-x","usage":{"output_tokens":9}},"stop_reason":"interrupted"}"#,
            "\n",
            r#"{"type":"assistant","uuid":"p3","sessionId":"s-p","timestamp":"2026-12-20T11:00:02.000Z","cwd":"/work/p","message":{"role":"assistant","model":"claude-x","usage":{"service_tier":"standard"}}}"#
        );
        let outcome = parse_text(text);
        assert_eq!(outcome.events.len(), 3);

        let p1 = usage_of(&outcome.events[0]);
        assert_eq!(p1.input_tokens, Some(640));
        assert_eq!(p1.output_tokens, None, "absent output stays null");
        assert_eq!(p1.cache_write_tokens, Some(12));
        assert_eq!(p1.cache_read_tokens, Some(8));
        assert_eq!(p1.reasoning_tokens, None);
        assert_eq!(p1.duration_ms, Some(250));
        assert_eq!(p1.ttft_ms, None);
        assert_eq!(p1.model_provider.as_deref(), Some("anthropic-direct"));
        assert_eq!(p1.provider_id, None);
        assert_eq!(p1.agent_role.as_deref(), Some("planner"));
        assert_eq!(p1.completeness, Completeness::Partial);
        let meta = p1.usage_metadata_json.as_ref().unwrap();
        assert_eq!(meta["request_id"], "req_p1");
        assert_eq!(meta["duration_ms"], 250);
        assert_eq!(
            meta["cache_write_breakdown"]["ephemeral_5m_input_tokens"],
            7
        );
        assert_eq!(
            meta["cache_write_breakdown"]["ephemeral_1h_input_tokens"],
            5
        );
        assert!(meta.get("total_cost_usd").is_none());

        let p2 = usage_of(&outcome.events[1]);
        assert_eq!(p2.input_tokens, None);
        assert_eq!(p2.output_tokens, Some(9));
        assert_eq!(p2.completeness, Completeness::Interrupted);

        let p3 = usage_of(&outcome.events[2]);
        assert_eq!(p3.input_tokens, None);
        assert_eq!(p3.output_tokens, None);
        assert_eq!(p3.cache_read_tokens, None);
        assert_eq!(p3.cache_write_tokens, None);
        assert_eq!(p3.completeness, Completeness::Unknown);
    }

    #[test]
    fn prompt_content_canaries_never_appear_in_events_or_diagnostics() {
        let canaries = [
            "UMR_PROMPT_CANARY_SYNTHETIC",
            "Synthetic answer A.",
            "Synthetic sidechain answer.",
            "Synthetic answer with no usage block.",
            "Synthetic prompt",
        ];
        for fixture in ["claude_code.jsonl", "claude_code_missing.jsonl"] {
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
                "{fixture}: content key"
            );
            assert!(
                !serialized.contains("\"toolUseResult\""),
                "{fixture}: toolUseResult key"
            );
        }
    }

    #[test]
    fn detect_absent_home_is_no_data_and_temp_home_multiproject() {
        let home = TempHome::new("claude-absent");
        let detection = detect_in(home.path());
        assert_eq!(detection.status, DetectionStatus::NoData);
        assert_eq!(detection.adapter_id, ADAPTER_ID);
        assert!(detection.source_path.is_none());
        assert!(detection.detail.is_some());
        assert_eq!(
            ClaudeUsageAdapter.detect(home.path()).status,
            DetectionStatus::NoData
        );
        let batch = import_in(home.path()).unwrap();
        assert!(batch.events.is_empty());
        assert!(!batch.diagnostics.is_empty());

        // `~/.claude` exists without transcripts → still NoData.
        home.create_file(".claude/settings.json", "{}");
        assert_eq!(detect_in(home.path()).status, DetectionStatus::NoData);
        // `~/.claude/projects` exists but is empty → NoData.
        home.create_file(".claude/projects/.keep", "");
        assert_eq!(detect_in(home.path()).status, DetectionStatus::NoData);

        // Two projects / sessions in one home stay separate.
        let main = fixture_text("claude_code.jsonl");
        let other = r#"{"type":"assistant","uuid":"o1","parentUuid":null,"sessionId":"s-other","timestamp":"2026-12-20T09:30:00.000Z","cwd":"/home/dev/other-project","version":"2.1.268","message":{"role":"assistant","model":"claude-other","usage":{"input_tokens":50,"output_tokens":10}}}"#;
        home.create_file(
            ".claude/projects/-home-dev-demo-project/c1111111-1111-4111-8111-111111111111.jsonl",
            &main,
        );
        home.create_file(
            ".claude/projects/-home-dev-other-project/s-other.jsonl",
            other,
        );

        let detection = detect_in(home.path());
        assert_eq!(detection.status, DetectionStatus::Available);
        assert!(detection.source_path.is_some());

        let batch = import_in(home.path()).unwrap();
        assert_eq!(batch.events.len(), 3);
        let mut by_session: std::collections::BTreeMap<String, Vec<&UsageEvent>> =
            Default::default();
        for event in &batch.events {
            let usage = usage_of(event);
            by_session
                .entry(usage.session_id.clone().unwrap_or_default())
                .or_default()
                .push(usage);
        }
        assert_eq!(by_session.len(), 2);
        let main_events = &by_session[MAIN_SESSION];
        assert_eq!(main_events.len(), 2);
        assert_eq!(
            main_events[0].project_id.as_deref(),
            Some("/home/dev/demo-project")
        );
        assert!(main_events
            .iter()
            .all(|u| u.cwd.as_deref() == Some("/home/dev/demo-project")));
        let other_events = &by_session["s-other"];
        assert_eq!(other_events.len(), 1);
        assert_eq!(other_events[0].parent_session_id, None);
        assert_eq!(
            other_events[0].project_id.as_deref(),
            Some("/home/dev/other-project")
        );

        // since/limit/dry_run contract through AgentUsageAdapter::import.
        let limited = ClaudeUsageAdapter
            .import(&ImportContext {
                home: home.path().to_path_buf(),
                since: Some("2026-12-20T09:20:00Z".to_string()),
                dry_run: true,
                limit: Some(1),
            })
            .unwrap();
        assert_eq!(limited.events.len(), 1);
        assert_eq!(
            usage_of(&limited.events[0]).session_id.as_deref(),
            Some("s-other")
        );

        // SessionLogImporter parse_session_log matches parse_text.
        let parsed = ClaudeUsageAdapter
            .parse_session_log(&SessionLogInput::new(main.to_string()))
            .unwrap();
        assert_eq!(parsed.events.len(), 2);
    }

    #[test]
    fn capabilities_compatibility_and_trait_surface_are_declared() {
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
            caps.state(RequiredCapability::AgentIdentification),
            CapabilityState::Supported
        );
        assert_eq!(
            caps.state(RequiredCapability::AgentVersion),
            CapabilityState::PartiallySupported
        );
        assert_eq!(
            caps.state(RequiredCapability::ProjectIdentification),
            CapabilityState::Supported
        );
        assert_eq!(
            caps.state(RequiredCapability::SessionIdentification),
            CapabilityState::Supported
        );
        assert_eq!(
            caps.state(RequiredCapability::ParentSessionIdentification),
            CapabilityState::PartiallySupported
        );
        assert_eq!(
            caps.state(RequiredCapability::ModelIdentification),
            CapabilityState::Supported
        );
        assert_eq!(
            caps.state(RequiredCapability::ProviderIdentification),
            CapabilityState::PartiallySupported
        );
        assert_eq!(
            caps.state(RequiredCapability::RequestLifecycle),
            CapabilityState::PartiallySupported
        );
        assert_eq!(
            caps.state(RequiredCapability::TokenUsage),
            CapabilityState::Supported
        );
        assert_eq!(
            caps.state(RequiredCapability::CostMetadata),
            CapabilityState::PartiallySupported
        );
        assert_eq!(
            caps.state(RequiredCapability::ToolExecutionEvents),
            CapabilityState::PartiallySupported
        );
        assert_eq!(
            caps.state(RequiredCapability::SubagentRelationships),
            CapabilityState::PartiallySupported
        );
        assert_eq!(
            caps.state(RequiredCapability::TaskOutcome),
            CapabilityState::PartiallySupported
        );
        assert_eq!(caps.tokens_input, CapabilityState::Supported);
        assert_eq!(caps.tokens_output, CapabilityState::Supported);
        assert_eq!(caps.tokens_reasoning, CapabilityState::NotSupported);
        assert_eq!(caps.cache_read, CapabilityState::Supported);
        assert_eq!(caps.cache_write, CapabilityState::Supported);
        assert_eq!(caps.cost_actual, CapabilityState::PartiallySupported);
        assert_eq!(caps.cost_estimated, CapabilityState::PartiallySupported);
        assert_eq!(caps.currency, CapabilityState::PartiallySupported);
        assert_eq!(caps.allowance_consumption, CapabilityState::NotSupported);
        assert_eq!(caps.ttft, CapabilityState::NotSupported);
        assert_eq!(caps.task_id, CapabilityState::NotSupported);
        assert!(caps.historical_import);
        assert!(!caps.live_events);

        let compat = compatibility();
        assert!(compat.validate().is_ok());
        assert_eq!(compat.agent_id, "claude-code");
        assert_eq!(compat.vendor.as_deref(), Some("Anthropic"));
        assert_eq!(compat.integration_status, IntegrationStatus::Experimental);
        assert!(compat.supported_versions.iter().any(|v| v == SOURCE_FORMAT));
        assert!(!compat.docs_links.is_empty());
        assert!(compat.last_verified.is_some());

        let adapter = ClaudeUsageAdapter;
        assert_eq!(IntegrationAdapter::adapter_id(&adapter), "claude-code");
        assert_eq!(IntegrationAdapter::display_name(&adapter), "Claude Code");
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
            &["claude-code-jsonl"]
        );
        assert!(IntegrationAdapter::integration_methods(&adapter)
            .contains(&umr_usage::capability::IntegrationMethod::StructuredSessionLog));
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
    fn empty_and_unparseable_input_never_panics() {
        let empty = parse_text("");
        assert_eq!(empty, ParseOutcome::default());
        let garbage = parse_text("not json\n\n{\"type\":\n");
        assert_eq!(garbage.events.len(), 1 - 1);
        assert_eq!(garbage.malformed, 2);
    }

    #[test]
    fn project_key_resolution_prefers_git_root_else_normalised_cwd() {
        assert_eq!(resolve_project_key("/work/a/"), "/work/a");
        assert_eq!(resolve_project_key("  "), "");
        let home = TempHome::new("claude-git");
        let repo = home.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("src").join("nested")).unwrap();
        let nested = repo.join("src").join("nested");
        assert_eq!(
            resolve_project_key(&nested.to_string_lossy()),
            resolve_project_key(&repo.to_string_lossy())
        );
    }
}
