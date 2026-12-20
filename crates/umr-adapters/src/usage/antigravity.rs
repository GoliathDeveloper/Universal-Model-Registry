//! Google Antigravity hooks usage adapter (research status, USAGE-5.6).
//!
//! Implements doc 19 §7 / §1 conventions for the `antigravity` adapter while
//! staying honest about unverified hook payload fields:
//!
//! * [`ADAPTER_ID`] / [`adapter_id`] — stable id `antigravity`.
//! * [`AntigravityUsageAdapter`] implements `IntegrationAdapter` +
//!   `AgentUsageAdapter` + `SessionLogImporter`.
//! * [`parse_text`] — pure parser over JSONL lifecycle hook envelopes, no
//!   fs/env. Only the documented hook event names (`SessionStart`,
//!   `PreToolUse`, `PostToolUse`, `PreInvocation`, `PostInvocation`, `Stop`,
//!   plus `SessionError` envelope alias) are mapped to `IntegrationEvent`s.
//!   **No `UsageEvent` is ever emitted**: model/token/cost hook fields are
//!   unverified and quotas are UI-only (doc 19 §7).
//! * [`detect_in`] — checks only the contract-named config paths
//!   (`~/.gemini/config/hooks.json`, `~/.gemini/antigravity/`,
//!   `~/.gemini/antigravity-cli/`). Never reads `conversation_summaries.db` or
//!   brain transcripts.
//! * [`import_from_path`] / [`import_in`] — thin fs wrappers. Explicit hook
//!   sink paths are imported through `import_from_path`; `import_in` is
//!   home-scoped and returns zero events with an explicit "hook spool required"
//!   diagnostic (brain transcript parsing is disabled by default).
//!
//! Capability declarations intentionally stay all-`Unknown` with compatibility
//! status `Researching` until hook stdin payloads are captured across surfaces;
//! fine-grained flags are off (`historical_import = false`,
//! `live_events = false`).
//!
//! Payload privacy: only the doc 19 §7 structural allow-list keys are read and
//! serialized (`surface` restricted to `app|cli|ide`, `workspace`/`project_path`,
//! `conversation_id`/`session_id`, `tool_name`, `invocation_phase`,
//! `timestamp`, plus `hook_event`). Prompt/tool-output/transcript content and
//! arbitrary unknown fields are never copied.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};
use umr_usage::adapter::{
    AdapterDetection, AgentUsageAdapter, ImportBatch, ImportContext, IntegrationAdapter,
    ParseDiagnostic, ParsedEvents, SessionLogImporter, SessionLogInput,
};
use umr_usage::capability::{
    AdapterCapabilities, CapabilityState, IntegrationMethod, IntegrationStatus, RequiredCapability,
};
use umr_usage::compat::CompatibilityRecord;
use umr_usage::event::{parse_rfc3339_utc_epoch_secs, IntegrationEvent, IntegrationEventKind};
use umr_usage::health::AdapterHealth;
use umr_usage::UsageError;

use super::{
    base_compatibility_record, non_empty_string, normalize_timestamp, placeholder_capabilities,
    ParseOutcome, SHARED_SCHEMA_VERSION,
};

/// Stable adapter id.
pub const ADAPTER_ID: &str = "antigravity";
/// Human-readable display name.
pub const DISPLAY_NAME: &str = "Google Antigravity";
/// Supported source format tags (unverified hook payload shape).
pub const SOURCE_FORMATS: &[&str] = &["antigravity-hooks-v1"];

/// Google Antigravity hooks usage adapter (research status).
#[derive(Debug, Default, Clone, Copy)]
pub struct AntigravityUsageAdapter;

/// Stable adapter id (free-function form used by all usage modules).
pub fn adapter_id() -> &'static str {
    ADAPTER_ID
}

