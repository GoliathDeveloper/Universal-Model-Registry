//! Gemini CLI session JSON usage importer (Inc-5 / USAGE-5.5).
//!
//! Pure parser [`parse_text`] over the documented Gemini CLI chat-session JSON
//! (`~/.gemini/tmp/<project_hash>/chats/session-*.json`) plus a thin read-only
//! filesystem wrapper ([`import_from_path`] / [`import_in`] / [`detect_in`]).
//!
//! ## What is read (structural only)
//!
//! Each session file is one JSON document
//! `{sessionId?, projectHash?, startTime?, lastUpdated?, messages:[...]}`.
//! Only structural fields from the doc 19 §4.2 allow-list are mapped:
//!
//! * Session header: `sessionId` (alias `session_id`), `projectHash` (alias
//!   `project_hash`), `startTime`, `lastUpdated`, optional assumed `cwd` and
//!   `provider`. Missing `sessionId` falls back to the file stem
//!   (`session-<ts>-<id>`); with neither, the session is skipped with a
//!   diagnostic (never invent ids).
//! * `messages[]` element with `type == "gemini"` **and** a `tokens` object
//!   emits one `UsageEvent`. `user`/`info`/token-less messages are skipped.
//!   `content`, prompt/response text, `thoughts` text, `toolCalls` and
//!   function arguments are never read into events, metadata or diagnostics.
//! * Token mapping (null-preserving): `tokens.input` → `input_tokens`,
//!   `tokens.output` → `output_tokens`, `tokens.cached` → `cache_read_tokens`,
//!   `tokens.thoughts` → `reasoning_tokens`; `tokens.tool` is stored only as
//!   `usage_metadata_json.tool_tokens` (never added to output); `tokens.total`
//!   is stored only as `reported_total` / `total_tokens` metadata.
//!   `cache_write_tokens` is always `null` (undocumented).
//! * `messages[].model` (alias `model_name`/`modelId`) → `model_identifier` /
//!   `model_id`, inheriting the file-level/last-known model when absent.
//!   Provider is separate from model: `model_provider`/`provider_id` come only
//!   from an explicit source `provider` alias, else `null`.
//! * `projectHash` → `project_id`; optional `~/.gemini/projects.json`
//!   hash→path mapping fills `cwd` when available, otherwise root `cwd` alias.
//! * Timestamps: `messages[].timestamp` (RFC3339 UTC or epoch milliseconds).
//!   The first gemini message may fall back to the session `startTime`; any
//!   other usage-bearing message without a valid timestamp is skipped as
//!   malformed. Optional `durationMs`/`duration_ms` is tolerated (otherwise
//!   `null`); `ttft_ms` is always `null`.
//! * Cost: Gemini CLI chats carry no provider cost metric, so
//!   `actual_cost_nanos` is `null` unless a provider cost field is explicitly
//!   present; `estimated_cost_nanos`/`currency` stay `null` (registry pricing
//!   enrichment is an ingest concern) and `billing_source = unknown`,
//!   `cost_provenance = unknown`, `cost_confidence = unknown`.
//! * Completeness: interrupted/aborted status → `interrupted`; error/partial
//!   status or a structurally incomplete `tokens` object (any of input, output,
//!   cached, thoughts, tool, total missing) → `partial`; otherwise `complete`.
//! * Malformed input: whole-file JSON parse failure (truncated/partially
//!   written chat) yields zero events for that file, one malformed count and a
//!   diagnostic; non-object roots, missing/non-array `messages`, non-object
//!   message entries and malformed message `tokens` are tolerated without
//!   panicking and never echo source text.
//!
//! ## Idempotency (doc 19 §1.5)
//!
//! `gemini-cli:<session_id>:<message_id>` (fallback `:<gemini_ordinal>`),
//! bounded to 512 chars, derived only from structural ids/ordinals.
//!
//! ## Multi-project / concurrency
//!
//! Project identity is `projectHash` (or the `<project_hash>` directory segment
//! as a wrapper hint). Multiple concurrent sessions sharing a hash keep their
//! own `session_id`; totals are never merged and no parent/child relationships
//! are inferred (all `parent_session_id = null`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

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
    base_compatibility_record, entry_idempotency_key, json_u64, json_u64_alias,
    major_units_to_nanos, non_empty_string, normalize_timestamp, structural_object, ParseOutcome,
    SHARED_SCHEMA_VERSION,
};

/// Stable adapter id.
pub const ADAPTER_ID: &str = "gemini-cli";
/// Human-readable display name.
pub const DISPLAY_NAME: &str = "Google Gemini CLI";
/// Adapter implementation version.
pub const ADAPTER_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Supported source format tags (doc 19 §1.1 / §4.1).
pub const SOURCE_FORMATS: &[&str] = &["gemini-cli-session-json"];

/// Alias keys accepted for the documented session id.
const SESSION_ID_KEYS: &[&str] = &["sessionId", "session_id"];
/// Alias keys accepted for the documented project hash.
const PROJECT_HASH_KEYS: &[&str] = &["projectHash", "project_hash"];
/// Alias keys accepted for a resolved/assumed working directory.
const CWD_KEYS: &[&str] = &["cwd", "projectPath", "project_path"];
/// Alias keys accepted for the session start timestamp.
const START_TIME_KEYS: &[&str] = &["startTime", "start_time", "startedAt", "started_at"];
/// Alias keys accepted for the message timestamp.
const MESSAGE_TIME_KEYS: &[&str] = &["timestamp", "time", "createdAt", "created_at"];
/// Alias keys accepted for the message model identifier.
const MODEL_KEYS: &[&str] = &["model", "model_name", "modelId", "model_id"];
/// Alias keys accepted for the optional provider field.
const PROVIDER_KEYS: &[&str] = &["provider"];
/// Alias keys accepted for the message status/finish reason.
const STATUS_KEYS: &[&str] = &["status", "finishReason", "finish_reason", "finish"];

/// Gemini CLI session JSON usage adapter.
#[derive(Debug, Default, Clone, Copy)]
pub struct GeminiUsageAdapter;

/// Stable adapter id (free-function form used by all usage modules).
pub fn adapter_id() -> &'static str {
    ADAPTER_ID
}

