//! GitHub Copilot CLI hooks usage adapter (research status, USAGE-5.6).
//!
//! Implements doc 19 §6 / §1 conventions for the `copilot-cli` adapter while
//! staying honest about unverified hook payload fields:
//!
//! * [`ADAPTER_ID`] / [`adapter_id`] — stable id `copilot-cli`.
//! * [`CopilotCliUsageAdapter`] implements `IntegrationAdapter` +
//!   `AgentUsageAdapter` + `SessionLogImporter`.
//! * [`parse_text`] — pure parser over JSONL lifecycle hook envelopes, no
//!   fs/env. Only the documented hook event names (`sessionStart`,
//!   `sessionEnd`, `userPromptSubmitted`, `preToolUse`, `postToolUse`,
//!   `errorOccurred`) are mapped to `IntegrationEvent`s. **No `UsageEvent` is
//!   ever emitted**: model/token/cost hook fields are unverified and local
//!   cost/allowance is GitHub-side (doc 19 §6).
//! * [`detect_in`] — checks only the contract-named `~/.copilot/session-state`
//!   path (unconfirmed). Absent → `NoData` with the repo-hooks explanation.
//! * [`import_from_path`] / [`import_in`] — thin fs wrappers. Explicit hook
//!   sink paths are imported through `import_from_path`; `import_in` is
//!   home-scoped and returns no events with a diagnostic because Copilot CLI
//!   hooks live in the repo (`.github/hooks/*.json`), not a verified home data
//!   source.
//!
//! Capability declarations intentionally stay all-`Unknown` with compatibility
//! status `Researching` until hook payload fixtures are captured; fine-grained
//! flags are off (`historical_import = false`, `live_events = false`).
//!
//! Payload privacy: only explicit structural allow-list keys are extracted
//! from hook envelopes (`hook_event`, `session_id`, repo root / `cwd`).
//! Prompt text (`userPromptSubmitted` prompt content), tool outputs,
//! credentials and arbitrary unknown fields are never read or serialized.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};
use umr_usage::adapter::{
    AdapterDetection, AgentUsageAdapter, ImportBatch, ImportContext, IntegrationAdapter,
    ParseDiagnostic, ParsedEvents, SessionLogImporter, SessionLogInput,
};
use umr_usage::capability::{
    AdapterCapabilities, IntegrationMethod, IntegrationStatus, RequiredCapability,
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
pub const ADAPTER_ID: &str = "copilot-cli";
/// Human-readable display name.
pub const DISPLAY_NAME: &str = "GitHub Copilot CLI";
/// Supported source format tags (unverified hook payload shape).
pub const SOURCE_FORMATS: &[&str] = &["copilot-cli-hooks-v1"];

/// GitHub Copilot CLI hooks usage adapter (research status).
#[derive(Debug, Default, Clone, Copy)]
pub struct CopilotCliUsageAdapter;

/// Stable adapter id (free-function form used by all usage modules).
pub fn adapter_id() -> &'static str {
    ADAPTER_ID
}