/// Pure parser over Antigravity hook lifecycle envelopes (JSONL).
///
/// Never emits `UsageEvent` rows (model/token/cost fields are unverified) and
/// never panics on malformed input. Invalid JSON, non-object JSON and
/// recognized hook events without a usable RFC3339 UTC timestamp are counted
/// as `malformed` with line-number-only diagnostics; unrecognized/unknown
/// objects are counted as `skipped`.
pub fn parse_text(text: &str) -> ParseOutcome {
    let mut events: Vec<IntegrationEvent> = Vec::new();
    let mut skipped = 0usize;
    let mut malformed = 0usize;
    let mut diagnostics: Vec<ParseDiagnostic> = Vec::new();

    for (idx, raw) in text.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let value: Value = match serde_json::from_str(trimmed) {
            Ok(value) => value,
            Err(_) => {
                // Never echo the raw line: it may contain prompt/canary text.
                malformed += 1;
                diagnostics.push(diag(line_no, "invalid JSON line skipped"));
                continue;
            }
        };
        if !value.is_object() {
            malformed += 1;
            diagnostics.push(diag(line_no, "non-object JSON line skipped"));
            continue;
        }
        let Some(raw_event) = hook_event_name(&value) else {
            skipped += 1;
            diagnostics.push(diag(line_no, "hook event field missing skipped"));
            continue;
        };
        let Some((event_kind, canonical)) = map_hook_event(&raw_event) else {
            skipped += 1;
            diagnostics.push(diag(line_no, "unknown hook event skipped"));
            continue;
        };
        let Some(occurred_at) = lookup(&value, &TIMESTAMP_KEYS).and_then(normalize_timestamp)
        else {
            malformed += 1;
            diagnostics.push(diag(line_no, "hook event missing usable timestamp"));
            continue;
        };

        let session_id = lookup(&value, &SESSION_KEYS)
            .and_then(|v| non_empty_string(Some(v)))
            .map(|s| clip_chars(&s, 256));
        let conversation_id = lookup(&value, &CONVERSATION_KEYS)
            .and_then(|v| non_empty_string(Some(v)))
            .map(|s| clip_chars(&s, 256));
        let workspace = lookup(&value, &WORKSPACE_KEYS)
            .and_then(|v| non_empty_string(Some(v)))
            .map(|s| clip_chars(&s, 1024));
        let project_path = lookup(&value, &PROJECT_PATH_KEYS)
            .and_then(|v| non_empty_string(Some(v)))
            .map(|s| clip_chars(&s, 1024));
        let surface = lookup(&value, &SURFACE_KEYS)
            .and_then(|v| non_empty_string(Some(v)))
            .and_then(|s| match s.to_ascii_lowercase().as_str() {
                "app" => Some("app".to_string()),
                "cli" => Some("cli".to_string()),
                "ide" => Some("ide".to_string()),
                _ => None,
            });
        let tool_name = lookup(&value, &TOOL_KEYS)
            .and_then(|v| non_empty_string(Some(v)))
            .map(|s| clip_chars(&s, 256));
        let invocation_phase = lookup(&value, &PHASE_KEYS)
            .and_then(|v| non_empty_string(Some(v)))
            .map(|s| clip_chars(&s, 64));

        let idempotency_key = clip_chars(
            &format!(
                "{ADAPTER_ID}:{}:{canonical}:{occurred_at}",
                session_id
                    .as_deref()
                    .or(conversation_id.as_deref())
                    .unwrap_or("unknown-session")
            ),
            512,
        );

        let mut payload = Map::new();
        payload.insert(
            "hook_event".to_string(),
            Value::String(canonical.to_string()),
        );
        if let Some(surface) = &surface {
            payload.insert("surface".to_string(), Value::String(surface.clone()));
        }
        if let Some(workspace) = &workspace {
            payload.insert("workspace".to_string(), Value::String(workspace.clone()));
        }
        if let Some(project_path) = &project_path {
            payload.insert(
                "project_path".to_string(),
                Value::String(project_path.clone()),
            );
        }
        if let Some(conversation_id) = &conversation_id {
            payload.insert(
                "conversation_id".to_string(),
                Value::String(conversation_id.clone()),
            );
        }
        if let Some(session_id) = &session_id {
            payload.insert("session_id".to_string(), Value::String(session_id.clone()));
        }
        if let Some(tool_name) = &tool_name {
            payload.insert("tool_name".to_string(), Value::String(tool_name.clone()));
        }
        if let Some(invocation_phase) = &invocation_phase {
            payload.insert(
                "invocation_phase".to_string(),
                Value::String(invocation_phase.clone()),
            );
        }
        payload.insert("timestamp".to_string(), Value::String(occurred_at.clone()));

        events.push(IntegrationEvent {
            adapter_id: ADAPTER_ID.to_string(),
            adapter_schema_version: SHARED_SCHEMA_VERSION.to_string(),
            idempotency_key: Some(idempotency_key),
            occurred_at: Some(occurred_at),
            event_kind,
            usage: None,
            payload: Some(Value::Object(payload)),
        });
    }

    ParseOutcome::new(events, skipped, malformed, diagnostics)
}

