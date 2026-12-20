//! OpenAI Codex rollout JSONL usage importer (Inc-5 / USAGE-5.3).
//!
//! Pure parser [`parse_text`] over Codex rollout JSONL
//! (`~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl`) plus a thin filesystem
//! wrapper ([`import_from_path`] / [`import_in`] / [`detect_in`]).
//!
//! ## What is read (structural only)
//!
//! * `session_meta`: `payload.id` → `session_id` (fallback filename UUID after
//!   `rollout-<ts>-`, else `null`), `payload.cwd` → initial `cwd`,
//!   `payload.cli_version` → `agent_version`, `payload.model_provider` →
//!   `model_provider` (reported verbatim; never guessed).
//! * `turn_context`: `payload.model` → `model_identifier` / `model_id`,
//!   `payload.cwd` → per-request `cwd`, `payload.effort` → metadata only.
//! * `event_msg` with `payload.type == "token_count"`:
//!   * one `UsageEvent` per event (`request_count = 1`) carrying
//!     `last_token_usage.{input_tokens,cached_input_tokens,output_tokens,
//!     reasoning_output_tokens}` → `input_tokens`, `cache_read_tokens`,
//!     `output_tokens`, `reasoning_tokens` (`cache_write_tokens = null`).
//!   * If `last_token_usage` is absent, a delta is derived from
//!     `total_token_usage` against the previous cumulative snapshot in the
//!     same file. The first cumulative snapshot has no baseline and emits no
//!     request event (cumulative totals are never treated as a request).
//!   * If `info` is `null`/absent, a null-preserving event is emitted with
//!     `completeness = unknown` (never fabricated zeroes).
//! * `response_item`, non-`token_count` `event_msg`, unknown line types and
//!   `payload.type` values are skipped silently; message content, `text`,
//!   `instructions`, tool output and credentials are never read.
//! * Timestamps: top-level `timestamp` or `payload.timestamp`; a usage-bearing
//!   `token_count` without either falls back to the last seen `session_meta` /
//!   `turn_context` timestamp, else is counted malformed and skipped.
//! * Malformed lines: invalid JSON / non-object lines / truncated lines are
//!   counted in `malformed`, diagnosed by line number only (never echoing
//!   source text), and never abort the parse.
//!
//! ## Cost & completeness
//!
//! Codex rollouts carry no dollar cost field. `actual_cost_nanos`,
//! `estimated_cost_nanos`, `currency` stay `null`; `billing_source = unknown`;
//! `cost_provenance = unknown`; `cost_confidence = unknown`. Registry-pricing
//! estimates are an ingest/enrichment concern (no registry access in the pure
//! parser). `duration_ms` / `ttft_ms` are always `null` in v1.
//!
//! Completeness is `complete` when a token object is present (or an explicit
//! `status`/`finish_reason`/`interrupted` marker says otherwise), and
//! `unknown` only when the event lacks its token object entirely. A rollout
//! ending early yields only its parsed events (no synthetic interrupt row).
//!
//! ## Idempotency
//!
//! `codex:<session_id>:<token_count_ordinal>` where the ordinal is the 1-based
//! ordinal of `token_count` events in the file. For rollouts where every
//! `token_count` carries `last_token_usage` this is exactly the contract
//! ordinal; counting all `token_count` lines keeps keys unique and stable on
//! append-only re-reads even when a baseline/delta line is present. Missing
//! session id falls back to `unknown-session` via the shared helper.
//!
//! ## Privacy / metadata notes
//!
//! Only allow-listed structural metadata enters `usage_metadata_json` /
//! `raw_source_json` via [`structural_object`] (which runs the shared
//! `sanitize_metadata_value` allow-list). `reasoning_effort` and raw
//! `rate_limits` keys are attempted but the shared allow-list drops unknown
//! keys, so effort is not persisted unless the shared list grows; rate-limit
//! numeric fields are flattened into the allowed `limits` key. As reported,
//! `input_tokens` may already include cached input: stored verbatim, no
//! subtraction (open question doc 19 §9.3).

use std::path::Path;

use serde_json::{json, Value};
use umr_usage::adapter::{
    AdapterDetection, AgentUsageAdapter, ImportBatch, ImportContext, IntegrationAdapter,
    ParseDiagnostic, ParsedEvents, SessionLogImporter, SessionLogInput,
};
use umr_usage::capability::{
    AdapterCapabilities, CapabilityState, IntegrationMethod, IntegrationStatus, RequiredCapability,
};
use umr_usage::compat::CompatibilityRecord;
use umr_usage::event::{
    parse_rfc3339_utc_epoch_secs, BillingSource, Completeness, CostConfidence, CostProvenance,
    IntegrationEvent, UsageEvent,
};
use umr_usage::health::AdapterHealth;
use umr_usage::UsageError;

use super::{
    base_compatibility_record, collect_jsonl_files, entry_idempotency_key, json_u64_alias,
    non_empty_string, normalize_timestamp, structural_object, ParseOutcome, SHARED_SCHEMA_VERSION,
};

/// Stable adapter id.
pub const ADAPTER_ID: &str = "codex";
/// Human-readable display name.
pub const DISPLAY_NAME: &str = "OpenAI Codex CLI / Codex app";
/// Adapter implementation version.
pub const ADAPTER_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Supported source format / adapter schema tag.
pub const SOURCE_FORMAT: &str = "codex-rollout-jsonl";
/// Supported source format tags.
pub const SOURCE_FORMATS: &[&str] = &[SOURCE_FORMAT];

const AGENT_VENDOR: &str = "OpenAI";
const AGENT_APPLICATION: &str = "Codex CLI";

/// OpenAI Codex rollout JSONL usage adapter.
#[derive(Debug, Default, Clone, Copy)]
pub struct CodexUsageAdapter;

/// Stable adapter id (free-function form used by all usage modules).
pub fn adapter_id() -> &'static str {
    ADAPTER_ID
}

/// Pure parser over Codex rollout JSONL text: text → events + skipped/malformed
/// counts + diagnostics. Never touches the filesystem or environment and never
/// panics on malformed input.
pub fn parse_text(text: &str) -> ParseOutcome {
    parse_text_with_hint(text, &ParseHint::default())
}