/// Explicit capability declaration per doc 19 §4.3.
pub fn capabilities() -> AdapterCapabilities {
    use CapabilityState::{NotSupported, PartiallySupported, Supported, Unknown};
    let mut caps = AdapterCapabilities::default();
    caps.required
        .insert(RequiredCapability::AgentIdentification, Supported);
    caps.required
        .insert(RequiredCapability::AgentVersion, Unknown);
    caps.required.insert(
        RequiredCapability::ProjectIdentification,
        PartiallySupported,
    );
    caps.required
        .insert(RequiredCapability::SessionIdentification, Supported);
    caps.required.insert(
        RequiredCapability::ParentSessionIdentification,
        NotSupported,
    );
    caps.required
        .insert(RequiredCapability::ModelIdentification, Supported);
    caps.required
        .insert(RequiredCapability::ProviderIdentification, Unknown);
    caps.required
        .insert(RequiredCapability::RequestLifecycle, PartiallySupported);
    caps.required
        .insert(RequiredCapability::TokenUsage, Supported);
    caps.required
        .insert(RequiredCapability::CostMetadata, PartiallySupported);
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

/// Gemini compatibility row based on the shared default registry: Google
/// vendor, lifecycle-hook (planned) + structured chat-session parser methods,
/// `Experimental` once fixture-driven import is implemented.
pub fn compatibility() -> CompatibilityRecord {
    let mut record = base_compatibility_record(ADAPTER_ID);
    record.vendor = Some("Google".to_string());
    record.integration_methods = vec![
        IntegrationMethod::LifecycleHooks,
        IntegrationMethod::StructuredSessionLog,
    ];
    record.supported_versions = vec!["gemini-cli-session-json".to_string()];
    record.subagent_support = Some(CapabilityState::Unknown);
    record.provider_flexibility =
        Some("medium-high (Google AI/Vertex/other routing; docs list model routing)".to_string());
    record.local_model_support = Some("limited".to_string());
    record.integration_status = IntegrationStatus::Experimental;
    record.last_verified = Some("2026-12-20".to_string());
    record.docs_links = vec!["https://github.com/google-gemini/gemini-cli".to_string()];
    record
}

/// Read-only detection over an explicit home (never ambient `$HOME`).
///
/// Gemini CLI chats live under `home/.gemini/tmp/<project_hash>/chats/`
/// (`session-*.json`). Antigravity data under `home/.gemini` (e.g.
/// `antigravity*`, `config/`, `conversation_summaries.db`) is ignored and
/// reported as `NoData` rather than misread as Gemini CLI logs.
pub fn detect_in(home: &Path) -> AdapterDetection {
    let gemini_root = home.join(".gemini");
    if !gemini_root.is_dir() {
        return AdapterDetection::no_data(ADAPTER_ID, "~/.gemini not found");
    }
    match collect_documented_session_files(&gemini_root) {
        Ok(files) if !files.is_empty() => {
            let source = files[0]
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| gemini_root.to_string_lossy().into_owned());
            AdapterDetection::available(ADAPTER_ID, source)
        }
        Ok(_) => {
            if has_antigravity_markers(&gemini_root) {
                AdapterDetection::no_data(
                    ADAPTER_ID,
                    "no Gemini CLI chat sessions; Antigravity data ignored",
                )
            } else {
                AdapterDetection::no_data(
                    ADAPTER_ID,
                    "no Gemini CLI chat session files under ~/.gemini/tmp/*/chats",
                )
            }
        }
        Err(err) => {
            AdapterDetection::no_data(ADAPTER_ID, format!("cannot read ~/.gemini/tmp: {err}"))
        }
    }
}

/// Pure parser over Gemini CLI session JSON text. Never touches the
/// filesystem/environment and never panics on malformed input.
pub fn parse_text(text: &str) -> ParseOutcome {
    parse_text_with_hint(text, &ParseHint::default())
}

/// Import Gemini CLI session JSON from a file, or a directory tree containing
/// session JSON files (sorted deterministic order). `projects.json` and
/// Antigravity directories are never parsed as sessions.
pub fn import_from_path(path: &Path) -> Result<ImportBatch, UsageError> {
    if path.is_file() {
        return import_file(path);
    }
    if path.is_dir() {
        let files = collect_importable_json_files(path).map_err(|err| {
            UsageError::Io(format!("cannot read Gemini CLI session directory: {err}"))
        })?;
        let mut batch = ImportBatch::default();
        if files.is_empty() {
            batch.diagnostics.push(ParseDiagnostic {
                line: None,
                message: "no Gemini CLI session JSON files under the given directory".to_string(),
            });
            return Ok(batch);
        }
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
            message: "Gemini CLI session path not found".to_string(),
        }],
        ..ImportBatch::default()
    })
}

/// Import Gemini CLI chat sessions under an explicit home
/// (`<home>/.gemini/tmp/*/chats/session-*.json`). Absent data or only
/// Antigravity data → zero events with an explicit diagnostic (never guessed).
pub fn import_in(home: &Path) -> Result<ImportBatch, UsageError> {
    let gemini_root = home.join(".gemini");
    if !gemini_root.is_dir() {
        return Ok(ImportBatch {
            diagnostics: vec![ParseDiagnostic {
                line: None,
                message: "no Gemini CLI chat sessions: ~/.gemini not found".to_string(),
            }],
            ..ImportBatch::default()
        });
    }
    let files = collect_documented_session_files(&gemini_root)
        .map_err(|err| UsageError::Io(format!("cannot read Gemini CLI chats: {err}")))?;
    if files.is_empty() {
        let reason = if has_antigravity_markers(&gemini_root) {
            "no Gemini CLI chat sessions; Antigravity data ignored"
        } else {
            "no Gemini CLI chat sessions under ~/.gemini/tmp/*/chats"
        };
        return Ok(ImportBatch {
            diagnostics: vec![ParseDiagnostic {
                line: None,
                message: reason.to_string(),
            }],
            ..ImportBatch::default()
        });
    }
    let mut batch = ImportBatch::default();
    for file in files {
        let one = import_file(&file)?;
        batch.events.extend(one.events);
        batch.diagnostics.extend(one.diagnostics);
        batch.skipped += one.skipped;
    }
    Ok(batch)
}

fn import_file(path: &Path) -> Result<ImportBatch, UsageError> {
    let text = std::fs::read_to_string(path)
        .map_err(|err| UsageError::Io(format!("cannot read Gemini CLI session file: {err}")))?;
    let hint = hint_from_path(path);
    let outcome = parse_text_with_hint(&text, &hint);
    Ok(ImportBatch {
        events: outcome.events,
        diagnostics: outcome.diagnostics,
        skipped: outcome.skipped + outcome.malformed,
    })
}