/// Research-status capability declaration: all 13 required capabilities
/// explicitly `Unknown` with fine-grained flags off. Doc 19 §7 target states
/// are promoted only after hook payloads are captured across App/CLI/IDE.
pub fn capabilities() -> AdapterCapabilities {
    placeholder_capabilities()
}

/// Research-status compatibility row per doc 19 §7 (`Researching`, methods B,
/// hooks source tag, pending payload verification).
pub fn compatibility() -> CompatibilityRecord {
    let mut record = base_compatibility_record(ADAPTER_ID);
    record.vendor = Some("Google".to_string());
    record.integration_methods = vec![IntegrationMethod::LifecycleHooks];
    record.operating_systems = vec![
        "macOS".to_string(),
        "Linux".to_string(),
        "Windows".to_string(),
    ];
    record.supported_versions = vec!["antigravity-hooks-v1".to_string()];
    record.telemetry_fields = RequiredCapability::ALL
        .iter()
        .map(|c| c.as_str().to_string())
        .collect();
    record.subagent_support = Some(CapabilityState::Unknown);
    record.provider_flexibility =
        Some("unknown (Google-first; local models/endpoints documented)".to_string());
    record.local_model_support = Some("documented not verified".to_string());
    record.integration_status = IntegrationStatus::Researching;
    record.last_verified = Some("2026-12-20".to_string());
    record.docs_links = vec![
        "https://antigravity.google/docs/hooks".to_string(),
        "https://antigravity.google/docs".to_string(),
    ];
    record.updated_at = "2026-12-20T00:00:00Z".to_string();
    record
}

/// Read-only detection over an explicit home.
///
/// Checks only the contract-named Antigravity config locations:
/// `~/.gemini/config/hooks.json`, `~/.gemini/antigravity/` and
/// `~/.gemini/antigravity-cli/`. Never reads `conversation_summaries.db` or
/// brain transcripts; absent → explicit `NoData`.
pub fn detect_in(home: &Path) -> AdapterDetection {
    let gemini = home.join(".gemini");
    let hooks_file = gemini.join("config").join("hooks.json");
    let antigravity_dir = gemini.join("antigravity");
    let antigravity_cli_dir = gemini.join("antigravity-cli");

    let found = if hooks_file.is_file() {
        Some(hooks_file)
    } else if antigravity_dir.is_dir() {
        Some(antigravity_dir)
    } else if antigravity_cli_dir.is_dir() {
        Some(antigravity_cli_dir)
    } else {
        None
    };

    match found {
        Some(path) => {
            let mut detection =
                AdapterDetection::available(ADAPTER_ID, path.to_string_lossy().into_owned());
            detection.detail =
                Some("antigravity config present; hook spool required".to_string());
            detection
        }
        None => AdapterDetection::no_data(
            ADAPTER_ID,
            "no Antigravity config under ~/.gemini (config/hooks.json, antigravity/, antigravity-cli/)",
        ),
    }
}