/// Codex capability declaration per doc 19 §3.3 (explicit state for all 13
/// required capabilities plus usage fine-grained flags).
pub fn capabilities() -> AdapterCapabilities {
    use CapabilityState::{NotSupported, PartiallySupported, Supported, Unknown};
    let mut caps = AdapterCapabilities::default();
    caps.required
        .insert(RequiredCapability::AgentIdentification, Supported);
    // `session_meta.payload.cli_version` when present.
    caps.required
        .insert(RequiredCapability::AgentVersion, PartiallySupported);
    caps.required
        .insert(RequiredCapability::ProjectIdentification, Supported);
    caps.required
        .insert(RequiredCapability::SessionIdentification, Supported);
    // No verified rollout parent/subagent linkage in v1 (hooks pending).
    caps.required
        .insert(RequiredCapability::ParentSessionIdentification, Unknown);
    caps.required
        .insert(RequiredCapability::ModelIdentification, Supported);
    // `model_provider` discriminates OpenAI/custom/OSS; endpoint unknown.
    caps.required.insert(
        RequiredCapability::ProviderIdentification,
        PartiallySupported,
    );
    // `token_count` lifecycle; request start/end not explicitly logged.
    caps.required
        .insert(RequiredCapability::RequestLifecycle, PartiallySupported);
    caps.required
        .insert(RequiredCapability::TokenUsage, Supported);
    // No dollar cost in rollouts; estimate-or-null.
    caps.required
        .insert(RequiredCapability::CostMetadata, PartiallySupported);
    // `response_item` entries exist but v1 parser does not emit tool events.
    caps.required
        .insert(RequiredCapability::ToolExecutionEvents, PartiallySupported);
    caps.required
        .insert(RequiredCapability::SubagentRelationships, Unknown);
    caps.required
        .insert(RequiredCapability::TaskOutcome, Unknown);

    caps.tokens_input = Supported;
    caps.tokens_output = Supported;
    caps.tokens_reasoning = Supported;
    caps.cache_read = Supported;
    caps.cache_write = NotSupported;
    caps.cost_actual = NotSupported;
    caps.cost_estimated = PartiallySupported;
    caps.currency = PartiallySupported;
    caps.allowance_consumption = Unknown;
    caps.ttft = NotSupported;
    caps.task_id = NotSupported;
    caps.historical_import = true;
    caps.live_events = false;
    caps.completed()
}

/// Codex compatibility row based on the shared default registry, promoted to
/// `Experimental` because fixture-driven rollout import is implemented
/// (doc 19 §3.3).
pub fn compatibility() -> CompatibilityRecord {
    let mut record = base_compatibility_record(ADAPTER_ID);
    record.vendor = Some(AGENT_VENDOR.to_string());
    record.integration_methods = vec![
        IntegrationMethod::LifecycleHooks,
        IntegrationMethod::StructuredSessionLog,
    ];
    record.supported_versions = vec![SOURCE_FORMAT.to_string()];
    record.subagent_support = Some(CapabilityState::Unknown);
    record.provider_flexibility = Some("medium (OpenAI/custom providers + OSS local)".to_string());
    record.local_model_support = Some("yes (oss_provider: lmstudio/ollama)".to_string());
    record.integration_status = IntegrationStatus::Experimental;
    record.last_verified = Some("2026-12-20".to_string());
    record.docs_links = vec![
        "https://developers.openai.com/codex/config-reference".to_string(),
        "https://developers.openai.com/codex/hooks".to_string(),
    ];
    if record.updated_at.trim().is_empty() {
        record.updated_at = "2026-12-20T00:00:00Z".to_string();
    }
    record
}

/// Read-only detection over an explicit home.
///
/// `home/.codex/sessions` containing ≥1 `rollout-*.jsonl` → `Available`;
/// `~/.codex` present without rollout sessions → `NoData("no rollout sessions")`;
/// `~/.codex` absent → `NoData("~/.codex not found")`. Never uses ambient
/// `$HOME`/`CODEX_HOME`.
pub fn detect_in(home: &Path) -> AdapterDetection {
    let codex_root = home.join(".codex");
    if !codex_root.exists() {
        return AdapterDetection::no_data(ADAPTER_ID, "~/.codex not found");
    }
    let sessions_root = codex_root.join("sessions");
    if !sessions_root.is_dir() {
        return AdapterDetection::no_data(ADAPTER_ID, "no rollout sessions");
    }
    match collect_jsonl_files(&sessions_root) {
        Ok(files) if files.iter().any(|file| is_rollout_file(file)) => {
            AdapterDetection::available(ADAPTER_ID, sessions_root.to_string_lossy().into_owned())
        }
        Ok(_) => AdapterDetection::no_data(ADAPTER_ID, "no rollout sessions"),
        Err(err) => {
            AdapterDetection::no_data(ADAPTER_ID, format!("cannot read ~/.codex/sessions: {err}"))
        }
    }
}

/// Import Codex rollout JSONL from a file or directory tree (recursive
/// `rollout-*.jsonl` discovery, deterministic sorted order).
pub fn import_from_path(path: &Path) -> Result<ImportBatch, UsageError> {
    if path.is_file() {
        return import_file(path);
    }
    if path.is_dir() {
        let files = collect_jsonl_files(path)
            .map_err(|err| UsageError::Io(format!("cannot read Codex session directory: {err}")))?;
        let rollouts: Vec<_> = files
            .iter()
            .filter(|file| is_rollout_file(file))
            .cloned()
            .collect();
        let selected = if rollouts.is_empty() { files } else { rollouts };
        if selected.is_empty() {
            return Ok(ImportBatch {
                diagnostics: vec![ParseDiagnostic {
                    line: None,
                    message: "no Codex rollout session JSONL files found".to_string(),
                }],
                ..ImportBatch::default()
            });
        }
        let mut batch = ImportBatch::default();
        for file in selected {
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
            message: "Codex rollout path not found".to_string(),
        }],
        ..ImportBatch::default()
    })
}

/// Import Codex rollout JSONL under an explicit home
/// (`<home>/.codex/sessions/**/rollout-*.jsonl`).
pub fn import_in(home: &Path) -> Result<ImportBatch, UsageError> {
    let sessions_root = home.join(".codex").join("sessions");
    if !sessions_root.is_dir() {
        return Ok(ImportBatch {
            diagnostics: vec![ParseDiagnostic {
                line: None,
                message: "no Codex rollout sessions under ~/.codex/sessions".to_string(),
            }],
            ..ImportBatch::default()
        });
    }
    let mut batch = import_from_path(&sessions_root)?;
    if batch.events.is_empty() && batch.diagnostics.is_empty() {
        batch.diagnostics.push(ParseDiagnostic {
            line: None,
            message: "no Codex rollout session JSONL files under ~/.codex/sessions".to_string(),
        });
    }
    Ok(batch)
}

fn import_file(path: &Path) -> Result<ImportBatch, UsageError> {
    let text = std::fs::read_to_string(path)
        .map_err(|err| UsageError::Io(format!("cannot read Codex rollout file: {err}")))?;
    let hint = hint_from_path(path);
    let outcome = parse_text_with_hint(&text, &hint);
    Ok(ImportBatch {
        events: outcome.events,
        diagnostics: outcome.diagnostics,
        skipped: outcome.skipped + outcome.malformed,
    })
}

fn is_rollout_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower.starts_with("rollout-") && lower.ends_with(".jsonl")
}

impl IntegrationAdapter for CodexUsageAdapter {
    fn adapter_id(&self) -> &str {
        ADAPTER_ID
    }

    fn display_name(&self) -> &str {
        DISPLAY_NAME
    }

    fn schema_version(&self) -> &str {
        SHARED_SCHEMA_VERSION
    }