/// Pure parser over Copilot CLI hook lifecycle envelopes (JSONL).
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
                // Never echo the raw line: it may contain prompt canary text.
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
        let project_id = lookup(&value, &PROJECT_KEYS)
            .and_then(|v| non_empty_string(Some(v)))
            .map(|s| clip_chars(&s, 1024));
        let cwd = lookup(&value, &CWD_KEYS)
            .and_then(|v| non_empty_string(Some(v)))
            .map(|s| clip_chars(&s, 1024));

        let idempotency_key = clip_chars(
            &format!(
                "{ADAPTER_ID}:{}:{canonical}:{occurred_at}",
                session_id.as_deref().unwrap_or("unknown-session")
            ),
            512,
        );

        let mut payload = Map::new();
        payload.insert(
            "hook_event".to_string(),
            Value::String(canonical.to_string()),
        );
        if let Some(session_id) = &session_id {
            payload.insert("session_id".to_string(), Value::String(session_id.clone()));
        }
        if let Some(project_id) = &project_id {
            payload.insert("project_id".to_string(), Value::String(project_id.clone()));
        }
        if let Some(cwd) = &cwd {
            payload.insert("cwd".to_string(), Value::String(cwd.clone()));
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
/// explicitly `Unknown` with fine-grained flags off. Doc 19 §6 target states
/// are promoted only after hook payload fixtures are captured and verified.
pub fn capabilities() -> AdapterCapabilities {
    placeholder_capabilities()
}

/// Research-status compatibility row per doc 19 §6 (`Researching`, methods B,
/// hooks source tag, pending payload verification).
pub fn compatibility() -> CompatibilityRecord {
    let mut record = base_compatibility_record(ADAPTER_ID);
    record.vendor = Some("GitHub (Microsoft)".to_string());
    record.integration_methods = vec![IntegrationMethod::LifecycleHooks];
    record.operating_systems = vec![
        "macOS".to_string(),
        "Linux".to_string(),
        "Windows".to_string(),
    ];
    record.supported_versions = vec!["copilot-cli-hooks-v1".to_string()];
    record.telemetry_fields = RequiredCapability::ALL
        .iter()
        .map(|c| c.as_str().to_string())
        .collect();
    record.subagent_support = Some(umr_usage::capability::CapabilityState::Unknown);
    record.provider_flexibility =
        Some("unknown (GitHub-hosted; BYOK/local unverified)".to_string());
    record.local_model_support = Some("unknown".to_string());
    record.integration_status = IntegrationStatus::Researching;
    record.last_verified = Some("2026-12-20".to_string());
    record.docs_links = vec![
        "https://docs.github.com/en/copilot/how-tos/copilot-cli/use-hooks".to_string(),
        "https://docs.github.com/en/copilot/concepts/agents/copilot-cli/about-copilot-cli"
            .to_string(),
    ];
    record.updated_at = "2026-12-20T00:00:00Z".to_string();
    record
}

/// Read-only detection over an explicit home.
///
/// Copilot CLI hooks live in the repository (`.github/hooks/*.json`), not a
/// verified user-global directory. The contract-named unconfirmed
/// `~/.copilot/session-state` path is the only home path inspected; absence
/// returns explicit `NoData` with the repo-hooks reason.
pub fn detect_in(home: &Path) -> AdapterDetection {
    let session_state = home.join(".copilot").join("session-state");
    if session_state.is_dir() {
        let mut detection =
            AdapterDetection::available(ADAPTER_ID, session_state.to_string_lossy().into_owned());
        detection.detail = Some(
            "~/.copilot/session-state present (unconfirmed); explicit hook sink import required"
                .to_string(),
        );
        detection
    } else {
        AdapterDetection::no_data(
            ADAPTER_ID,
            "copilot-cli uses repo .github/hooks; no home data source yet",
        )
    }
}

/// Import Copilot CLI hook lifecycle envelopes from an explicit file or
/// directory (recursive `.json`/`.jsonl`, deterministic sorted order).
///
/// Repo hook sink paths require this explicit import context; the adapter
/// never scans the ambient `$HOME` or arbitrary directories.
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

/// Import under an explicit home. Copilot CLI hook sinks are repo-scoped and
/// the home `~/.copilot/session-state` format is unconfirmed, so this returns
/// zero events with an explicit diagnostic instead of guessing.
pub fn import_in(home: &Path) -> Result<ImportBatch, UsageError> {
    let reason = if home.join(".copilot").join("session-state").is_dir() {
        "copilot-cli ~/.copilot/session-state format unconfirmed; import repo .github/hooks via an explicit path"
    } else {
        "copilot-cli uses repo .github/hooks; no home data source yet"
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

impl IntegrationAdapter for CopilotCliUsageAdapter {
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

impl SessionLogImporter for CopilotCliUsageAdapter {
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

impl AgentUsageAdapter for CopilotCliUsageAdapter {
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
const SESSION_KEYS: [&str; 4] = [
    "session_id",
    "sessionId",
    "conversation_id",
    "conversationId",
];
const PROJECT_KEYS: [&str; 5] = [
    "repo_root",
    "repoRoot",
    "project_path",
    "projectPath",
    "cwd",
];
const CWD_KEYS: [&str; 1] = ["cwd"];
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

/// Map documented Copilot CLI hook event names (plus canonical envelope-kind
/// aliases) to lifecycle `IntegrationEventKind`s. Never maps to inference.
fn map_hook_event(raw: &str) -> Option<(IntegrationEventKind, &'static str)> {
    match normalize_event_name(raw).as_str() {
        "sessionstart" | "sessionstarted" => {
            Some((IntegrationEventKind::SessionStarted, "sessionStart"))
        }
        "sessionend" | "sessionfinished" => {
            Some((IntegrationEventKind::SessionFinished, "sessionEnd"))
        }
        "userpromptsubmitted" | "requeststarted" => {
            Some((IntegrationEventKind::RequestStarted, "userPromptSubmitted"))
        }
        "pretooluse" => Some((IntegrationEventKind::ToolExecution, "preToolUse")),
        "posttooluse" => Some((IntegrationEventKind::ToolExecution, "postToolUse")),
        "toolexecution" => Some((IntegrationEventKind::ToolExecution, "toolExecution")),
        "erroroccurred" | "sessionerror" => {
            Some((IntegrationEventKind::SessionError, "errorOccurred"))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use umr_usage::adapter::DetectionStatus;
    use umr_usage::capability::CapabilityState;

    use crate::usage::test_support::TempHome;

    fn synthetic_line() -> String {
        serde_json::json!({
            "hook_event": "userPromptSubmitted",
            "session_id": "sess-synthetic-1",
            "repo_root": "/synthetic/repo",
            "cwd": "/synthetic/repo",
            "timestamp": "2026-12-20T10:00:00.000Z",
            "prompt": "UMR_PROMPT_CANARY_SYNTHETIC_COPILOT",
            "content": "UMR_PROMPT_CANARY_SYNTHETIC_COPILOT"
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

        let malformed = parse_text("not json\n[1,2,3]\n{\"hook_event\":\"sessionStart\"}");
        assert!(malformed.events.is_empty());
        assert_eq!(malformed.malformed, 3);
        let joined = format!("{:?}", malformed.diagnostics);
        assert!(!joined.contains("not json"));
    }

    #[test]
    fn parse_maps_lifecycle_envelopes_without_usage_or_prompt_text() {
        let outcome = parse_text(&synthetic_line());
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
            Some("copilot-cli:sess-synthetic-1:userPromptSubmitted:2026-12-20T10:00:00.000Z")
        );
        let payload = event.payload.as_ref().unwrap();
        assert_eq!(payload["hook_event"], "userPromptSubmitted");
        assert_eq!(payload["session_id"], "sess-synthetic-1");
        assert_eq!(payload["project_id"], "/synthetic/repo");
        let serialized = serde_json::to_string(event).unwrap();
        assert!(!serialized.contains("UMR_PROMPT_CANARY_SYNTHETIC_COPILOT"));
        assert!(!serialized.contains("prompt"));
        assert!(!serialized.contains("content"));
    }

    #[test]
    fn parse_maps_all_documented_copilot_lifecycle_events() {
        let cases = [
            ("sessionStart", IntegrationEventKind::SessionStarted),
            ("sessionEnd", IntegrationEventKind::SessionFinished),
            ("preToolUse", IntegrationEventKind::ToolExecution),
            ("postToolUse", IntegrationEventKind::ToolExecution),
            ("errorOccurred", IntegrationEventKind::SessionError),
        ];
        for (name, expected) in cases {
            let line = serde_json::json!({
                "event": name,
                "timestamp": "2026-12-20T10:00:00Z"
            })
            .to_string();
            let outcome = parse_text(&line);
            assert_eq!(outcome.events.len(), 1, "{name}");
            assert_eq!(outcome.events[0].event_kind, expected, "{name}");
            assert!(outcome.events[0].usage.is_none(), "{name}");
            let expected_key = format!("copilot-cli:unknown-session:{name}:2026-12-20T10:00:00Z");
            assert_eq!(
                outcome.events[0].idempotency_key.as_deref(),
                Some(expected_key.as_str()),
                "{name}"
            );
        }
    }

    #[test]
    fn missing_timestamp_is_malformed_without_events() {
        let line = serde_json::json!({
            "hook_event": "sessionStart",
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
    fn detect_in_absent_home_is_no_data_and_contract_path_is_available() {
        let home = TempHome::new("copilot-detect");
        let absent = detect_in(home.path());
        assert_eq!(absent.status, DetectionStatus::NoData);
        assert!(absent
            .detail
            .as_deref()
            .unwrap_or_default()
            .contains(".github/hooks"));

        let marker = home.create_file(".copilot/session-state/probe.txt", "synthetic");
        assert!(marker.is_file());
        let present = detect_in(home.path());
        assert_eq!(present.status, DetectionStatus::Available);
        assert!(present
            .source_path
            .as_deref()
            .unwrap_or_default()
            .contains(".copilot"));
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
        assert_eq!(compat.supported_versions, vec!["copilot-cli-hooks-v1"]);
        assert!(compat.docs_links.iter().any(|u| u.contains("use-hooks")));

        let adapter = CopilotCliUsageAdapter;
        assert_eq!(adapter.adapter_id(), ADAPTER_ID);
        assert_eq!(
            IntegrationAdapter::schema_version(&adapter),
            SHARED_SCHEMA_VERSION
        );
        assert_eq!(adapter.supported_formats(), SOURCE_FORMATS);
    }

    #[test]
    fn import_from_path_parses_hook_sink_and_import_in_is_no_events() {
        let home = TempHome::new("copilot-import");
        let path = home.create_file(
            ".github/hooks/events.jsonl",
            &format!("{}\nnot json\n", synthetic_line()),
        );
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

        let adapter = CopilotCliUsageAdapter;
        let parsed = adapter
            .parse_session_log(&SessionLogInput::new(synthetic_line()))
            .unwrap();
        assert_eq!(parsed.events.len(), 1);
        assert!(parsed.events[0].usage.is_none());
    }
}