/// Import Antigravity hook lifecycle envelopes from an explicit file or
/// directory (recursive `.json`/`.jsonl`, deterministic sorted order).
///
/// Hook spool paths require this explicit import context; the adapter never
/// scans ambient `$HOME`, brain transcripts or `conversation_summaries.db`.
pub fn import_from_path(path: &Path) -> Result<ImportBatch, UsageError> {
    if path.is_file() {
        return import_file(path);
    }
    if path.is_dir() {
        let files = collect_hook_files(path).map_err(|err| {
            UsageError::Io(format!("cannot read {ADAPTER_ID} hook directory: {err}"))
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
            message: format!("{ADAPTER_ID} hook path not found"),
        }],
        ..ImportBatch::default()
    })
}

/// Import under an explicit home. Antigravity home config only indicates where
/// hooks would be installed ("hook spool required"); brain transcripts are
/// disabled by default, so this returns zero events with an explicit
/// diagnostic.
pub fn import_in(home: &Path) -> Result<ImportBatch, UsageError> {
    let reason = if home
        .join(".gemini")
        .join("config")
        .join("hooks.json")
        .is_file()
        || home.join(".gemini").join("antigravity").is_dir()
        || home.join(".gemini").join("antigravity-cli").is_dir()
    {
        "antigravity config present; hook spool required (brain transcripts disabled by default)"
    } else {
        "no Antigravity config under ~/.gemini (config/hooks.json, antigravity/, antigravity-cli/)"
    };
    Ok(ImportBatch {
        diagnostics: vec![ParseDiagnostic {
            line: None,
            message: reason.to_string(),
        }],
        ..ImportBatch::default()
    })
}

fn import_file(path: &Path) -> Result<ImportBatch, UsageError> {
    let text = std::fs::read_to_string(path)
        .map_err(|err| UsageError::Io(format!("cannot read {ADAPTER_ID} hook file: {err}")))?;
    let outcome = parse_text(&text);
    Ok(ImportBatch {
        events: outcome.events,
        diagnostics: outcome.diagnostics,
        skipped: outcome.skipped + outcome.malformed,
    })
}

fn collect_hook_files(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    fn recurse(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                recurse(&path, out)?;
            } else if path
                .extension()
                .and_then(|e| e.to_str())
                .map(|e| e.eq_ignore_ascii_case("json") || e.eq_ignore_ascii_case("jsonl"))
                .unwrap_or(false)
            {
                out.push(path);
            }
        }
        Ok(())
    }
    let mut files = Vec::new();
    recurse(dir, &mut files)?;
    files.sort();
    Ok(files)
}