    fn integration_methods(&self) -> &[IntegrationMethod] {
        const METHODS: [IntegrationMethod; 2] = [
            IntegrationMethod::LifecycleHooks,
            IntegrationMethod::StructuredSessionLog,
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
        AdapterHealth::new(ADAPTER_ID, SHARED_SCHEMA_VERSION)
    }

    fn detect(&self, home: &Path) -> AdapterDetection {
        detect_in(home)
    }
}

impl SessionLogImporter for CodexUsageAdapter {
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

impl AgentUsageAdapter for CodexUsageAdapter {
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
    /// File name for diagnostics and session-id fallback (never source text).
    source_name: Option<String>,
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
    }
}

fn hint_from_path(path: &Path) -> ParseHint {
    ParseHint {
        source_name: path
            .file_name()
            .and_then(|s| s.to_str())
            .map(str::to_string)
            .or_else(|| path.to_str().map(str::to_string)),
    }
}

// ---------------------------------------------------------------------------
// Parser internals
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone)]
struct SessionMeta {
    session_id: Option<String>,
    cwd: Option<String>,
    cli_version: Option<String>,
    model_provider: Option<String>,
    model: Option<String>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct TokenTotals {
    input: Option<u64>,
    cached: Option<u64>,
    output: Option<u64>,
    reasoning: Option<u64>,
    total: Option<u64>,
}

impl TokenTotals {
    fn from_usage(object: &Value) -> Self {
        Self {
            input: json_u64_alias(object, ["input_tokens", "inputTokens", "input"]),
            cached: json_u64_alias(
                object,
                [
                    "cached_input_tokens",
                    "cachedInputTokens",
                    "cache_read_tokens",
                    "cacheRead",
                    "cached_tokens",
                    "cachedTokens",
                ],
            ),
            output: json_u64_alias(object, ["output_tokens", "outputTokens", "output"]),
            reasoning: json_u64_alias(
                object,
                [
                    "reasoning_output_tokens",
                    "reasoningOutputTokens",
                    "reasoning_tokens",
                    "reasoningTokens",
                    "reasoning",
                ],
            ),
            total: json_u64_alias(object, ["total_tokens", "totalTokens", "total"]),
        }
    }

    fn is_empty(&self) -> bool {
        self.input.is_none()
            && self.cached.is_none()
            && self.output.is_none()
            && self.reasoning.is_none()
            && self.total.is_none()
    }

    fn delta_from(&self, previous: &Self) -> Self {
        Self {
            input: diff(self.input, previous.input),
            cached: diff(self.cached, previous.cached),
            output: diff(self.output, previous.output),
            reasoning: diff(self.reasoning, previous.reasoning),
            total: diff(self.total, previous.total),
        }
    }
}

fn diff(current: Option<u64>, previous: Option<u64>) -> Option<u64> {
    match (current, previous) {
        (Some(current), Some(previous)) if current >= previous => Some(current - previous),
        _ => None,
    }
}

struct ParserState {
    meta: SessionMeta,
    source: Option<String>,
    current_model: Option<String>,
    current_provider: Option<String>,
    current_cwd: Option<String>,
    current_effort: Option<String>,
    last_context_timestamp: Option<String>,
    previous_total: Option<TokenTotals>,
    token_count_ordinal: u64,
    events: Vec<IntegrationEvent>,
    skipped: usize,
    malformed: usize,
    diagnostics: Vec<ParseDiagnostic>,
}

fn parse_text_with_hint(text: &str, hint: &ParseHint) -> ParseOutcome {
    let source = hint.source_name.clone();
    let mut parsed_lines: Vec<(usize, Value)> = Vec::new();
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
                diagnostics.push(make_diag(
                    source.as_deref(),
                    line_no,
                    "non-object JSON line skipped",
                ));
            }
            Err(_) => {
                // Never echo the raw line: it may contain prompt canary text.
                malformed += 1;
                diagnostics.push(make_diag(
                    source.as_deref(),
                    line_no,
                    "invalid JSON line skipped",
                ));
            }
        }
    }

    let mut meta = build_session_meta(&parsed_lines);
    if meta.session_id.is_none() {
        meta.session_id = hint
            .source_name
            .as_deref()
            .and_then(session_id_from_rollout_name);
    }

    let mut state = ParserState {
        current_model: meta.model.clone(),
        current_provider: meta.model_provider.clone(),
        current_cwd: meta.cwd.clone(),
        meta,
        source,
        current_effort: None,
        last_context_timestamp: None,
        previous_total: None,
        token_count_ordinal: 0,
        events: Vec::new(),
        skipped: 0,
        malformed,
        diagnostics,
    };

    for (line_no, value) in &parsed_lines {
        process_line(*line_no, value, &mut state);
    }

    state.diagnostics.sort_by_key(|d| d.line.unwrap_or(0));
    ParseOutcome::new(
        state.events,
        state.skipped,
        state.malformed,
        state.diagnostics,
    )
}

fn build_session_meta(parsed_lines: &[(usize, Value)]) -> SessionMeta {
    let mut meta = SessionMeta::default();
    for (_, value) in parsed_lines {
        if line_type(value) != "session_meta" {
            continue;
        }
        let payload = payload_object(value).unwrap_or(value);
        if meta.session_id.is_none() {
            meta.session_id =
                non_empty_string(first_value(payload, &["id", "session_id", "sessionId"]));
        }
        if meta.cwd.is_none() {
            meta.cwd = non_empty_string(payload.get("cwd"));
        }
        if meta.cli_version.is_none() {
            meta.cli_version = non_empty_string(first_value(
                payload,
                &["cli_version", "cliVersion", "version"],
            ));
        }
        if meta.model_provider.is_none() {
            meta.model_provider = non_empty_string(first_value(
                payload,
                &["model_provider", "modelProvider", "provider"],
            ));
        }
        if meta.model.is_none() {
            meta.model = non_empty_string(first_value(payload, &["model", "model_id", "modelId"]));
        }
    }
    meta
}

fn process_line(line_no: usize, value: &Value, state: &mut ParserState) {
    let entry_type = line_type(value);
    match entry_type {
        "session_meta" => {
            if let Some(ts) = context_timestamp(value) {
                state.last_context_timestamp = Some(ts);
            }
            state.skipped += 1;
        }
        "turn_context" => {
            let payload = payload_object(value).unwrap_or(value);
            if let Some(model) =
                non_empty_string(first_value(payload, &["model", "model_id", "modelId"]))
            {
                state.current_model = Some(model);
            }
            if let Some(cwd) = non_empty_string(payload.get("cwd")) {
                state.current_cwd = Some(cwd);
            }
            if let Some(provider) = non_empty_string(first_value(
                payload,
                &["model_provider", "modelProvider", "provider"],
            )) {
                state.current_provider = Some(provider);
            }
            if let Some(effort) = non_empty_string(first_value(
                payload,
                &["effort", "reasoning_effort", "reasoningEffort"],
            )) {
                state.current_effort = Some(effort);
            }
            if let Some(ts) = context_timestamp(value) {
                state.last_context_timestamp = Some(ts);
            }
            state.skipped += 1;
        }
        "response_item" => {
            // Never read content/text/tool output; structural skip only.
            state.skipped += 1;
        }
        "event_msg" => {
            let payload = payload_object(value).unwrap_or(value);
            let payload_type = payload
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if payload_type == "token_count" {
                process_token_count(line_no, value, payload, state);
            } else {
                state.skipped += 1;
            }
        }
        "token_count" => {
            // Tolerant alias for a bare token_count record.
            let payload = payload_object(value).unwrap_or(value);
            process_token_count(line_no, value, payload, state);
        }
        _ => {
            // Unknown line types / payloads are skipped silently.
            state.skipped += 1;
        }
    }
}