impl IntegrationAdapter for GeminiUsageAdapter {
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

impl SessionLogImporter for GeminiUsageAdapter {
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

impl AgentUsageAdapter for GeminiUsageAdapter {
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
    /// Source file name for diagnostics and missing-sessionId fallback stem.
    source_name: Option<String>,
    /// Project hash derived from the `<...>/tmp/<hash>/chats/` folder layout.
    project_hash_hint: Option<String>,
    /// Optional projects.json hash → cwd map loaded by the fs wrapper.
    project_paths: BTreeMap<String, String>,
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
        project_hash_hint: project_hash_hint_from_path(path),
        project_paths: BTreeMap::new(),
    }
}

fn hint_from_path(path: &Path) -> ParseHint {
    ParseHint {
        source_name: path
            .file_name()
            .and_then(|s| s.to_str())
            .map(str::to_string)
            .or_else(|| path.to_str().map(str::to_string)),
        project_hash_hint: project_hash_hint_from_path(path),
        project_paths: projects_path_for_path(path)
            .map(|p| load_projects_map(&p))
            .unwrap_or_default(),
    }
}

/// `<...>/.gemini/tmp/<project_hash>/chats/session-*.json` → project hash from
/// the `<tmp>/<hash>/chats/` directory layout.
fn project_hash_hint_from_path(path: &Path) -> Option<String> {
    let comps: Vec<String> = path
        .components()
        .filter_map(|c| c.as_os_str().to_str().map(str::to_string))
        .collect();
    for i in 0..comps.len() {
        if comps[i] == "tmp"
            && i + 2 < comps.len()
            && comps[i + 2] == "chats"
            && !comps[i + 1].trim().is_empty()
        {
            return Some(comps[i + 1].clone());
        }
    }
    None
}

fn projects_path_for_path(path: &Path) -> Option<PathBuf> {
    let mut cursor = Some(path);
    while let Some(current) = cursor {
        if current.file_name().and_then(|s| s.to_str()) == Some(".gemini") {
            let candidate = current.join("projects.json");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        let candidate = current.join(".gemini").join("projects.json");
        if candidate.is_file() {
            return Some(candidate);
        }
        cursor = current.parent();
    }
    None
}

/// Tolerant loader for the optional version-dependent `~/.gemini/projects.json`
/// hash→path map: direct object, nested `projects` object, object values with
/// `{path|cwd|projectPath}`, or an array of `{hash|projectHash, path|cwd}`.
fn load_projects_map(path: &Path) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Ok(text) = std::fs::read_to_string(path) else {
        return out;
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return out;
    };
    let root = value.get("projects").unwrap_or(&value);
    if let Some(map) = root.as_object() {
        for (key, val) in map {
            let resolved = non_empty_string(Some(val)).or_else(|| {
                non_empty_string(first_value(
                    val,
                    &["path", "cwd", "projectPath", "project_path", "root"],
                ))
            });
            if let Some(resolved) = resolved {
                out.insert(key.clone(), resolved);
            }
        }
    } else if let Some(items) = root.as_array() {
        for item in items {
            let key = non_empty_string(first_value(
                item,
                &["hash", "projectHash", "project_hash", "id"],
            ));
            let resolved = non_empty_string(first_value(
                item,
                &["path", "cwd", "projectPath", "project_path", "root"],
            ));
            if let (Some(key), Some(resolved)) = (key, resolved) {
                out.insert(key, resolved);
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Filesystem discovery helpers
// ---------------------------------------------------------------------------

/// Documented Gemini CLI chat session files:
/// `<gemini_root>/tmp/<project_hash>/chats/session-*.json`.
fn collect_documented_session_files(gemini_root: &Path) -> std::io::Result<Vec<PathBuf>> {
    let tmp = gemini_root.join("tmp");
    if !tmp.is_dir() {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&tmp)? {
        let entry = entry?;
        let project_dir = entry.path();
        if !project_dir.is_dir() {
            continue;
        }
        let chats_dir = project_dir.join("chats");
        if !chats_dir.is_dir() {
            continue;
        }
        for chat_entry in std::fs::read_dir(&chats_dir)? {
            let chat_entry = chat_entry?;
            let path = chat_entry.path();
            if path.is_file() && is_documented_session_file(&path) {
                files.push(path);
            }
        }
    }
    files.sort();
    Ok(files)
}

fn is_documented_session_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower.starts_with("session-") && lower.ends_with(".json")
}

/// Generic directory importer: recursive `.json` files, excluding
/// `projects.json`/Antigravity directories.
fn collect_importable_json_files(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    collect_importable_recursive(dir, &mut files)?;
    files.sort();
    Ok(files)
}

fn collect_importable_recursive(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if name.starts_with("antigravity") || name == "config" {
                continue;
            }
            collect_importable_recursive(&path, out)?;
        } else if is_importable_json(&path) {
            out.push(path);
        }
    }
    Ok(())
}

fn is_importable_json(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    if lower == "projects.json" || lower.starts_with("conversation_summaries") {
        return false;
    }
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("json"))
        .unwrap_or(false)
}

fn has_antigravity_markers(gemini_root: &Path) -> bool {
    if gemini_root.join("conversation_summaries.db").exists() {
        return true;
    }
    if gemini_root.join("config").is_dir() {
        return true;
    }
    for name in ["antigravity", "antigravity-cli"] {
        if gemini_root.join(name).exists() {
            return true;
        }
    }
    if let Ok(entries) = std::fs::read_dir(gemini_root) {
        for entry in entries.flatten() {
            if entry
                .file_name()
                .to_str()
                .map(|n| n.to_ascii_lowercase().starts_with("antigravity"))
                .unwrap_or(false)
            {
                return true;
            }
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Parser internals
// ---------------------------------------------------------------------------

fn parse_text_with_hint(text: &str, hint: &ParseHint) -> ParseOutcome {
    let source = hint.source_name.as_deref();
    let mut malformed = 0usize;
    let mut diagnostics: Vec<ParseDiagnostic> = Vec::new();

    let trimmed = text.trim();
    if trimmed.is_empty() {
        return ParseOutcome::new(
            Vec::new(),
            0,
            1,
            vec![make_diag(source, None, "empty Gemini CLI session file")],
        );
    }

    let root: Value = match serde_json::from_str::<Value>(trimmed) {
        Ok(value) if value.is_object() => value,
        Ok(_) => {
            malformed += 1;
            diagnostics.push(make_diag(
                source,
                None,
                "non-object Gemini CLI session JSON skipped",
            ));
            return ParseOutcome::new(Vec::new(), 0, malformed, diagnostics);
        }
        Err(_) => {
            // Never echo source text: it may contain prompt/content canaries.
            malformed += 1;
            diagnostics.push(make_diag(
                source,
                None,
                "invalid or truncated Gemini CLI session JSON skipped",
            ));
            return ParseOutcome::new(Vec::new(), 0, malformed, diagnostics);
        }
    };

    let Some(messages) = root.get("messages").and_then(Value::as_array) else {
        malformed += 1;
        diagnostics.push(make_diag(
            source,
            None,
            "Gemini CLI session missing messages array",
        ));
        return ParseOutcome::new(Vec::new(), 0, malformed, diagnostics);
    };

    // Session identity: header sessionId, else source file stem (never invented).
    let session_id = non_empty_string(first_value(&root, SESSION_ID_KEYS))
        .or_else(|| source_stem(hint.source_name.as_deref()));
    let Some(session_id) = session_id else {
        malformed += 1;
        diagnostics.push(make_diag(
            source,
            None,
            "missing sessionId and source file name; Gemini CLI session skipped",
        ));
        return ParseOutcome::new(Vec::new(), 0, malformed, diagnostics);
    };

    let project_id = non_empty_string(first_value(&root, PROJECT_HASH_KEYS))
        .or_else(|| hint.project_hash_hint.clone());
    let mapped_cwd = project_id
        .as_deref()
        .and_then(|hash| hint.project_paths.get(hash))
        .cloned();
    let cwd = mapped_cwd.or_else(|| non_empty_string(first_value(&root, CWD_KEYS)));
    let start_time = first_value(&root, START_TIME_KEYS).and_then(normalize_timestamp);
    let mut current_model = non_empty_string(first_value(&root, MODEL_KEYS));
    let mut current_provider = non_empty_string(first_value(&root, PROVIDER_KEYS));
    let file_provider = current_provider.clone();

    let mut events: Vec<IntegrationEvent> = Vec::new();
    let mut skipped = 0usize;
    let mut gemini_ordinal = 0usize;

    for (idx, message) in messages.iter().enumerate() {
        let msg_no = idx + 1;
        if !message.is_object() {
            skipped += 1;
            diagnostics.push(make_diag(
                source,
                Some(msg_no),
                "non-object message entry skipped",
            ));
            continue;
        }
        let msg_type = non_empty_string(message.get("type"));
        let is_gemini = msg_type
            .as_deref()
            .map(|t| t.eq_ignore_ascii_case("gemini"))
            .unwrap_or(false);
        if !is_gemini {
            // user/info/other messages carry no usage; content is never read.
            skipped += 1;
            continue;
        }
        gemini_ordinal += 1;

        let tokens = match message.get("tokens") {
            None | Some(Value::Null) => {
                skipped += 1;
                continue;
            }
            Some(Value::Object(map)) => map,
            Some(_) => {
                malformed += 1;
                diagnostics.push(make_diag(
                    source,
                    Some(msg_no),
                    "gemini message tokens is not an object; skipped",
                ));
                continue;
            }
        };
        let tokens_value = Value::Object(tokens.clone());

        // Raw model/provider update (only structural fields; never content).
        let raw_model = non_empty_string(first_value(message, MODEL_KEYS));
        if raw_model.is_some() {
            current_model = raw_model.clone();
        }
        let model = raw_model.or_else(|| current_model.clone());
        let raw_provider = non_empty_string(first_value(message, PROVIDER_KEYS));
        if raw_provider.is_some() {
            current_provider = raw_provider;
        }
        let provider = current_provider.clone().or_else(|| file_provider.clone());

        // Timestamp: message timestamp, then session startTime for first only.
        let occurred_at =
            match first_value(message, MESSAGE_TIME_KEYS).and_then(normalize_timestamp) {
                Some(timestamp) => timestamp,
                None if gemini_ordinal == 1 => match start_time.clone() {
                    Some(timestamp) => timestamp,
                    None => {
                        malformed += 1;
                        diagnostics.push(make_diag(
                            source,
                            Some(msg_no),
                            "gemini message missing valid timestamp; skipped",
                        ));
                        continue;
                    }
                },
                None => {
                    malformed += 1;
                    diagnostics.push(make_diag(
                        source,
                        Some(msg_no),
                        "gemini message missing valid timestamp; skipped",
                    ));
                    continue;
                }
            };

        let message_id = non_empty_string(message.get("id"));
        let id_component = message_id
            .clone()
            .unwrap_or_else(|| gemini_ordinal.to_string());
        let idempotency_key = entry_idempotency_key(
            ADAPTER_ID,
            Some(session_id.as_str()),
            Some(id_component.as_str()),
        );

        // Null-preserving token mapping (aliases tolerated, never zero-filled).
        let input_tokens = json_u64_alias(
            &tokens_value,
            ["input", "input_tokens", "inputTokens", "prompt_tokens"],
        );
        let output_tokens = json_u64_alias(
            &tokens_value,
            [
                "output",
                "output_tokens",
                "outputTokens",
                "completion_tokens",
            ],
        );
        let cache_read_tokens = json_u64_alias(
            &tokens_value,
            [
                "cached",
                "cache_read",
                "cacheRead",
                "cached_tokens",
                "cached_input_tokens",
            ],
        );
        let reasoning_tokens = json_u64_alias(
            &tokens_value,
            [
                "thoughts",
                "reasoning",
                "reasoning_tokens",
                "thought_tokens",
            ],
        );
        let tool_tokens = json_u64_alias(&tokens_value, ["tool", "tool_tokens", "toolTokens"]);
        let reported_total =
            json_u64_alias(&tokens_value, ["total", "total_tokens", "totalTokens"]);

        let tokens_structurally_complete = [
            ["input", "input_tokens", "inputTokens", "prompt_tokens"].as_slice(),
            [
                "output",
                "output_tokens",
                "outputTokens",
                "completion_tokens",
            ]
            .as_slice(),
            [
                "cached",
                "cache_read",
                "cacheRead",
                "cached_tokens",
                "cached_input_tokens",
            ]
            .as_slice(),
            [
                "thoughts",
                "reasoning",
                "reasoning_tokens",
                "thought_tokens",
            ]
            .as_slice(),
            ["tool", "tool_tokens", "toolTokens"].as_slice(),
            ["total", "total_tokens", "totalTokens"].as_slice(),
        ]
        .iter()
        .all(|keys| {
            keys.iter()
                .any(|k| json_u64(tokens_value.get(*k)).is_some())
        });

        let status = non_empty_string(first_value(message, STATUS_KEYS));
        let interrupted_flag = message
            .get("interrupted")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || message
                .get("aborted")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let status_lower = status
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        let completeness = if interrupted_flag
            || matches!(
                status_lower.as_str(),
                "interrupted" | "aborted" | "cancelled" | "canceled"
            ) {
            Completeness::Interrupted
        } else if matches!(
            status_lower.as_str(),
            "error" | "partial" | "pending" | "deferred" | "incomplete" | "failed"
        ) || !tokens_structurally_complete
        {
            Completeness::Partial
        } else {
            Completeness::Complete
        };

        let duration_ms = json_u64_alias(message, ["durationMs", "duration_ms", "duration"]);
        let cost = map_cost(message);

        let usage_metadata_json = build_usage_metadata(
            message_id.as_deref(),
            &session_id,
            project_id.as_deref(),
            cwd.as_deref(),
            occurred_at.as_str(),
            model.as_deref(),
            provider.as_deref(),
            status.as_deref(),
            input_tokens,
            output_tokens,
            reasoning_tokens,
            cache_read_tokens,
            tool_tokens,
            reported_total,
            duration_ms,
        );
        let raw_source_json = build_raw_source(
            message_id.as_deref(),
            &session_id,
            project_id.as_deref(),
            cwd.as_deref(),
            occurred_at.as_str(),
            model.as_deref(),
            provider.as_deref(),
            input_tokens,
            output_tokens,
            reasoning_tokens,
            cache_read_tokens,
            tool_tokens,
            reported_total,
        );

        let event = UsageEvent {
            id: String::new(),
            idempotency_key: Some(idempotency_key),
            occurred_at,
            ingested_at: String::new(),
            source: "agent".to_string(),
            adapter_id: ADAPTER_ID.to_string(),
            adapter_version: Some(ADAPTER_VERSION.to_string()),
            adapter_schema_version: Some(SHARED_SCHEMA_VERSION.to_string()),
            provider_id: provider.clone(),
            provider_endpoint: None,
            model_id: model.clone(),
            model_version: None,
            agent_id: Some(ADAPTER_ID.to_string()),
            agent_version: None,
            agent_role: None,
            project_id: project_id.clone(),
            cwd: cwd.clone(),
            session_id: Some(session_id.clone()),
            parent_session_id: None,
            agent_instance_id: None,
            task_id: None,
            agent_vendor: Some("Google".to_string()),
            agent_application: Some("Gemini CLI".to_string()),
            model_provider: provider,
            inference_endpoint: None,
            model_identifier: model,
            billing_provider: None,
            input_tokens,
            output_tokens,
            reasoning_tokens,
            cache_read_tokens,
            cache_write_tokens: None,
            request_count: 1,
            duration_ms,
            ttft_ms: None,
            tokens_per_second: None,
            actual_cost_nanos: cost.actual_cost_nanos,
            estimated_cost_nanos: None,
            currency: cost.currency,
            billing_source: cost.billing_source,
            cost_provenance: cost.cost_provenance,
            cost_confidence: cost.cost_confidence,
            allowance_consumption: None,
            usage_metadata_json,
            raw_source_json,
            completeness,
        };

        events.push(IntegrationEvent::from_usage(
            ADAPTER_ID,
            SHARED_SCHEMA_VERSION,
            event,
        ));
    }

    ParseOutcome::new(events, skipped, malformed, diagnostics)
}

fn source_stem(source_name: Option<&str>) -> Option<String> {
    let name = source_name?.trim();
    if name.is_empty() {
        return None;
    }
    Path::new(name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .map(str::trim)
        .filter(|stem| !stem.is_empty())
        .map(str::to_string)
}

fn first_value<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter()
        .find_map(|key| value.get(*key))
        .filter(|v| !v.is_null())
}

fn make_diag(
    source: Option<&str>,
    line: Option<usize>,
    message: impl Into<String>,
) -> ParseDiagnostic {
    let message = message.into();
    ParseDiagnostic {
        line,
        message: match source {
            Some(source) => format!("{source}: {message}"),
            None => message,
        },
    }
}

struct CostOutcome {
    actual_cost_nanos: Option<i64>,
    currency: Option<String>,
    billing_source: BillingSource,
    cost_provenance: CostProvenance,
    cost_confidence: CostConfidence,
}

fn map_cost(message: &Value) -> CostOutcome {
    let mut nanos: Option<i64> = None;
    let mut currency = explicit_currency(message);

    if let Some(cost_value) = first_value(message, &["cost", "total_cost_usd", "cost_usd"]) {
        match cost_value {
            Value::Number(number) => {
                nanos = number.as_f64().and_then(major_units_to_nanos);
            }
            Value::Object(cost_object) => {
                let cost_struct = Value::Object(cost_object.clone());
                currency = currency.or_else(|| explicit_currency(&cost_struct));
                if let Some(n) = json_u64(first_value(&cost_struct, &["nanos", "cost_nanos"])) {
                    nanos = i64::try_from(n).ok();
                } else if let Some(amount) =
                    first_value(&cost_struct, &["total", "amount", "total_cost_usd", "usd"])
                        .and_then(Value::as_f64)
                {
                    nanos = major_units_to_nanos(amount);
                }
            }
            _ => {}
        }
    }
    if nanos.is_none() {
        if let Some(n) = json_u64(first_value(message, &["cost_nanos", "costNanos"])) {
            nanos = i64::try_from(n).ok();
        }
    }
    if let Some(cost) = nanos {
        CostOutcome {
            actual_cost_nanos: Some(cost),
            currency,
            billing_source: BillingSource::Unknown,
            cost_provenance: CostProvenance::ProviderReportedActual,
            cost_confidence: CostConfidence::High,
        }
    } else {
        CostOutcome {
            actual_cost_nanos: None,
            currency: None,
            billing_source: BillingSource::Unknown,
            cost_provenance: CostProvenance::Unknown,
            cost_confidence: CostConfidence::Unknown,
        }
    }
}

fn explicit_currency(object: &Value) -> Option<String> {
    let raw = non_empty_string(first_value(object, &["currency"]))?;
    let upper = raw.trim().to_ascii_uppercase();
    if upper.len() == 3 && upper.bytes().all(|b| b.is_ascii_uppercase()) {
        Some(upper)
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn build_usage_metadata(
    message_id: Option<&str>,
    session_id: &str,
    project_id: Option<&str>,
    cwd: Option<&str>,
    occurred_at: &str,
    model: Option<&str>,
    provider: Option<&str>,
    status: Option<&str>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    reasoning_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    tool_tokens: Option<u64>,
    reported_total: Option<u64>,
    duration_ms: Option<u64>,
) -> Option<Value> {
    let tokens_struct = structural_object(vec![
        ("input", input_tokens.map(|v| json!(v))),
        ("output", output_tokens.map(|v| json!(v))),
        ("reasoning", reasoning_tokens.map(|v| json!(v))),
        ("cache_read", cache_read_tokens.map(|v| json!(v))),
        ("total", reported_total.map(|v| json!(v))),
    ]);
    let mut metadata = structural_object(vec![
        ("kind", Some(json!("gemini_message"))),
        ("type", Some(json!("gemini"))),
        ("id", message_id.map(|s| Value::String(s.to_string()))),
        ("session_id", Some(json!(session_id))),
        (
            "project_id",
            project_id.map(|s| Value::String(s.to_string())),
        ),
        ("cwd", cwd.map(|s| Value::String(s.to_string()))),
        ("timestamp", Some(json!(occurred_at))),
        ("model", model.map(|s| Value::String(s.to_string()))),
        ("provider", provider.map(|s| Value::String(s.to_string()))),
        ("status", status.map(|s| Value::String(s.to_string()))),
        ("duration_ms", duration_ms.map(|v| json!(v))),
        ("input_tokens", input_tokens.map(|v| json!(v))),
        ("output_tokens", output_tokens.map(|v| json!(v))),
        ("reasoning_tokens", reasoning_tokens.map(|v| json!(v))),
        ("cache_read_tokens", cache_read_tokens.map(|v| json!(v))),
        ("total_tokens", reported_total.map(|v| json!(v))),
        ("tokens", tokens_struct),
    ]);
    // Doc 19 §4.2 names these two metadata fields explicitly; they are plain
    // numeric token counts (never source content), so preserve them alongside
    // the sanitized allow-listed structural object.
    if let Some(Value::Object(map)) = metadata.as_mut() {
        if let Some(tool) = tool_tokens {
            map.insert("tool_tokens".to_string(), json!(tool));
        }
        if let Some(total) = reported_total {
            map.insert("reported_total".to_string(), json!(total));
        }
    }
    metadata
}

#[allow(clippy::too_many_arguments)]
fn build_raw_source(
    message_id: Option<&str>,
    session_id: &str,
    project_id: Option<&str>,
    cwd: Option<&str>,
    occurred_at: &str,
    model: Option<&str>,
    provider: Option<&str>,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    reasoning_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    tool_tokens: Option<u64>,
    reported_total: Option<u64>,
) -> Option<Value> {
    let tokens_struct = structural_object(vec![
        ("input", input_tokens.map(|v| json!(v))),
        ("output", output_tokens.map(|v| json!(v))),
        ("reasoning", reasoning_tokens.map(|v| json!(v))),
        ("cache_read", cache_read_tokens.map(|v| json!(v))),
        ("total", reported_total.map(|v| json!(v))),
    ]);
    let mut raw = structural_object(vec![
        ("session_id", Some(json!(session_id))),
        (
            "project_id",
            project_id.map(|s| Value::String(s.to_string())),
        ),
        ("cwd", cwd.map(|s| Value::String(s.to_string()))),
        ("type", Some(json!("gemini"))),
        ("id", message_id.map(|s| Value::String(s.to_string()))),
        ("timestamp", Some(json!(occurred_at))),
        ("model", model.map(|s| Value::String(s.to_string()))),
        ("provider", provider.map(|s| Value::String(s.to_string()))),
        ("tokens", tokens_struct),
    ]);
    if let Some(Value::Object(map)) = raw.as_mut() {
        if let Some(tool) = tool_tokens {
            map.insert("tool_tokens".to_string(), json!(tool));
        }
        if let Some(total) = reported_total {
            map.insert("reported_total".to_string(), json!(total));
        }
    }
    raw
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::test_support::{fixture_text, TempHome};
    use umr_usage::adapter::{DetectionStatus, SessionLogInput};
    use umr_usage::event::IntegrationEventKind;
    use umr_usage::ingest::prepare_integration_event;

    fn usage_of(event: &IntegrationEvent) -> &UsageEvent {
        event.usage.as_ref().expect("inference event carries usage")
    }

    #[test]
    fn main_fixture_maps_all_token_categories_and_project_hash() {
        let outcome = parse_text(&fixture_text("gemini_cli_session.json"));
        assert_eq!(outcome.events.len(), 2, "events: {:#?}", outcome.events);
        // user message + token-less gemini message skipped.
        assert_eq!(outcome.skipped, 2);
        assert_eq!(outcome.malformed, 0);
        assert!(outcome.diagnostics.is_empty());

        for event in &outcome.events {
            assert_eq!(event.event_kind, IntegrationEventKind::Inference);
            assert_eq!(event.adapter_id, "gemini-cli");
            assert_eq!(event.adapter_schema_version, SHARED_SCHEMA_VERSION);
            event.validate().expect("valid integration event");
            usage_of(event).validate().expect("valid usage event");
        }

        // g0000002 — complete token object incl. thoughts/cached/tool/total.
        let first = usage_of(&outcome.events[0]);
        assert_eq!(
            first.idempotency_key.as_deref(),
            Some("gemini-cli:gemini-synth-session-0001:g0000002")
        );
        assert_eq!(first.occurred_at, "2026-12-20T09:20:04.000Z");
        assert_eq!(first.adapter_id, "gemini-cli");
        assert_eq!(
            first.adapter_schema_version.as_deref(),
            Some(SHARED_SCHEMA_VERSION)
        );
        assert_eq!(first.agent_id.as_deref(), Some("gemini-cli"));
        assert_eq!(first.agent_vendor.as_deref(), Some("Google"));
        assert_eq!(first.agent_application.as_deref(), Some("Gemini CLI"));
        assert_eq!(first.agent_version, None);
        assert_eq!(
            first.session_id.as_deref(),
            Some("gemini-synth-session-0001")
        );
        assert_eq!(first.parent_session_id, None);
        assert_eq!(first.project_id.as_deref(), Some("a1b2c3d4e5f60718"));
        assert_eq!(first.cwd.as_deref(), Some("/home/dev/demo-project"));
        assert_eq!(
            first.model_identifier.as_deref(),
            Some("gemini-example-pro")
        );
        assert_eq!(first.model_id.as_deref(), Some("gemini-example-pro"));
        // Provider is independent from model; no source provider → null.
        assert_eq!(first.model_provider, None);
        assert_eq!(first.provider_id, None);
        assert_eq!(first.input_tokens, Some(1200));
        assert_eq!(first.output_tokens, Some(340));
        assert_eq!(first.reasoning_tokens, Some(120));
        assert_eq!(first.cache_read_tokens, Some(800));
        assert_eq!(first.cache_write_tokens, None);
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
        assert_eq!(meta["kind"], "gemini_message");
        assert_eq!(meta["type"], "gemini");
        assert_eq!(meta["id"], "g0000002");
        assert_eq!(meta["session_id"], "gemini-synth-session-0001");
        assert_eq!(meta["project_id"], "a1b2c3d4e5f60718");
        assert_eq!(meta["model"], "gemini-example-pro");
        assert_eq!(meta["tool_tokens"], 20);
        assert_eq!(meta["reported_total"], 2480);
        assert_eq!(meta["tokens"]["input"], 1200);
        assert_eq!(meta["tokens"]["output"], 340);
        assert_eq!(meta["tokens"]["reasoning"], 120);
        assert_eq!(meta["tokens"]["cache_read"], 800);
        assert_eq!(meta["tokens"]["total"], 2480);
        let raw = first.raw_source_json.as_ref().unwrap();
        assert_eq!(raw["id"], "g0000002");
        assert_eq!(raw["type"], "gemini");
        assert_eq!(raw["model"], "gemini-example-pro");

        // g0000003 — missing cached/thoughts/tool stay null and partial.
        let second = usage_of(&outcome.events[1]);
        assert_eq!(
            second.idempotency_key.as_deref(),
            Some("gemini-cli:gemini-synth-session-0001:g0000003")
        );
        assert_eq!(second.occurred_at, "2026-12-20T09:21:10.000Z");
        assert_eq!(
            second.model_identifier.as_deref(),
            Some("gemini-example-flash")
        );
        assert_eq!(second.input_tokens, Some(600));
        assert_eq!(second.output_tokens, Some(80));
        assert_eq!(second.reasoning_tokens, None);
        assert_eq!(second.cache_read_tokens, None);
        assert_eq!(second.cache_write_tokens, None);
        assert_eq!(second.actual_cost_nanos, None);
        assert_eq!(second.estimated_cost_nanos, None);
        assert_eq!(second.currency, None);
        assert_eq!(second.completeness, Completeness::Partial);
        let meta = second.usage_metadata_json.as_ref().unwrap();
        assert!(meta["tool_tokens"].is_null());
        assert_eq!(meta["reported_total"], 680);
        assert_eq!(meta["tokens"].get("reasoning"), None);
        assert_eq!(meta["tokens"].get("cache_read"), None);
    }

    #[test]
    fn missing_token_fields_stay_null_and_aliases_are_tolerated() {
        let text = concat!(
            r#"{"session_id":"s-alias","project_hash":"hash-alias","start_time":"2026-12-20T10:00:00Z","messages":["#,
            r#"{"id":"m1","type":"gemini","model_name":"gemini-alias","provider":"vertex","tokens":{"input_tokens":10,"output_tokens":2,"cached":0,"thoughts":0,"tool":0,"total":12}},"#,
            r#"{"id":"m2","type":"gemini","timestamp":"2026-12-20T10:00:05Z","model_name":"gemini-alias","tokens":{"input":5}},"#,
            r#"{"id":"m3","type":"user","content":"ignored canary"},"#,
            r#"{"id":"m4","type":"gemini","model":"model-only"}"#,
            r#"]}"#
        );
        let outcome = parse_text(text);
        assert_eq!(outcome.events.len(), 2);
        assert_eq!(outcome.skipped, 2);
        assert_eq!(outcome.malformed, 0);

        // m1 has an explicit provider alias; provider is separate from model.
        let first = usage_of(&outcome.events[0]);
        assert_eq!(first.session_id.as_deref(), Some("s-alias"));
        assert_eq!(first.project_id.as_deref(), Some("hash-alias"));
        assert_eq!(first.model_provider.as_deref(), Some("vertex"));
        assert_eq!(first.provider_id.as_deref(), Some("vertex"));
        assert_eq!(first.model_identifier.as_deref(), Some("gemini-alias"));
        assert_eq!(first.input_tokens, Some(10));
        assert_eq!(first.output_tokens, Some(2));
        assert_eq!(first.reasoning_tokens, Some(0));
        assert_eq!(first.cache_read_tokens, Some(0));
        assert_eq!(first.cache_write_tokens, None);
        // Explicit 0 stays 0, not None.
        assert_eq!(first.completeness, Completeness::Complete);
        // First message with no timestamp falls back to startTime.
        assert_eq!(first.occurred_at, "2026-12-20T10:00:00Z");

        // m2 has only `input` — all other tokens null, partial completeness.
        let second = usage_of(&outcome.events[1]);
        assert_eq!(second.input_tokens, Some(5));
        assert_eq!(second.output_tokens, None);
        assert_eq!(second.reasoning_tokens, None);
        assert_eq!(second.cache_read_tokens, None);
        assert_eq!(second.cache_write_tokens, None);
        assert_eq!(second.actual_cost_nanos, None);
        assert_eq!(second.currency, None);
        assert_eq!(second.completeness, Completeness::Partial);
    }

    #[test]
    fn timestamps_fallback_and_missing_timestamp_handling() {
        let text = concat!(
            r#"{"sessionId":"s-ts","startTime":"2026-12-20T10:00:00.000Z","messages":["#,
            r#"{"id":"m1","type":"gemini","model":"gemini-x","tokens":{"input":1,"output":1,"cached":0,"thoughts":0,"tool":0,"total":2}},"#,
            r#"{"id":"m2","type":"gemini","model":"gemini-x","timestamp":1797760860000,"tokens":{"input":2,"output":1,"cached":0,"thoughts":0,"tool":0,"total":3}},"#,
            r#"{"id":"m3","type":"gemini","model":"gemini-x","tokens":{"input":3,"output":1,"cached":0,"thoughts":0,"tool":0,"total":4}}"#,
            r#"]}"#
        );
        let outcome = parse_text(text);
        // m1 uses startTime, m2 uses epoch ms; m3 has no timestamp (not first)
        // and is skipped as malformed.
        assert_eq!(outcome.events.len(), 2);
        assert_eq!(outcome.malformed, 1);
        assert_eq!(
            usage_of(&outcome.events[0]).occurred_at,
            "2026-12-20T10:00:00.000Z"
        );
        assert_eq!(
            usage_of(&outcome.events[1]).occurred_at,
            "2026-12-20T10:01:00.000Z"
        );
        assert!(outcome
            .diagnostics
            .iter()
            .any(|d| d.message.contains("missing valid timestamp")));
    }

    #[test]
    fn interrupted_and_partial_status_handling() {
        let text = concat!(
            r#"{"sessionId":"s-status","messages":["#,
            r#"{"id":"i1","type":"gemini","timestamp":"2026-12-20T10:00:00Z","interrupted":true,"tokens":{"input":1,"output":1,"cached":0,"thoughts":0,"tool":0,"total":2}},"#,
            r#"{"id":"i2","type":"gemini","timestamp":"2026-12-20T10:00:01Z","status":"aborted","tokens":{"input":1,"output":1,"cached":0,"thoughts":0,"tool":0,"total":2}},"#,
            r#"{"id":"i3","type":"gemini","timestamp":"2026-12-20T10:00:02Z","finishReason":"error","tokens":{"input":1,"output":1,"cached":0,"thoughts":0,"tool":0,"total":2}},"#,
            r#"{"id":"i4","type":"gemini","timestamp":"2026-12-20T10:00:03Z","tokens":{"input":1,"output":1,"cached":0,"thoughts":0,"tool":0,"total":2}}"#,
            r#"]}"#
        );
        let outcome = parse_text(text);
        assert_eq!(outcome.events.len(), 4);
        assert_eq!(outcome.malformed, 0);
        let kinds: Vec<Completeness> = outcome
            .events
            .iter()
            .map(|e| usage_of(e).completeness)
            .collect();
        assert_eq!(
            kinds,
            vec![
                Completeness::Interrupted,
                Completeness::Interrupted,
                Completeness::Partial,
                Completeness::Complete
            ]
        );
    }

    #[test]
    fn malformed_json_and_missing_session_id_are_tolerated() {
        let truncated = concat!(
            r#"{"sessionId":"s-bad","messages":[{"id":"m1","type":"gemini","tokens":{"input":1}}"#,
            "\n",
            r#""content":"UMR_PROMPT_CANARY_SYNTHETIC_0009""#
        );
        let outcome = parse_text(truncated);
        assert!(outcome.events.is_empty());
        assert_eq!(outcome.malformed, 1);
        assert!(outcome
            .diagnostics
            .iter()
            .any(|d| d.message.contains("invalid or truncated")));
        assert!(!serde_json::to_string(&outcome.diagnostics)
            .unwrap()
            .contains("UMR_PROMPT_CANARY"));

        let non_object = parse_text("[1,2,3]");
        assert!(non_object.events.is_empty());
        assert_eq!(non_object.malformed, 1);

        let missing_messages = parse_text(r#"{"sessionId":"s-empty"}"#);
        assert!(missing_messages.events.is_empty());
        assert_eq!(missing_messages.malformed, 1);

        let bad_tokens = parse_text(
            r#"{"sessionId":"s-bt","messages":[{"id":"m1","type":"gemini","timestamp":"2026-12-20T10:00:00Z","tokens":"nope"}]}"#,
        );
        assert!(bad_tokens.events.is_empty());
        assert_eq!(bad_tokens.malformed, 1);

        // Missing sessionId without a source name → file/session skipped.
        let missing_session = parse_text(
            r#"{"messages":[{"id":"m1","type":"gemini","timestamp":"2026-12-20T10:00:00Z","tokens":{"input":1}}]}"#,
        );
        assert!(missing_session.events.is_empty());
        assert_eq!(missing_session.malformed, 1);

        // Missing sessionId with a source file name → file-stem fallback.
        let adapter = GeminiUsageAdapter;
        let parsed = adapter
            .parse_session_log(&SessionLogInput::with_name(
                "session-2026-12-20-abcd.json",
                r#"{"messages":[{"id":"m1","type":"gemini","timestamp":"2026-12-20T10:00:00Z","tokens":{"input":1}}]}"#,
            ))
            .unwrap();
        assert_eq!(parsed.events.len(), 1);
        let fallback = parsed.events[0].usage.as_ref().unwrap();
        assert_eq!(
            fallback.session_id.as_deref(),
            Some("session-2026-12-20-abcd")
        );
        assert_eq!(
            fallback.idempotency_key.as_deref(),
            Some("gemini-cli:session-2026-12-20-abcd:m1")
        );
        assert_eq!(fallback.completeness, Completeness::Partial);
    }

    #[test]
    fn reimport_is_idempotent_and_prepares_for_ingest() {
        let text = fixture_text("gemini_cli_session.json");
        let first = parse_text(&text);
        let second = parse_text(&text);
        assert_eq!(first, second, "re-parse must be identical");

        let mut keys = std::collections::BTreeSet::new();
        for event in &first.events {
            let key = event
                .idempotency_key
                .clone()
                .expect("explicit idempotency key");
            assert!(key.len() <= 512);
            assert!(keys.insert(key.clone()), "duplicate key {key}");
            let prepared = prepare_integration_event(event.clone()).expect("prepares for ingest");
            assert_eq!(prepared.idempotency_key(), key);
        }

        // Missing message id falls back to the 1-based gemini ordinal.
        let no_id = parse_text(
            r#"{"sessionId":"s-noid","messages":[{"type":"gemini","timestamp":"2026-12-20T10:40:00Z","tokens":{"input":1}}]}"#,
        );
        assert_eq!(no_id.events.len(), 1);
        let event = usage_of(&no_id.events[0]);
        assert_eq!(
            event.idempotency_key.as_deref(),
            Some("gemini-cli:s-noid:1")
        );
    }

    #[test]
    fn prompt_and_content_canaries_never_appear() {
        let outcome = parse_text(&fixture_text("gemini_cli_session.json"));
        let serialized = serde_json::to_string(&outcome.events).unwrap();
        let diagnostics = serde_json::to_string(&outcome.diagnostics).unwrap();
        for canary in [
            "UMR_PROMPT_CANARY_SYNTHETIC",
            "Synthetic Gemini answer",
            "Synthetic prompt",
        ] {
            assert!(
                !serialized.contains(canary),
                "canary {canary} leaked into events"
            );
            assert!(
                !diagnostics.contains(canary),
                "canary {canary} leaked into diagnostics"
            );
        }
        assert!(!serialized.contains("\"content\""));
        assert!(!serialized.contains("\"thoughts\":\""));
    }

    #[test]
    fn detect_absent_and_antigravity_only_homes_are_no_data() {
        // Empty home.
        let empty = TempHome::new("gemini-absent");
        let detection = detect_in(empty.path());
        assert_eq!(detection.status, DetectionStatus::NoData);
        assert_eq!(detection.adapter_id, ADAPTER_ID);
        assert!(detection.source_path.is_none());
        assert!(detection.detail.is_some());
        let batch = import_in(empty.path()).unwrap();
        assert!(batch.events.is_empty());
        assert!(!batch.diagnostics.is_empty());

        // Antigravity-only ~/.gemini data must not be misread as Gemini CLI logs.
        let anti = TempHome::new("gemini-antigravity");
        anti.create_file(".gemini/antigravity-cli/state.json", "{}");
        anti.create_file(".gemini/config/settings.json", "{}");
        anti.create_file(".gemini/conversation_summaries.db", "not-a-sqlite-db");
        let detection = detect_in(anti.path());
        assert_eq!(detection.status, DetectionStatus::NoData);
        assert_eq!(detection.adapter_id, ADAPTER_ID);
        assert!(detection.source_path.is_none());
        let detail = detection.detail.unwrap_or_default();
        assert!(
            detail.contains("no Gemini CLI chat sessions") && detail.contains("Antigravity"),
            "detail: {detail}"
        );
        let batch = import_in(anti.path()).unwrap();
        assert!(batch.events.is_empty());
        assert!(batch
            .diagnostics
            .iter()
            .any(|d| d.message.contains("Antigravity")));

        // Only an unrelated json under ~/.gemini/tmp/<hash>/chats is not enough.
        let no_session = TempHome::new("gemini-nosession");
        no_session.create_file(".gemini/tmp/hash1/chats/other.json", "{}");
        let detection = detect_in(no_session.path());
        assert_eq!(detection.status, DetectionStatus::NoData);
        assert!(import_in(no_session.path()).unwrap().events.is_empty());
    }

    #[test]
    fn temp_home_import_projects_mapping_multiproject_and_concurrent() {
        let home = TempHome::new("gemini-home");
        let main = fixture_text("gemini_cli_session.json");
        home.create_file(
            ".gemini/tmp/a1b2c3d4e5f60718/chats/session-2026-12-20T09-20-gemini-synth-session-0001.json",
            &main,
        );
        // projects.json maps project hash → cwd (wrapper fills cwd).
        home.create_file(
            ".gemini/projects.json",
            r#"{"projects":{"a1b2c3d4e5f60718":"/mapped/demo-project","deadbeef00000000":"/work/other"}}"#,
        );
        let other = concat!(
            r#"{"sessionId":"gemini-other-session","projectHash":"deadbeef00000000","startTime":"2026-12-20T11:00:00Z","messages":["#,
            r#"{"id":"o1","type":"gemini","timestamp":"2026-12-20T11:00:01Z","model":"gemini-example-pro","tokens":{"input":7,"output":3,"cached":0,"thoughts":0,"tool":1,"total":11}}"#,
            r#"]}"#
        );
        home.create_file(
            ".gemini/tmp/deadbeef00000000/chats/session-other.json",
            other,
        );

        let detection = detect_in(home.path());
        assert_eq!(detection.status, DetectionStatus::Available);
        assert!(detection.source_path.is_some());

        let batch = import_in(home.path()).unwrap();
        assert_eq!(batch.events.len(), 3);
        let mut by_session: BTreeMap<String, Vec<&UsageEvent>> = BTreeMap::new();
        for event in &batch.events {
            let usage = usage_of(event);
            by_session
                .entry(usage.session_id.clone().unwrap_or_default())
                .or_default()
                .push(usage);
        }
        assert_eq!(by_session.len(), 2);
        let main_events = &by_session["gemini-synth-session-0001"];
        assert_eq!(main_events.len(), 2);
        assert!(main_events.iter().all(|u| {
            u.project_id.as_deref() == Some("a1b2c3d4e5f60718")
                && u.cwd.as_deref() == Some("/mapped/demo-project")
                && u.parent_session_id.is_none()
        }));
        let other_events = &by_session["gemini-other-session"];
        assert_eq!(other_events.len(), 1);
        assert_eq!(
            other_events[0].project_id.as_deref(),
            Some("deadbeef00000000")
        );
        assert_eq!(other_events[0].cwd.as_deref(), Some("/work/other"));
        assert_eq!(other_events[0].input_tokens, Some(7));
        assert_eq!(other_events[0].output_tokens, Some(3));
        assert_eq!(other_events[0].parent_session_id, None);

        // Import from a direct file path and a directory path.
        let file_path = home
            .path()
            .join(".gemini/tmp/a1b2c3d4e5f60718/chats/session-2026-12-20T09-20-gemini-synth-session-0001.json");
        let direct = import_from_path(&file_path).unwrap();
        assert_eq!(direct.events.len(), 2);
        let from_dir = import_from_path(&home.path().join(".gemini/tmp")).unwrap();
        assert_eq!(from_dir.events.len(), 3);
        // projects.json passed directly to a directory importer is never parsed.
        let gemini_dir = import_from_path(&home.path().join(".gemini")).unwrap();
        assert_eq!(gemini_dir.events.len(), 3);

        // Concurrent imports of two separate sessions do not cross-attribute.
        let p1 = file_path.clone();
        let p2 = home
            .path()
            .join(".gemini/tmp/deadbeef00000000/chats/session-other.json");
        let h1 = std::thread::spawn(move || import_from_path(&p1).unwrap());
        let h2 = std::thread::spawn(move || import_from_path(&p2).unwrap());
        let b1 = h1.join().unwrap();
        let b2 = h2.join().unwrap();
        assert_eq!(b1.events.len(), 2);
        assert_eq!(b2.events.len(), 1);
        assert!(b1
            .events
            .iter()
            .all(|e| usage_of(e).session_id.as_deref() == Some("gemini-synth-session-0001")));
        assert_eq!(
            usage_of(&b2.events[0]).session_id.as_deref(),
            Some("gemini-other-session")
        );

        // since / limit contract through AgentUsageAdapter::import.
        let adapter = GeminiUsageAdapter;
        let limited = adapter
            .import(&ImportContext {
                home: home.path().to_path_buf(),
                since: Some("2026-12-20T10:00:00Z".to_string()),
                dry_run: true,
                limit: Some(1),
            })
            .unwrap();
        assert_eq!(limited.events.len(), 1);
    }

    #[test]
    fn capabilities_and_contract_declarations() {
        let caps = capabilities();
        assert!(caps.validate().is_ok());
        for required in RequiredCapability::ALL {
            assert!(
                caps.required.contains_key(&required),
                "missing {}",
                required.as_str()
            );
        }
        use CapabilityState::{NotSupported, PartiallySupported, Supported, Unknown};
        assert_eq!(
            caps.state(RequiredCapability::AgentIdentification),
            Supported
        );
        assert_eq!(caps.state(RequiredCapability::AgentVersion), Unknown);
        assert_eq!(
            caps.state(RequiredCapability::ProjectIdentification),
            PartiallySupported
        );
        assert_eq!(
            caps.state(RequiredCapability::SessionIdentification),
            Supported
        );
        assert_eq!(
            caps.state(RequiredCapability::ParentSessionIdentification),
            NotSupported
        );
        assert_eq!(
            caps.state(RequiredCapability::ModelIdentification),
            Supported
        );
        assert_eq!(
            caps.state(RequiredCapability::ProviderIdentification),
            Unknown
        );
        assert_eq!(
            caps.state(RequiredCapability::RequestLifecycle),
            PartiallySupported
        );
        assert_eq!(caps.state(RequiredCapability::TokenUsage), Supported);
        assert_eq!(
            caps.state(RequiredCapability::CostMetadata),
            PartiallySupported
        );
        assert_eq!(
            caps.state(RequiredCapability::ToolExecutionEvents),
            PartiallySupported
        );
        assert_eq!(
            caps.state(RequiredCapability::SubagentRelationships),
            Unknown
        );
        assert_eq!(caps.state(RequiredCapability::TaskOutcome), Unknown);
        assert_eq!(caps.tokens_input, Supported);
        assert_eq!(caps.tokens_output, Supported);
        assert_eq!(caps.tokens_reasoning, Supported);
        assert_eq!(caps.cache_read, Supported);
        assert_eq!(caps.cache_write, NotSupported);
        assert_eq!(caps.cost_actual, NotSupported);
        assert_eq!(caps.cost_estimated, PartiallySupported);
        assert_eq!(caps.currency, PartiallySupported);
        assert_eq!(caps.allowance_consumption, Unknown);
        assert_eq!(caps.ttft, NotSupported);
        assert_eq!(caps.task_id, NotSupported);
        assert!(caps.historical_import);
        assert!(!caps.live_events);

        let compat = compatibility();
        assert!(compat.validate().is_ok());
        assert_eq!(compat.agent_id, "gemini-cli");
        assert_eq!(compat.vendor.as_deref(), Some("Google"));
        assert!(compat
            .supported_versions
            .iter()
            .any(|v| v == "gemini-cli-session-json"));
        assert!(compat
            .integration_methods
            .contains(&IntegrationMethod::StructuredSessionLog));
        assert_eq!(compat.integration_status, IntegrationStatus::Experimental);
        assert!(!compat.docs_links.is_empty());
        assert!(compat.last_verified.is_some());

        let adapter = GeminiUsageAdapter;
        assert_eq!(adapter_id(), "gemini-cli");
        assert_eq!(IntegrationAdapter::adapter_id(&adapter), "gemini-cli");
        assert_eq!(
            IntegrationAdapter::display_name(&adapter),
            "Google Gemini CLI"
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
            &["gemini-cli-session-json"]
        );
        assert!(IntegrationAdapter::integration_methods(&adapter)
            .contains(&IntegrationMethod::StructuredSessionLog));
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
    fn provider_cost_is_null_by_default_and_optional_cost_is_provider_reported() {
        // Fixture has no cost → actual/estimate/currency all null.
        let outcome = parse_text(&fixture_text("gemini_cli_session.json"));
        let event = usage_of(&outcome.events[0]);
        assert_eq!(event.actual_cost_nanos, None);
        assert_eq!(event.estimated_cost_nanos, None);
        assert_eq!(event.currency, None);

        // Optional source provider cost (if present in a future/drifted log).
        let text = r#"{"sessionId":"s-cost","messages":[{"id":"c1","type":"gemini","timestamp":"2026-12-20T10:00:00Z","tokens":{"input":1,"output":1,"cached":0,"thoughts":0,"tool":0,"total":2},"total_cost_usd":0.00125,"currency":"usd"}]}"#;
        let outcome = parse_text(text);
        let event = usage_of(&outcome.events[0]);
        assert_eq!(event.actual_cost_nanos, Some(1_250_000));
        assert_eq!(event.currency.as_deref(), Some("USD"));
        assert_eq!(
            event.cost_provenance,
            CostProvenance::ProviderReportedActual
        );
        assert_eq!(event.cost_confidence, CostConfidence::High);
        assert_eq!(event.billing_source, BillingSource::Unknown);
    }

    #[test]
    fn arbitrary_json_shape_never_panics() {
        let cases: [&str; 6] = [
            "",
            "   ",
            "null",
            "\"string\"",
            "{\"messages\":\"not-array\"}",
            "{\"sessionId\":\"s\",\"messages\":[null,1,\"x\",{}]}",
        ];
        for case in cases {
            let outcome = parse_text(case);
            assert!(outcome.events.is_empty(), "case {case:?}");
        }
    }
}