impl IntegrationAdapter for AntigravityUsageAdapter {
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
        const METHODS: [IntegrationMethod; 1] = [IntegrationMethod::LifecycleHooks];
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

impl SessionLogImporter for AntigravityUsageAdapter {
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

impl AgentUsageAdapter for AntigravityUsageAdapter {
    fn import(&self, ctx: &ImportContext) -> Result<ImportBatch, UsageError> {
        let mut batch = import_in(&ctx.home)?;
        if let Some(since) = ctx.since.as_deref() {
            if let Some(since_secs) = parse_rfc3339_utc_epoch_secs(since) {
                batch.events.retain(|event| {
                    let at = event.occurred_at.as_deref();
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
// Parser internals
// ---------------------------------------------------------------------------

const EVENT_KEYS: [&str; 8] = [
    "hook_event",
    "hookEvent",
    "hook_event_name",
    "hookEventName",
    "event",
    "eventName",
    "event_name",
    "type",
];
const TIMESTAMP_KEYS: [&str; 4] = ["timestamp", "occurred_at", "occurredAt", "time"];
const SESSION_KEYS: [&str; 2] = ["session_id", "sessionId"];
const CONVERSATION_KEYS: [&str; 2] = ["conversation_id", "conversationId"];
const WORKSPACE_KEYS: [&str; 3] = ["workspace", "workspace_path", "workspacePath"];
const PROJECT_PATH_KEYS: [&str; 3] = ["project_path", "projectPath", "cwd"];
const SURFACE_KEYS: [&str; 1] = ["surface"];
const TOOL_KEYS: [&str; 2] = ["tool_name", "toolName"];
const PHASE_KEYS: [&str; 2] = ["invocation_phase", "invocationPhase"];
const CONTAINERS: [&str; 6] = [
    "payload",
    "data",
    "input",
    "hook_input",
    "hookInput",
    "hook",
];

fn diag(line: usize, message: &str) -> ParseDiagnostic {
    ParseDiagnostic {
        line: Some(line),
        message: message.to_string(),
    }
}

fn clip_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        s.chars().take(max).collect()
    }
}

/// Look up a JSON value in the event root or in one of the known structural
/// wrapper objects, returning the first non-null hit. Only explicit safe keys
/// are ever requested; unknown/content fields are never traversed.
fn lookup<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    for key in keys {
        if let Some(found) = value.get(*key) {
            if !found.is_null() {
                return Some(found);
            }
        }
    }
    for container in CONTAINERS {
        if let Some(obj) = value.get(container).filter(|v| v.is_object()) {
            for key in keys {
                if let Some(found) = obj.get(*key) {
                    if !found.is_null() {
                        return Some(found);
                    }
                }
            }
        }
    }
    None
}

fn hook_event_name(value: &Value) -> Option<String> {
    lookup(value, &EVENT_KEYS)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn normalize_event_name(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// Map documented Antigravity hook event names (plus canonical envelope-kind
/// aliases) to lifecycle `IntegrationEventKind`s. Never maps to inference.
fn map_hook_event(raw: &str) -> Option<(IntegrationEventKind, &'static str)> {
    match normalize_event_name(raw).as_str() {
        "sessionstart" | "sessionstarted" => {
            Some((IntegrationEventKind::SessionStarted, "SessionStart"))
        }
        "stop" | "sessionend" | "sessionfinished" => {
            Some((IntegrationEventKind::SessionFinished, "Stop"))
        }
        "pretooluse" => Some((IntegrationEventKind::ToolExecution, "PreToolUse")),
        "posttooluse" => Some((IntegrationEventKind::ToolExecution, "PostToolUse")),
        "preinvocation" | "requeststarted" => {
            Some((IntegrationEventKind::RequestStarted, "PreInvocation"))
        }
        "postinvocation" | "requestcompleted" => {
            Some((IntegrationEventKind::RequestCompleted, "PostInvocation"))
        }
        "sessionerror" | "erroroccurred" => {
            Some((IntegrationEventKind::SessionError, "SessionError"))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use umr_usage::adapter::DetectionStatus;

    use crate::usage::test_support::TempHome;

    fn synthetic_line(event: &str) -> String {
        serde_json::json!({
            "hook_event": event,
            "session_id": "sess-synthetic-1",
            "conversation_id": "conv-synthetic-1",
            "workspace": "/synthetic/workspace",
            "project_path": "/synthetic/workspace",
            "surface": "CLI",
            "tool_name": "run_synthetic_tool",
            "invocation_phase": "pre",
            "timestamp": "2026-12-20T10:00:00.000Z",
            "prompt": "UMR_PROMPT_CANARY_SYNTHETIC_ANTIGRAVITY",
            "tool_output": "UMR_PROMPT_CANARY_SYNTHETIC_ANTIGRAVITY",
            "transcript": "UMR_PROMPT_CANARY_SYNTHETIC_ANTIGRAVITY"
        })
        .to_string()
    }

    #[test]
    fn parse_empty_and_unsupported_input_is_safe() {
        let empty = parse_text("");
        assert!(empty.events.is_empty());
        assert_eq!(empty.skipped, 0);
        assert_eq!(empty.malformed, 0);

        let unsupported = parse_text("{\"type\":\"session\"}");
        assert!(unsupported.events.is_empty());
        assert_eq!(unsupported.skipped, 1);
        assert_eq!(unsupported.malformed, 0);

        let malformed = parse_text("not json\n[1,2,3]\n{\"hook_event\":\"SessionStart\"}");
        assert!(malformed.events.is_empty());
        assert_eq!(malformed.malformed, 3);
        let joined = format!("{:?}", malformed.diagnostics);
        assert!(!joined.contains("not json"));
    }

    #[test]
    fn parse_maps_lifecycle_envelopes_without_usage_or_content() {
        let outcome = parse_text(&synthetic_line("PreInvocation"));
        assert_eq!(outcome.events.len(), 1);
        assert_eq!(outcome.malformed, 0);
        let event = &outcome.events[0];
        assert_eq!(event.adapter_id, ADAPTER_ID);
        assert_eq!(event.adapter_schema_version, SHARED_SCHEMA_VERSION);
        assert_eq!(event.event_kind, IntegrationEventKind::RequestStarted);
        assert!(event.usage.is_none());
        assert!(event.validate().is_ok());
        assert_eq!(
            event.idempotency_key.as_deref(),
            Some("antigravity:sess-synthetic-1:PreInvocation:2026-12-20T10:00:00.000Z")
        );
        let payload = event.payload.as_ref().unwrap();
        assert_eq!(payload["hook_event"], "PreInvocation");
        assert_eq!(payload["surface"], "cli");
        assert_eq!(payload["workspace"], "/synthetic/workspace");
        assert_eq!(payload["project_path"], "/synthetic/workspace");
        assert_eq!(payload["conversation_id"], "conv-synthetic-1");
        assert_eq!(payload["session_id"], "sess-synthetic-1");
        assert_eq!(payload["tool_name"], "run_synthetic_tool");
        assert_eq!(payload["invocation_phase"], "pre");
        let serialized = serde_json::to_string(event).unwrap();
        assert!(!serialized.contains("UMR_PROMPT_CANARY_SYNTHETIC_ANTIGRAVITY"));
        assert!(!serialized.contains("prompt"));
        assert!(!serialized.contains("tool_output"));
        assert!(!serialized.contains("transcript"));
    }

    #[test]
    fn parse_maps_all_documented_antigravity_lifecycle_events() {
        let cases = [
            ("SessionStart", IntegrationEventKind::SessionStarted),
            ("PreToolUse", IntegrationEventKind::ToolExecution),
            ("PostToolUse", IntegrationEventKind::ToolExecution),
            ("PreInvocation", IntegrationEventKind::RequestStarted),
            ("PostInvocation", IntegrationEventKind::RequestCompleted),
            ("Stop", IntegrationEventKind::SessionFinished),
        ];
        for (name, expected) in cases {
            let outcome = parse_text(&synthetic_line(name));
            assert_eq!(outcome.events.len(), 1, "{name}");
            assert_eq!(outcome.events[0].event_kind, expected, "{name}");
            assert!(outcome.events[0].usage.is_none(), "{name}");
        }
    }

    #[test]
    fn invalid_surface_is_dropped_and_still_emits_lifecycle_event() {
        let line = serde_json::json!({
            "hook_event": "Stop",
            "surface": "desktop-unknown",
            "timestamp": "2026-12-20T10:00:00Z"
        })
        .to_string();
        let outcome = parse_text(&line);
        assert_eq!(outcome.events.len(), 1);
        let payload = outcome.events[0].payload.as_ref().unwrap();
        assert!(payload.get("surface").is_none());
        assert_eq!(
            outcome.events[0].event_kind,
            IntegrationEventKind::SessionFinished
        );
    }

    #[test]
    fn missing_timestamp_is_malformed_without_events() {
        let line = serde_json::json!({
            "hook_event": "PreToolUse",
            "session_id": "sess-synthetic-1",
            "prompt": "CANARY"
        })
        .to_string();
        let outcome = parse_text(&line);
        assert!(outcome.events.is_empty());
        assert_eq!(outcome.malformed, 1);
        assert!(!format!("{:?}", outcome.diagnostics).contains("CANARY"));
    }

    #[test]
    fn detect_in_absent_home_is_no_data_and_contract_paths_are_available() {
        let home = TempHome::new("antigravity-detect");
        let absent = detect_in(home.path());
        assert_eq!(absent.status, DetectionStatus::NoData);

        // Empty ~/.gemini without Antigravity paths must not be claimed.
        std::fs::create_dir_all(home.path().join(".gemini")).unwrap();
        assert_eq!(detect_in(home.path()).status, DetectionStatus::NoData);

        let hooks = home.create_file(".gemini/config/hooks.json", "{\"version\":1}");
        assert!(hooks.is_file());
        let present = detect_in(home.path());
        assert_eq!(present.status, DetectionStatus::Available);
        assert!(present
            .source_path
            .as_deref()
            .unwrap_or_default()
            .contains("hooks.json"));

        let home_dir = TempHome::new("antigravity-detect-dir");
        std::fs::create_dir_all(home_dir.path().join(".gemini/antigravity")).unwrap();
        assert_eq!(
            detect_in(home_dir.path()).status,
            DetectionStatus::Available
        );

        let home_cli = TempHome::new("antigravity-detect-cli");
        std::fs::create_dir_all(home_cli.path().join(".gemini/antigravity-cli")).unwrap();
        assert_eq!(
            detect_in(home_cli.path()).status,
            DetectionStatus::Available
        );
    }

    #[test]
    fn capabilities_and_compatibility_are_honest_research_status() {
        let caps = capabilities();
        assert!(caps.validate().is_ok());
        for required in RequiredCapability::ALL {
            assert_eq!(caps.state(required), CapabilityState::Unknown);
        }
        assert!(!caps.historical_import);
        assert!(!caps.live_events);

        let compat = compatibility();
        assert!(compat.validate().is_ok());
        assert_eq!(compat.agent_id, ADAPTER_ID);
        assert_eq!(compat.integration_status, IntegrationStatus::Researching);
        assert_eq!(
            compat.integration_methods,
            vec![IntegrationMethod::LifecycleHooks]
        );
        assert_eq!(compat.supported_versions, vec!["antigravity-hooks-v1"]);
        assert!(compat.docs_links.iter().any(|u| u.contains("hooks")));

        let adapter = AntigravityUsageAdapter;
        assert_eq!(adapter.adapter_id(), ADAPTER_ID);
        assert_eq!(
            IntegrationAdapter::schema_version(&adapter),
            SHARED_SCHEMA_VERSION
        );
        assert_eq!(adapter.supported_formats(), SOURCE_FORMATS);
    }

    #[test]
    fn import_from_path_parses_hook_sink_and_import_in_is_no_events() {
        let home = TempHome::new("antigravity-import");
        let line = synthetic_line("PostToolUse");
        let path = home.create_file("hooks/events.jsonl", &format!("{}\nnot json\n", line));
        let batch = import_from_path(&path).unwrap();
        assert_eq!(batch.events.len(), 1);
        assert_eq!(batch.skipped, 1);
        assert!(batch.events[0].usage.is_none());

        let dir_batch = import_from_path(path.parent().unwrap()).unwrap();
        assert_eq!(dir_batch.events.len(), 1);

        let missing = import_from_path(&home.path().join("missing.jsonl")).unwrap();
        assert!(missing.events.is_empty());
        assert_eq!(missing.diagnostics.len(), 1);

        let in_batch = import_in(home.path()).unwrap();
        assert!(in_batch.events.is_empty());
        assert!(!in_batch.diagnostics.is_empty());

        let adapter = AntigravityUsageAdapter;
        let parsed = adapter
            .parse_session_log(&SessionLogInput::new(line))
            .unwrap();
        assert_eq!(parsed.events.len(), 1);
        assert!(parsed.events[0].usage.is_none());
    }
}