fn process_token_count(line_no: usize, value: &Value, payload: &Value, state: &mut ParserState) {
    state.token_count_ordinal = state.token_count_ordinal.saturating_add(1);
    let ordinal = state.token_count_ordinal;

    let info = payload.get("info").filter(|value| value.is_object());
    let last_usage = info
        .and_then(|info| first_value(info, &["last_token_usage", "lastTokenUsage"]))
        .filter(|value| value.is_object());
    let total_usage = info
        .and_then(|info| first_value(info, &["total_token_usage", "totalTokenUsage"]))
        .filter(|value| value.is_object());

    let current_total = total_usage.map(TokenTotals::from_usage);

    let tokens: TokenTotals;
    let completeness: Completeness;
    let explicit = explicit_completeness(payload, info);

    if let Some(last) = last_usage {
        tokens = TokenTotals::from_usage(last);
        completeness = explicit.unwrap_or(Completeness::Complete);
        if let Some(total) = current_total {
            state.previous_total = Some(total);
        }
    } else if let Some(total) = current_total {
        let previous = match state.previous_total {
            Some(previous) => previous,
            None => {
                // First cumulative snapshot has no baseline: no request event.
                state.previous_total = Some(total);
                state.skipped += 1;
                return;
            }
        };
        state.previous_total = Some(total);
        let delta = total.delta_from(&previous);
        if delta.is_empty() {
            state.skipped += 1;
            return;
        }
        tokens = delta;
        completeness = explicit.unwrap_or(Completeness::Complete);
    } else {
        // Usage event lacking its token object entirely: null-preserving event.
        tokens = TokenTotals::default();
        completeness = explicit.unwrap_or(Completeness::Unknown);
    }

    let occurred_at =
        resolve_event_timestamp(value, payload).or_else(|| state.last_context_timestamp.clone());
    let Some(occurred_at) = occurred_at else {
        state.malformed += 1;
        state.diagnostics.push(make_diag(
            state.source.as_deref(),
            line_no,
            "token_count event missing valid timestamp",
        ));
        return;
    };

    let session_id = state.meta.session_id.clone();
    let idempotency_key = entry_idempotency_key(
        ADAPTER_ID,
        session_id.as_deref(),
        Some(&ordinal.to_string()),
    );

    let provider = state.current_provider.clone();
    let model = state.current_model.clone();
    let cwd = state.current_cwd.clone();
    let agent_version = state.meta.cli_version.clone();

    let limits = rate_limits_structural(payload.get("rate_limits"));
    let usage_struct = structural_tokens(&tokens);

    let usage_metadata_json = structural_object(vec![
        ("kind", Some(json!("token_count"))),
        ("type", Some(json!("event_msg"))),
        ("session_id", session_id.clone().map(Value::String)),
        ("cwd", cwd.clone().map(Value::String)),
        ("model", model.clone().map(Value::String)),
        ("provider", provider.clone().map(Value::String)),
        ("model_provider", provider.clone().map(Value::String)),
        ("total_tokens", tokens.total.map(|value| json!(value))),
        ("usage", usage_struct.clone()),
        (
            "reasoning_effort",
            state.current_effort.clone().map(Value::String),
        ),
        ("limits", limits.clone()),
    ]);

    let raw_source_json = structural_object(vec![
        ("type", Some(json!("event_msg"))),
        ("kind", Some(json!("token_count"))),
        ("session_id", session_id.clone().map(Value::String)),
        ("timestamp", Some(json!(occurred_at))),
        ("cwd", cwd.clone().map(Value::String)),
        ("version", agent_version.clone().map(Value::String)),
        ("model_provider", provider.clone().map(Value::String)),
        ("model", model.clone().map(Value::String)),
        ("total_tokens", tokens.total.map(|value| json!(value))),
        ("usage", usage_struct),
        ("limits", limits),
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
        agent_role: None,
        project_id: None,
        cwd,
        session_id,
        parent_session_id: None,
        agent_instance_id: None,
        task_id: None,
        agent_vendor: Some(AGENT_VENDOR.to_string()),
        agent_application: Some(AGENT_APPLICATION.to_string()),
        model_provider: provider,
        inference_endpoint: None,
        model_identifier: model,
        billing_provider: None,
        input_tokens: tokens.input,
        output_tokens: tokens.output,
        reasoning_tokens: tokens.reasoning,
        cache_read_tokens: tokens.cached,
        cache_write_tokens: None,
        request_count: 1,
        duration_ms: None,
        ttft_ms: None,
        tokens_per_second: None,
        actual_cost_nanos: None,
        estimated_cost_nanos: None,
        currency: None,
        billing_source: BillingSource::Unknown,
        cost_provenance: CostProvenance::Unknown,
        cost_confidence: CostConfidence::Unknown,
        allowance_consumption: None,
        usage_metadata_json,
        raw_source_json,
        completeness,
    };

    state.events.push(IntegrationEvent::from_usage(
        ADAPTER_ID,
        SHARED_SCHEMA_VERSION,
        event,
    ));
}

fn line_type(value: &Value) -> &str {
    value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
}

fn payload_object(value: &Value) -> Option<&Value> {
    value.get("payload").filter(|payload| payload.is_object())
}

fn first_value<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .find_map(|key| value.get(*key))
        .filter(|value| !value.is_null())
}

fn context_timestamp(value: &Value) -> Option<String> {
    value
        .get("timestamp")
        .and_then(normalize_timestamp)
        .or_else(|| {
            payload_object(value)
                .and_then(|payload| payload.get("timestamp"))
                .and_then(normalize_timestamp)
        })
}

fn resolve_event_timestamp(value: &Value, payload: &Value) -> Option<String> {
    value
        .get("timestamp")
        .and_then(normalize_timestamp)
        .or_else(|| payload.get("timestamp").and_then(normalize_timestamp))
        .or_else(|| context_timestamp(value))
}

fn explicit_completeness(payload: &Value, info: Option<&Value>) -> Option<Completeness> {
    let values = [Some(payload), info];
    for value in values.into_iter().flatten() {
        for key in ["interrupted", "aborted", "partial", "incomplete"] {
            if value.get(key).and_then(Value::as_bool) == Some(true) {
                return match key {
                    "interrupted" | "aborted" => Some(Completeness::Interrupted),
                    _ => Some(Completeness::Partial),
                };
            }
        }
        for key in ["status", "state", "finish_reason", "finishReason", "finish"] {
            let Some(raw) = value.get(key).and_then(Value::as_str) else {
                continue;
            };
            let lower = raw.trim().to_ascii_lowercase();
            if lower.is_empty() {
                continue;
            }
            if lower.contains("interrupt") || lower.contains("abort") || lower.contains("cancel") {
                return Some(Completeness::Interrupted);
            }
            if lower.contains("partial")
                || lower.contains("incomplete")
                || lower.contains("error")
                || lower.contains("fail")
                || lower.contains("pending")
                || lower.contains("deferred")
            {
                return Some(Completeness::Partial);
            }
            if lower == "complete" || lower == "completed" || lower == "ok" || lower == "success" {
                return Some(Completeness::Complete);
            }
        }
    }
    None
}

fn structural_tokens(tokens: &TokenTotals) -> Option<Value> {
    structural_object(vec![
        ("input", tokens.input.map(|value| json!(value))),
        ("output", tokens.output.map(|value| json!(value))),
        ("reasoning", tokens.reasoning.map(|value| json!(value))),
        ("cache_read", tokens.cached.map(|value| json!(value))),
        ("cache_write", None),
        ("total_tokens", tokens.total.map(|value| json!(value))),
    ])
}

/// Flatten numeric/status rate-limit fields into shared-allow-listed keys.
fn rate_limits_structural(rate_limits: Option<&Value>) -> Option<Value> {
    let source = rate_limits?.as_object()?;
    let primary = source
        .get("primary")
        .and_then(Value::as_object)
        .or(Some(source));
    let primary = primary?;
    let primary_value = Value::Object(primary.clone());
    let percent = json_u64_alias(&primary_value, ["used_percent", "usedPercent", "percent"]);
    let window = json_u64_alias(
        &primary_value,
        ["window_minutes", "windowMinutes", "window"],
    );
    let status = non_empty_string(primary.get("status"));
    let resets_at = non_empty_string(primary.get("resets_at").or_else(|| primary.get("resetsAt")));
    structural_object(vec![
        ("percent", percent.map(|value| json!(value))),
        ("window", window.map(|value| json!(value))),
        ("status", status.map(Value::String)),
        ("resets_at", resets_at.map(Value::String)),
    ])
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

/// Extract a UUID session id from `rollout-<timestamp>-<uuid>.jsonl`.
fn session_id_from_rollout_name(name: &str) -> Option<String> {
    let file = Path::new(name)
        .file_name()
        .and_then(|part| part.to_str())
        .unwrap_or(name);
    let lower = file.to_ascii_lowercase();
    if !lower.ends_with(".jsonl") {
        return None;
    }
    let stem = &file[..file.len() - ".jsonl".len()];
    let rest = stem.strip_prefix("rollout-")?;
    let parts: Vec<&str> = rest.split('-').collect();
    if parts.len() < 5 {
        return None;
    }
    let tail = &parts[parts.len() - 5..];
    let expected = [8usize, 4, 4, 4, 12];
    if tail
        .iter()
        .zip(expected.iter())
        .all(|(part, len)| part.len() == *len && part.chars().all(|c| c.is_ascii_hexdigit()))
    {
        Some(tail.join("-"))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::test_support::{fixture_text, TempHome};
    use std::collections::BTreeMap;
    use umr_usage::adapter::DetectionStatus;
    use umr_usage::ingest::prepare_integration_event;

    fn usage_of(event: &IntegrationEvent) -> &UsageEvent {
        event.usage.as_ref().expect("inference event carries usage")
    }

    #[test]
    fn main_fixture_maps_last_usage_context_and_null_cost() {
        let outcome = parse_text(&fixture_text("codex_rollout.jsonl"));
        assert_eq!(outcome.events.len(), 2, "events: {:#?}", outcome.events);
        assert_eq!(outcome.skipped, 4);
        assert_eq!(outcome.malformed, 0);
        assert!(outcome.diagnostics.is_empty());

        for event in &outcome.events {
            event.validate().expect("valid integration event");
            usage_of(event).validate().expect("valid usage event");
        }

        let first = usage_of(&outcome.events[0]);
        assert_eq!(
            first.idempotency_key.as_deref(),
            Some("codex:e1111111-1111-4111-8111-111111111111:1")
        );
        assert_eq!(first.occurred_at, "2026-12-20T09:15:06.000Z");
        assert_eq!(first.source, "agent");
        assert_eq!(first.adapter_id, "codex");
        assert_eq!(
            first.adapter_schema_version.as_deref(),
            Some(SHARED_SCHEMA_VERSION)
        );
        assert_eq!(first.agent_id.as_deref(), Some("codex"));
        assert_eq!(first.agent_vendor.as_deref(), Some("OpenAI"));
        assert_eq!(first.agent_application.as_deref(), Some("Codex CLI"));
        assert_eq!(first.agent_version.as_deref(), Some("0.50.0"));
        assert_eq!(
            first.session_id.as_deref(),
            Some("e1111111-1111-4111-8111-111111111111")
        );
        assert_eq!(first.parent_session_id, None);
        assert_eq!(first.cwd.as_deref(), Some("/home/dev/demo-project"));
        assert_eq!(first.project_id, None);
        assert_eq!(first.model_provider.as_deref(), Some("openai"));
        assert_eq!(first.provider_id, None);
        assert_eq!(first.model_identifier.as_deref(), Some("gpt-example-codex"));
        assert_eq!(first.model_id.as_deref(), Some("gpt-example-codex"));
        assert_eq!(first.input_tokens, Some(1200));
        assert_eq!(first.output_tokens, Some(340));
        assert_eq!(first.reasoning_tokens, Some(120));
        assert_eq!(first.cache_read_tokens, Some(400));
        assert_eq!(first.cache_write_tokens, None);
        assert_eq!(first.request_count, 1);
        assert_eq!(first.duration_ms, None);
        assert_eq!(first.ttft_ms, None);
        assert_eq!(first.actual_cost_nanos, None);
        assert_eq!(first.estimated_cost_nanos, None);
        assert_eq!(first.currency, None);
        assert_eq!(first.billing_source, BillingSource::Unknown);
        assert_eq!(first.cost_provenance, CostProvenance::Unknown);
        assert_eq!(first.cost_confidence, CostConfidence::Unknown);
        assert_eq!(first.completeness, Completeness::Complete);
        let meta = first.usage_metadata_json.as_ref().unwrap();
        assert_eq!(meta["kind"], "token_count");
        assert_eq!(meta["type"], "event_msg");
        assert_eq!(meta["total_tokens"], 1660);
        let usage = meta["usage"].as_object().unwrap();
        assert_eq!(usage["input"], 1200);
        assert_eq!(usage["output"], 340);
        assert_eq!(usage["reasoning"], 120);
        assert_eq!(usage["cache_read"], 400);
        assert!(usage.get("cache_write").is_none());
        let raw = first.raw_source_json.as_ref().unwrap();
        assert_eq!(raw["type"], "event_msg");
        assert_eq!(raw["kind"], "token_count");
        assert_eq!(raw["version"], "0.50.0");
        assert_eq!(raw["model_provider"], "openai");
        assert_eq!(raw["timestamp"], "2026-12-20T09:15:06.000Z");

        let second = usage_of(&outcome.events[1]);
        assert_eq!(
            second.idempotency_key.as_deref(),
            Some("codex:e1111111-1111-4111-8111-111111111111:2")
        );
        assert_eq!(second.occurred_at, "2026-12-20T09:16:00.000Z");
        assert_eq!(second.input_tokens, Some(800));
        assert_eq!(second.output_tokens, Some(200));
        assert_eq!(second.reasoning_tokens, Some(60));
        assert_eq!(second.cache_read_tokens, Some(300));
        assert_eq!(second.cache_write_tokens, None);
        assert_eq!(second.actual_cost_nanos, None);
        assert_eq!(second.estimated_cost_nanos, None);
        assert_eq!(second.currency, None);
        assert_eq!(second.completeness, Completeness::Complete);
        let meta = second.usage_metadata_json.as_ref().unwrap();
        assert_eq!(meta["total_tokens"], 1060);
        let limits = meta["limits"].as_object().unwrap();
        assert_eq!(limits["percent"], 12);
        assert_eq!(limits["window"], 300);
    }

    #[test]
    fn missing_fixture_preserves_nulls_and_skips_baseline_only() {
        let outcome = parse_text(&fixture_text("codex_missing.jsonl"));
        // Token_count line 3 is the first cumulative snapshot (no baseline →
        // no request event); line 4 has info:null → null-preserving event.
        assert_eq!(outcome.events.len(), 1, "events: {:#?}", outcome.events);
        assert_eq!(outcome.skipped, 5);
        assert_eq!(outcome.malformed, 0);
        assert!(outcome.diagnostics.is_empty());

        let event = usage_of(&outcome.events[0]);
        assert_eq!(
            event.idempotency_key.as_deref(),
            Some("codex:f1111111-1111-4111-8111-111111111111:2")
        );
        assert_eq!(event.occurred_at, "2026-12-20T09:18:03.000Z");
        assert_eq!(
            event.session_id.as_deref(),
            Some("f1111111-1111-4111-8111-111111111111")
        );
        assert_eq!(event.agent_version, None);
        assert_eq!(event.cwd, None);
        assert_eq!(event.project_id, None);
        assert_eq!(event.model_provider, None);
        assert_eq!(event.model_identifier.as_deref(), Some("gpt-example-codex"));
        assert_eq!(event.input_tokens, None);
        assert_eq!(event.output_tokens, None);
        assert_eq!(event.reasoning_tokens, None);
        assert_eq!(event.cache_read_tokens, None);
        assert_eq!(event.cache_write_tokens, None);
        assert_eq!(event.duration_ms, None);
        assert_eq!(event.ttft_ms, None);
        assert_eq!(event.actual_cost_nanos, None);
        assert_eq!(event.estimated_cost_nanos, None);
        assert_eq!(event.currency, None);
        assert_eq!(event.billing_source, BillingSource::Unknown);
        assert_eq!(event.cost_provenance, CostProvenance::Unknown);
        assert_eq!(event.cost_confidence, CostConfidence::Unknown);
        assert_eq!(event.completeness, Completeness::Unknown);
        assert_eq!(event.parent_session_id, None);
        assert_eq!(event.agent_instance_id, None);
    }

    #[test]
    fn total_only_delta_requires_baseline_and_prefers_last_usage() {
        let text = concat!(
            r#"{"timestamp":"2026-12-20T10:00:00.000Z","type":"session_meta","payload":{"id":"sess-delta","cwd":"/work/delta","model_provider":"oss","cli_version":"0.51.0"}}"#,
            "\n",
            r#"{"timestamp":"2026-12-20T10:00:01.000Z","type":"turn_context","payload":{"model":"local-model","cwd":"/work/delta"}}"#,
            "\n",
            // First cumulative snapshot: baseline only, no event.
            r#"{"timestamp":"2026-12-20T10:00:02.000Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":100,"cached_input_tokens":20,"output_tokens":30,"reasoning_output_tokens":5,"total_tokens":135}}}}"#,
            "\n",
            // Second cumulative snapshot without last: delta emitted.
            r#"{"timestamp":"2026-12-20T10:00:03.000Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":250,"cached_input_tokens":80,"output_tokens":90,"reasoning_output_tokens":25,"total_tokens":365}}}}"#,
            "\n",
            // last_token_usage present: use it and update baseline.
            r#"{"timestamp":"2026-12-20T10:00:04.000Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":300,"cached_input_tokens":90,"output_tokens":120,"reasoning_output_tokens":30,"total_tokens":450},"last_token_usage":{"input_tokens":50,"cached_input_tokens":10,"output_tokens":30,"reasoning_output_tokens":5,"total_tokens":85}}}}"#,
            "\n",
            // No token object at all: null-preserving unknown event.
            r#"{"timestamp":"2026-12-20T10:00:05.000Z","type":"event_msg","payload":{"type":"token_count","info":{}}}"#
        );
        let outcome = parse_text(text);
        assert_eq!(outcome.events.len(), 3);
        assert_eq!(outcome.skipped, 3); // session_meta + turn_context + baseline
        assert_eq!(outcome.malformed, 0);

        let delta = usage_of(&outcome.events[0]);
        assert_eq!(delta.idempotency_key.as_deref(), Some("codex:sess-delta:2"));
        assert_eq!(delta.input_tokens, Some(150));
        assert_eq!(delta.cache_read_tokens, Some(60));
        assert_eq!(delta.output_tokens, Some(60));
        assert_eq!(delta.reasoning_tokens, Some(20));
        assert_eq!(delta.completeness, Completeness::Complete);

        let last = usage_of(&outcome.events[1]);
        assert_eq!(last.idempotency_key.as_deref(), Some("codex:sess-delta:3"));
        assert_eq!(last.input_tokens, Some(50));
        assert_eq!(last.cache_read_tokens, Some(10));
        assert_eq!(last.output_tokens, Some(30));
        assert_eq!(last.reasoning_tokens, Some(5));

        let missing = usage_of(&outcome.events[2]);
        assert_eq!(
            missing.idempotency_key.as_deref(),
            Some("codex:sess-delta:4")
        );
        assert_eq!(missing.input_tokens, None);
        assert_eq!(missing.completeness, Completeness::Unknown);
        assert_eq!(missing.model_identifier.as_deref(), Some("local-model"));
        assert_eq!(missing.model_provider.as_deref(), Some("oss"));
    }

    #[test]
    fn malformed_lines_and_bad_timestamps_are_counted_without_panicking() {
        let text = concat!(
            r#"{"timestamp":"2026-12-20T11:00:00.000Z","type":"session_meta","payload":{"id":"sess-mal","cwd":"/work/mal"}}"#,
            "\n",
            "not json at all",
            "\n",
            "[]",
            "\n",
            // token_count with no timestamp and no meta/turn fallback available? meta exists above,
            // so it falls back to meta timestamp. Add a fresh file below for the malformed case.
            r#"{"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":7,"output_tokens":3}}}}"#,
            "\n",
            r#"{"timestamp":"2026-12-20T11:00:05.000Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":9,"output_tokens":4}}}}"#
        );
        let outcome = parse_text(text);
        assert_eq!(outcome.malformed, 2);
        assert_eq!(outcome.events.len(), 2);
        let lines: Vec<Option<usize>> = outcome.diagnostics.iter().map(|d| d.line).collect();
        assert_eq!(lines, vec![Some(2), Some(3)]);
        assert!(outcome
            .diagnostics
            .iter()
            .all(|d| d.message.contains("JSON line skipped")));
        // Fallback meta timestamp applied to the timestamp-less token_count.
        assert_eq!(
            usage_of(&outcome.events[0]).occurred_at,
            "2026-12-20T11:00:00.000Z"
        );

        // No meta/turn timestamp at all → usage-bearing line counted malformed.
        let no_ts = concat!(
            r#"{"type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":1}}}}"#,
            "\n",
            "{\"type\":"
        );
        let outcome = parse_text(no_ts);
        assert_eq!(outcome.events.len(), 0);
        assert_eq!(outcome.malformed, 2);
        assert!(outcome
            .diagnostics
            .iter()
            .any(|d| d.message.contains("missing valid timestamp")));
        assert!(outcome
            .diagnostics
            .iter()
            .any(|d| d.message.contains("invalid JSON")));
    }

    #[test]
    fn reimport_is_idempotent_and_prepares_for_ingest() {
        for fixture in ["codex_rollout.jsonl", "codex_missing.jsonl"] {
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
        // Append-only: appending a new token_count must not change old keys.
        let base = fixture_text("codex_rollout.jsonl");
        let appended = format!(
            "{base}\n{}\n",
            r#"{"timestamp":"2026-12-20T09:17:00.000Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":10,"output_tokens":5}}}}"#
        );
        let first = parse_text(&base);
        let extended = parse_text(&appended);
        assert_eq!(extended.events.len(), first.events.len() + 1);
        for (a, b) in first.events.iter().zip(extended.events.iter()) {
            assert_eq!(a.idempotency_key, b.idempotency_key);
        }
        assert_eq!(
            extended.events.last().unwrap().idempotency_key.as_deref(),
            Some("codex:e1111111-1111-4111-8111-111111111111:3")
        );
    }

    #[test]
    fn prompt_and_response_canaries_never_appear() {
        let canaries = [
            "UMR_PROMPT_CANARY_SYNTHETIC_0008",
            "Synthetic prompt",
            "Synthetic Codex answer",
            "Synthetic status text",
        ];
        for fixture in ["codex_rollout.jsonl", "codex_missing.jsonl"] {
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
                "{fixture}: content key present"
            );
            assert!(
                !serialized.contains("\"text\""),
                "{fixture}: text key present"
            );
        }

        // Canary placed in instructions/message/unknown fields still never enters.
        let adversarial = concat!(
            r#"{"timestamp":"2026-12-20T12:00:101Z","type":"session_meta","payload":{"id":"sess-canary","instructions":"UMR_PROMPT_CANARY_SYNTHETIC_0008"}}"#,
            "\n",
            r#"{"timestamp":"2026-12-20T12:00:00.000Z","type":"session_meta","payload":{"id":"sess-canary","cwd":"/work/canary","instructions":"UMR_PROMPT_CANARY_SYNTHETIC_0008"}}"#,
            "\n",
            r#"{"timestamp":"2026-12-20T12:00:01.000Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"UMR_PROMPT_CANARY_SYNTHETIC_0008"}]}}"#,
            "\n",
            r#"{"timestamp":"2026-12-20T12:00:02.000Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":1,"output_tokens":2}},"message":"UMR_PROMPT_CANARY_SYNTHETIC_0008"}}"#
        );
        let outcome = parse_text(adversarial);
        let serialized = serde_json::to_string(&outcome.events).unwrap();
        assert!(!serialized.contains("UMR_PROMPT_CANARY_SYNTHETIC_0008"));
        assert!(!serialized.contains("\"instructions\""));
        assert!(!serialized.contains("\"message\""));
    }

    #[test]
    fn detect_absent_and_partial_homes_are_no_data() {
        let home = TempHome::new("codex-absent");
        let detection = detect_in(home.path());
        assert_eq!(detection.status, DetectionStatus::NoData);
        assert_eq!(detection.adapter_id, ADAPTER_ID);
        assert!(detection.source_path.is_none());
        assert_eq!(detection.detail.as_deref(), Some("~/.codex not found"));

        let batch = import_in(home.path()).unwrap();
        assert!(batch.events.is_empty());
        assert!(!batch.diagnostics.is_empty());

        // `~/.codex` present without sessions → NoData("no rollout sessions").
        let partial = TempHome::new("codex-no-sessions");
        std::fs::create_dir_all(partial.path().join(".codex")).expect("create .codex");
        let detection = detect_in(partial.path());
        assert_eq!(detection.status, DetectionStatus::NoData);
        assert_eq!(detection.detail.as_deref(), Some("no rollout sessions"));

        // Sessions dir present but only non-rollout JSONL → still NoData.
        partial.create_file(".codex/sessions/2026/12/20/other.jsonl", "{}\n");
        let detection = detect_in(partial.path());
        assert_eq!(detection.status, DetectionStatus::NoData);
        assert_eq!(detection.detail.as_deref(), Some("no rollout sessions"));
        let batch = import_in(partial.path()).unwrap();
        assert!(batch.events.is_empty());
    }

    #[test]
    fn temp_home_multiproject_and_session_cwd_change_are_separate() {
        let home = TempHome::new("codex-home");
        let rollout = fixture_text("codex_rollout.jsonl");
        home.create_file(
            ".codex/sessions/2026/12/20/rollout-2026-12-20T09-15-00-e1111111-1111-4111-8111-111111111111.jsonl",
            &rollout,
        );
        let other = concat!(
            r#"{"timestamp":"2026-12-20T09:20:00.000Z","type":"session_meta","payload":{"id":"a2222222-2222-4222-8222-222222222222","cwd":"/work/other-project","model_provider":"oss","cli_version":"0.52.0"}}"#,
            "\n",
            r#"{"timestamp":"2026-12-20T09:20:01.000Z","type":"turn_context","payload":{"model":"local-model-a","cwd":"/work/other-project"}}"#,
            "\n",
            r#"{"timestamp":"2026-12-20T09:20:02.000Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":11,"output_tokens":7}}}}"#,
            "\n",
            r#"{"timestamp":"2026-12-20T09:20:03.000Z","type":"turn_context","payload":{"model":"local-model-b","cwd":"/work/other-project/subdir"}}"#,
            "\n",
            r#"{"timestamp":"2026-12-20T09:20:04.000Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"input_tokens":13,"output_tokens":8}}}}"#
        );
        home.create_file(
            ".codex/sessions/2026/12/21/rollout-2026-12-21T09-20-00-a2222222-2222-4222-8222-222222222222.jsonl",
            other,
        );

        let detection = detect_in(home.path());
        assert_eq!(detection.status, DetectionStatus::Available);
        assert!(detection.source_path.is_some());

        let batch = import_in(home.path()).unwrap();
        assert_eq!(batch.events.len(), 4);
        let mut by_session: BTreeMap<String, Vec<&UsageEvent>> = BTreeMap::new();
        for event in &batch.events {
            let usage = usage_of(event);
            by_session
                .entry(usage.session_id.clone().unwrap_or_default())
                .or_default()
                .push(usage);
        }
        assert_eq!(by_session.len(), 2);
        let codex_events = &by_session["e1111111-1111-4111-8111-111111111111"];
        assert_eq!(codex_events.len(), 2);
        assert!(codex_events
            .iter()
            .all(|usage| usage.cwd.as_deref() == Some("/home/dev/demo-project")));
        assert!(codex_events
            .iter()
            .all(|usage| usage.parent_session_id.is_none()));

        let other_events = &by_session["a2222222-2222-4222-8222-222222222222"];
        assert_eq!(other_events.len(), 2);
        assert_eq!(other_events[0].cwd.as_deref(), Some("/work/other-project"));
        assert_eq!(
            other_events[0].model_identifier.as_deref(),
            Some("local-model-a")
        );
        assert_eq!(other_events[0].model_provider.as_deref(), Some("oss"));
        assert_eq!(
            other_events[1].cwd.as_deref(),
            Some("/work/other-project/subdir")
        );
        assert_eq!(
            other_events[1].model_identifier.as_deref(),
            Some("local-model-b")
        );
        assert_eq!(other_events[0].project_id, None);
        assert_eq!(other_events[1].project_id, None);

        // Limit/since/dry_run contract through AgentUsageAdapter::import.
        let adapter = CodexUsageAdapter;
        let limited = adapter
            .import(&ImportContext {
                home: home.path().to_path_buf(),
                since: Some("2026-12-20T09:16:00Z".to_string()),
                dry_run: true,
                limit: Some(1),
            })
            .unwrap();
        assert_eq!(limited.events.len(), 1);

        // SessionLogImporter parse_session_log matches parse_text.
        let parsed = adapter
            .parse_session_log(&SessionLogInput::new(rollout.clone()))
            .unwrap();
        assert_eq!(parsed.events.len(), 2);
        let named = adapter
            .parse_session_log(&SessionLogInput::with_name(
                "rollout-2026-12-20T09-15-00-e1111111-1111-4111-8111-111111111111.jsonl",
                rollout,
            ))
            .unwrap();
        assert_eq!(named.events.len(), 2);
    }

    #[test]
    fn filename_fallback_session_id_and_aliases() {
        // No session_meta id → filename UUID fallback, not fabricated from timestamps.
        let text = r#"{"timestamp":"2026-12-20T13:00:00.000Z","type":"event_msg","payload":{"type":"token_count","info":{"lastTokenUsage":{"inputTokens":5,"outputTokens":6,"cachedInputTokens":2,"reasoningOutputTokens":1}}}}"#;
        let outcome = parse_text_with_hint(
            text,
            &ParseHint {
                source_name: Some(
                    "rollout-2026-12-20T13-00-00-b3333333-3333-4333-8333-333333333333.jsonl"
                        .to_string(),
                ),
            },
        );
        assert_eq!(outcome.events.len(), 1);
        let usage = usage_of(&outcome.events[0]);
        assert_eq!(
            usage.session_id.as_deref(),
            Some("b3333333-3333-4333-8333-333333333333")
        );
        assert_eq!(
            usage.idempotency_key.as_deref(),
            Some("codex:b3333333-3333-4333-8333-333333333333:1")
        );
        assert_eq!(usage.input_tokens, Some(5));
        assert_eq!(usage.output_tokens, Some(6));
        assert_eq!(usage.cache_read_tokens, Some(2));
        assert_eq!(usage.reasoning_tokens, Some(1));

        // Non-rollout name → no fallback id, key stays deterministic.
        let unnamed = parse_text(text);
        assert_eq!(usage_of(&unnamed.events[0]).session_id, None);
        assert_eq!(
            usage_of(&unnamed.events[0]).idempotency_key.as_deref(),
            Some("codex:unknown-session:1")
        );
    }

    #[test]
    fn interrupted_and_partial_status_markers_map_completeness() {
        let text = concat!(
            r#"{"timestamp":"2026-12-20T14:00:00.000Z","type":"session_meta","payload":{"id":"sess-status"}}"#,
            "\n",
            r#"{"timestamp":"2026-12-20T14:00:01.000Z","type":"event_msg","payload":{"type":"token_count","status":"interrupted","info":{"last_token_usage":{"input_tokens":1,"output_tokens":2}}}}"#,
            "\n",
            r#"{"timestamp":"2026-12-20T14:00:02.000Z","type":"event_msg","payload":{"type":"token_count","finish_reason":"partial","info":{"last_token_usage":{"input_tokens":1,"output_tokens":2}}}}"#
        );
        let outcome = parse_text(text);
        assert_eq!(outcome.events.len(), 2);
        assert_eq!(
            usage_of(&outcome.events[0]).completeness,
            Completeness::Interrupted
        );
        assert_eq!(
            usage_of(&outcome.events[1]).completeness,
            Completeness::Partial
        );
    }

    #[test]
    fn capability_declarations_and_compatibility_record() {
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
            CapabilityState::Unknown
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
            CapabilityState::Unknown
        );
        assert_eq!(
            caps.state(RequiredCapability::TaskOutcome),
            CapabilityState::Unknown
        );
        assert_eq!(caps.tokens_input, CapabilityState::Supported);
        assert_eq!(caps.tokens_output, CapabilityState::Supported);
        assert_eq!(caps.tokens_reasoning, CapabilityState::Supported);
        assert_eq!(caps.cache_read, CapabilityState::Supported);
        assert_eq!(caps.cache_write, CapabilityState::NotSupported);
        assert_eq!(caps.cost_actual, CapabilityState::NotSupported);
        assert_eq!(caps.cost_estimated, CapabilityState::PartiallySupported);
        assert_eq!(caps.currency, CapabilityState::PartiallySupported);
        assert_eq!(caps.allowance_consumption, CapabilityState::Unknown);
        assert_eq!(caps.ttft, CapabilityState::NotSupported);
        assert_eq!(caps.task_id, CapabilityState::NotSupported);
        assert!(caps.historical_import);
        assert!(!caps.live_events);

        let compat = compatibility();
        assert!(compat.validate().is_ok());
        assert_eq!(compat.agent_id, "codex");
        assert_eq!(compat.vendor.as_deref(), Some("OpenAI"));
        assert_eq!(compat.integration_status, IntegrationStatus::Experimental);
        assert_eq!(compat.supported_versions, vec!["codex-rollout-jsonl"]);
        assert!(compat
            .integration_methods
            .contains(&IntegrationMethod::StructuredSessionLog));
        assert!(compat
            .integration_methods
            .contains(&IntegrationMethod::LifecycleHooks));
        assert!(!compat.docs_links.is_empty());
        assert_eq!(compat.last_verified.as_deref(), Some("2026-12-20"));

        let adapter = CodexUsageAdapter;
        assert_eq!(IntegrationAdapter::adapter_id(&adapter), "codex");
        assert_eq!(adapter_id(), "codex");
        assert_eq!(
            IntegrationAdapter::display_name(&adapter),
            "OpenAI Codex CLI / Codex app"
        );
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
            &["codex-rollout-jsonl"]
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
        assert!(IntegrationAdapter::compatibility(&adapter)
            .validate()
            .is_ok());
    }

    #[test]
    fn empty_and_unparseable_input_never_panics() {
        let empty = parse_text("");
        assert_eq!(empty, ParseOutcome::default());
        let garbage = parse_text("not json\n\n{\"type\":\n{}");
        assert_eq!(garbage.events.len(), 0);
        assert_eq!(garbage.malformed, 2);
        // Non-object JSON is malformed; empty object is silently skipped.
        assert_eq!(garbage.skipped, 1);
    }
}
