//! Aider opt-in analytics JSONL usage importer (Inc-5 / USAGE-5.4).
//!
//! Pure parser [`parse_text`] over `~/.aider/analytics.jsonl` plus a thin
//! read-only filesystem wrapper ([`import_from_path`] / [`import_in`] /
//! [`detect_in`]). The analytics log is written only when the user opts in
//! (`--analytics` / `--analytics-log`): absent data yields zero events and an
//! explicit `NoData` detection reason, never fabricated sessions or zero
//! token counts.
//!
//! ## What is read (structural only)
//!
//! Each line is one JSON object, typically
//! `{event, properties{...}, timestamp}`. Record fields are read from the top
//! level first and from `properties` as a fallback. Only usage-bearing events
//! (`message_send`, aliases `llm_request` / `usage`) emit an inference event;
//! other events (e.g. `launched`) are skipped as non-usage lines. Prompt,
//! response, edit, content, message bodies and `anonymous_id` account handles
//! are never deserialized into events or diagnostics.
//!
//! ## Mapping (doc 19 §5.2)
//!
//! * **Identity**: `adapter_id`/`agent_id = "aider"`, `agent_application =
//!   "Aider"`, `agent_vendor = "open-source (Aider-AI)"`, `agent_version` from
//!   an optional `version` field, schema `"1"`, format `aider-analytics-jsonl`.
//! * **Tokens**: `prompt_tokens`/`input_tokens` → `input_tokens`,
//!   `completion_tokens`/`output_tokens` → `output_tokens`; optional reasoning
//!   / cache aliases map to their canonical fields. Anything absent stays
//!   `None` (never zero).
//! * **Model/provider**: `model` is kept verbatim as `model_identifier` and
//!   `model_id`; `model_provider`/`provider_id` are derived only from a
//!   documented litellm prefix (`openrouter`, `ollama`, `anthropic`, `openai`,
//!   `gemini`, `google`, `deepseek`, `groq`, `azure`, `bedrock`, `vertex`,
//!   `lmstudio`, `together`, `mistral`, `xai`), else `None`.
//! * **Cost**: analytics `cost`/`cost_usd` semantics are unverified (may be
//!   Aider's own estimate), so it is **never** `actual_cost_nanos`; the raw
//!   value is preserved as structural metadata `reported_cost`, while
//!   `estimated_cost_nanos`/`currency` remain `None` until registry pricing
//!   resolves the model. `billing_source = unknown`.
//! * **Session/project**: `session_id`/`run_id` only when present; never
//!   synthesised. `parent_session_id` is always `None`. `cwd` comes from
//!   `cwd`/`repo`/`project` aliases; `project_id` only from an explicit
//!   `project_id`/`repo`/`project` field, never guessed from the user-global
//!   analytics file location.
//! * **Timestamps**: `timestamp` (alias `time`, RFC3339 UTC or epoch
//!   seconds/milliseconds). A usage-bearing record without a valid timestamp
//!   is skipped as malformed (never ingestion time).
//! * **Malformed lines**: invalid JSON, truncated lines, non-object lines and
//!   timestamp-less usage records are counted in `malformed`, diagnosed by
//!   line number only, and never abort the parse.
//!
//! ## Idempotency (doc 19 §1.5)
//!
//! `aider:<occurred_at>:<model_identifier or "-">:<fnv1a_hex(input:output:event)>`
//! with a deterministic `-2`, `-3`, … suffix for identical structural records
//! that collide on the same base key. Re-reading the file is deterministic and
//! idempotent.

use std::collections::HashMap;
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
    is_valid_rfc3339_utc, parse_rfc3339_utc_epoch_secs, BillingSource, Completeness,
    CostConfidence, CostProvenance, IntegrationEvent, UsageEvent,
};
use umr_usage::health::AdapterHealth;
use umr_usage::UsageError;

use super::{
    base_compatibility_record, epoch_ms_to_rfc3339, json_f64, json_u64, non_empty_string,
    structural_object, ParseOutcome, SHARED_SCHEMA_VERSION,
};

/// Stable adapter id.
pub const ADAPTER_ID: &str = "aider";
/// Human-readable display name.
pub const DISPLAY_NAME: &str = "Aider";
/// Adapter implementation version.
pub const ADAPTER_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Supported source format tags (doc 19 §1.1 / §5.1).
pub const SOURCE_FORMATS: &[&str] = &["aider-analytics-jsonl"];

/// Documented litellm provider prefixes recognised in a model string.
const DOCUMENTED_MODEL_PREFIXES: &[&str] = &[
    "openrouter",
    "ollama",
    "anthropic",
    "openai",
    "gemini",
    "google",
    "deepseek",
    "groq",
    "azure",
    "bedrock",
    "vertex",
    "lmstudio",
    "together",
    "mistral",
    "xai",
];

/// Documented analytics event values that represent one inference request.
const USAGE_EVENTS: &[&str] = &["message_send", "llm_request", "usage"];

/// Aider analytics JSONL usage adapter.
#[derive(Debug, Default, Clone, Copy)]
pub struct AiderUsageAdapter;

/// Stable adapter id (free-function form used by all usage modules).
pub fn adapter_id() -> &'static str {
    ADAPTER_ID
}

/// Explicit low-capability declaration (doc 19 §5.3): opt-in analytics only,
/// input/output tokens only, estimate-only cost, no session/parent/subagent/
/// task ids, no live hooks/events.
pub fn capabilities() -> AdapterCapabilities {
    use CapabilityState::{Experimental, NotSupported, PartiallySupported, Supported, Unknown};
    let mut caps = AdapterCapabilities::default();
    caps.required
        .insert(RequiredCapability::AgentIdentification, Supported);
    caps.required
        .insert(RequiredCapability::AgentVersion, Experimental);
    caps.required
        .insert(RequiredCapability::ProjectIdentification, Unknown);
    caps.required
        .insert(RequiredCapability::SessionIdentification, Unknown);
    caps.required.insert(
        RequiredCapability::ParentSessionIdentification,
        NotSupported,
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
        .insert(RequiredCapability::TokenUsage, PartiallySupported);
    caps.required
        .insert(RequiredCapability::CostMetadata, PartiallySupported);
    caps.required
        .insert(RequiredCapability::ToolExecutionEvents, NotSupported);
    caps.required
        .insert(RequiredCapability::SubagentRelationships, NotSupported);
    caps.required
        .insert(RequiredCapability::TaskOutcome, NotSupported);

    caps.tokens_input = PartiallySupported;
    caps.tokens_output = PartiallySupported;
    caps.tokens_reasoning = NotSupported;
    caps.cache_read = NotSupported;
    caps.cache_write = NotSupported;
    caps.cost_actual = NotSupported;
    caps.cost_estimated = PartiallySupported;
    caps.currency = PartiallySupported;
    caps.allowance_consumption = NotSupported;
    caps.ttft = NotSupported;
    caps.task_id = NotSupported;
    caps.historical_import = true;
    caps.live_events = false;
    caps.completed()
}

/// Aider compatibility row: opt-in analytics log (method C) plus gateway
/// enrichment (method D), `Experimental` until real analytics logs confirm the
/// assumed record schema.
pub fn compatibility() -> CompatibilityRecord {
    let mut record = base_compatibility_record(ADAPTER_ID);
    record.vendor = Some("open-source (Aider-AI)".to_string());
    record.integration_methods = vec![
        IntegrationMethod::StructuredSessionLog,
        IntegrationMethod::ProtocolInstrumentation,
    ];
    record.supported_versions = vec!["aider-analytics-jsonl".to_string()];
    record.subagent_support = Some(CapabilityState::NotSupported);
    record.provider_flexibility = Some("high (litellm providers + local)".to_string());
    record.local_model_support = Some("yes".to_string());
    record.integration_status = IntegrationStatus::Experimental;
    record.last_verified = Some("2026-12-20".to_string());
    record.docs_links = vec![
        "https://aider.chat/docs/more/analytics.html".to_string(),
        "https://aider.chat/docs/config/options.html".to_string(),
    ];
    record
}

/// Read-only detection over an explicit home (never ambient `$HOME`).
///
/// `home/.aider/analytics.jsonl` present → `Available`; `.aider` without the
/// opt-in analytics log → `NoData("aider analytics log not enabled (opt-in)")`;
/// neither → `NoData("~/.aider not found")`. An installed binary alone never
/// enables events.
pub fn detect_in(home: &Path) -> AdapterDetection {
    let aider_dir = home.join(".aider");
    let analytics = aider_dir.join("analytics.jsonl");
    if analytics.is_file() {
        return AdapterDetection::available(ADAPTER_ID, analytics.to_string_lossy().into_owned());
    }
    if aider_dir.is_dir() {
        return AdapterDetection::no_data(
            ADAPTER_ID,
            "aider analytics log not enabled (opt-in): ~/.aider/analytics.jsonl not found",
        );
    }
    AdapterDetection::no_data(ADAPTER_ID, "~/.aider not found")
}

/// Pure parser: analytics JSONL text → events + skipped/malformed counts +
/// diagnostics. Never touches the filesystem/environment and never panics.
pub fn parse_text(text: &str) -> ParseOutcome {
    let mut skipped = 0usize;
    let mut malformed = 0usize;
    let mut diagnostics: Vec<ParseDiagnostic> = Vec::new();
    let mut events: Vec<IntegrationEvent> = Vec::new();
    let mut key_counts: HashMap<String, usize> = HashMap::new();

    for (idx, raw) in text.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let value: Value = match serde_json::from_str::<Value>(trimmed) {
            Ok(value) if value.is_object() => value,
            Ok(_) => {
                malformed += 1;
                diagnostics.push(diag(line_no, "non-object JSON line skipped"));
                continue;
            }
            Err(_) => {
                // Never echo raw text: it may carry prompt/secret canaries.
                malformed += 1;
                diagnostics.push(diag(line_no, "invalid JSON line skipped"));
                continue;
            }
        };

        let properties = value.get("properties").filter(|v| v.is_object());
        let event_raw = flat_string(&value, properties, &["event"]);
        let Some(event_raw) = event_raw else {
            skipped += 1;
            diagnostics.push(diag(line_no, "analytics record missing event skipped"));
            continue;
        };
        if !USAGE_EVENTS.contains(&event_raw.as_str()) {
            // Non-usage analytics records (e.g. `launched`) are ignored.
            skipped += 1;
            continue;
        }

        match map_record(&value, properties, &event_raw, &mut key_counts) {
            Ok(event) => events.push(event),
            Err(message) => {
                malformed += 1;
                diagnostics.push(diag(line_no, message));
            }
        }
    }

    ParseOutcome::new(events, skipped, malformed, diagnostics)
}

/// Import Aider analytics JSONL from a file (or an explicit directory holding
/// `analytics.jsonl`).
pub fn import_from_path(path: &Path) -> Result<ImportBatch, UsageError> {
    if path.is_file() {
        return import_file(path);
    }
    if path.is_dir() {
        let nested = path.join("analytics.jsonl");
        if nested.is_file() {
            return import_file(&nested);
        }
        return Ok(ImportBatch {
            diagnostics: vec![ParseDiagnostic {
                line: None,
                message: "no analytics.jsonl under the given Aider directory".to_string(),
            }],
            ..ImportBatch::default()
        });
    }
    Ok(ImportBatch {
        diagnostics: vec![ParseDiagnostic {
            line: None,
            message: "Aider analytics path not found".to_string(),
        }],
        ..ImportBatch::default()
    })
}

/// Import Aider analytics JSONL under an explicit home
/// (`<home>/.aider/analytics.jsonl`). Absent log → zero events with an explicit
/// opt-in diagnostic (never fabricated data).
pub fn import_in(home: &Path) -> Result<ImportBatch, UsageError> {
    let analytics = home.join(".aider").join("analytics.jsonl");
    if !analytics.is_file() {
        return Ok(ImportBatch {
            diagnostics: vec![ParseDiagnostic {
                line: None,
                message:
                    "aider analytics log not enabled (opt-in): ~/.aider/analytics.jsonl not found"
                        .to_string(),
            }],
            ..ImportBatch::default()
        });
    }
    import_file(&analytics)
}

fn import_file(path: &Path) -> Result<ImportBatch, UsageError> {
    let text = std::fs::read_to_string(path)
        .map_err(|err| UsageError::Io(format!("cannot read Aider analytics file: {err}")))?;
    let outcome = parse_text(&text);
    Ok(ImportBatch {
        events: outcome.events,
        diagnostics: outcome.diagnostics,
        skipped: outcome.skipped + outcome.malformed,
    })
}

impl IntegrationAdapter for AiderUsageAdapter {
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
            IntegrationMethod::StructuredSessionLog,
            IntegrationMethod::ProtocolInstrumentation,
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

impl SessionLogImporter for AiderUsageAdapter {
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

impl AgentUsageAdapter for AiderUsageAdapter {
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
// Parser internals
// ---------------------------------------------------------------------------

fn diag(line_no: usize, message: impl Into<String>) -> ParseDiagnostic {
    ParseDiagnostic {
        line: Some(line_no),
        message: message.into(),
    }
}

/// Top-level field first, then the same key under `properties` (nulls skipped).
fn flat_value<'a>(
    value: &'a Value,
    properties: Option<&'a Value>,
    keys: &[&str],
) -> Option<&'a Value> {
    for key in keys {
        if let Some(found) = value.get(*key).filter(|v| !v.is_null()) {
            return Some(found);
        }
    }
    let props = properties?;
    for key in keys {
        if let Some(found) = props.get(*key).filter(|v| !v.is_null()) {
            return Some(found);
        }
    }
    None
}

fn flat_string(value: &Value, properties: Option<&Value>, keys: &[&str]) -> Option<String> {
    non_empty_string(flat_value(value, properties, keys))
}

fn flat_u64_alias(value: &Value, properties: Option<&Value>, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|key| {
        json_u64(value.get(*key)).or_else(|| properties.and_then(|p| json_u64(p.get(*key))))
    })
}

/// Derive provider from a documented litellm model prefix (`provider/...`).
fn provider_from_model(model: Option<&str>) -> Option<String> {
    let prefix = model?.split('/').next()?.trim().to_ascii_lowercase();
    if DOCUMENTED_MODEL_PREFIXES.contains(&prefix.as_str()) {
        Some(prefix)
    } else {
        None
    }
}

fn resolve_timestamp(value: &Value, properties: Option<&Value>) -> Option<String> {
    let raw = flat_value(value, properties, &["timestamp", "time"])?;
    match raw {
        Value::String(s) => {
            let trimmed = s.trim();
            if is_valid_rfc3339_utc(trimmed) {
                Some(trimmed.to_string())
            } else {
                None
            }
        }
        Value::Number(n) => {
            if let Some(v) = n.as_i64() {
                if v < 0 {
                    None
                } else if v >= 100_000_000_000 {
                    epoch_ms_to_rfc3339(v)
                } else {
                    epoch_ms_to_rfc3339(v.checked_mul(1_000)?)
                }
            } else {
                let v = n.as_f64()?;
                if !v.is_finite() || v < 0.0 {
                    return None;
                }
                let ms = if v >= 100_000_000_000.0 {
                    v
                } else {
                    v * 1_000.0
                };
                if ms > i64::MAX as f64 {
                    None
                } else {
                    epoch_ms_to_rfc3339(ms.round() as i64)
                }
            }
        }
        _ => None,
    }
}

fn resolve_duration_ms(value: &Value, properties: Option<&Value>) -> Option<u64> {
    if let Some(ms) = flat_u64_alias(value, properties, &["duration_ms", "durationMs"]) {
        return Some(ms);
    }
    let seconds = ["duration"].iter().find_map(|key| {
        json_f64(value.get(*key)).or_else(|| properties.and_then(|p| json_f64(p.get(*key))))
    })?;
    let ms = seconds * 1_000.0;
    if ms.is_finite() && ms >= 0.0 && ms <= u64::MAX as f64 {
        Some(ms.round() as u64)
    } else {
        None
    }
}

fn resolve_cost(value: &Value, properties: Option<&Value>) -> Option<f64> {
    ["cost", "cost_usd"].iter().find_map(|key| {
        json_f64(value.get(*key)).or_else(|| properties.and_then(|p| json_f64(p.get(*key))))
    })
}

/// FNV-1a (32-bit) hex digest, truncated to 6 lowercase hex chars as used by
/// the `aider:<occurred_at>:<model>:<fnv1a_hex>` idempotency convention.
fn fnv1a_hex(input: &str) -> String {
    let mut hash: u32 = 0x811c_9dc5;
    for byte in input.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    format!("{:06x}", hash & 0x00ff_ffff)
}

fn map_record(
    value: &Value,
    properties: Option<&Value>,
    event: &str,
    key_counts: &mut HashMap<String, usize>,
) -> Result<IntegrationEvent, String> {
    let occurred_at = resolve_timestamp(value, properties)
        .ok_or_else(|| "usage-bearing analytics record missing valid timestamp".to_string())?;

    let model_identifier = flat_string(value, properties, &["model"]);
    let model_id = model_identifier.clone();
    let model_provider = provider_from_model(model_identifier.as_deref());

    // Token mapping (aliases tolerated; absent stays None, never 0).
    let input_tokens = flat_u64_alias(value, properties, &["prompt_tokens", "input_tokens"]);
    let output_tokens = flat_u64_alias(value, properties, &["completion_tokens", "output_tokens"]);
    let reasoning_tokens = flat_u64_alias(value, properties, &["reasoning_tokens", "reasoning"]);
    let cache_read_tokens = flat_u64_alias(value, properties, &["cache_read_tokens", "cache_read"]);
    let cache_write_tokens =
        flat_u64_alias(value, properties, &["cache_write_tokens", "cache_write"]);
    let had_any_tokens = input_tokens.is_some()
        || output_tokens.is_some()
        || reasoning_tokens.is_some()
        || cache_read_tokens.is_some()
        || cache_write_tokens.is_some();

    let duration_ms = resolve_duration_ms(value, properties);
    let ttft_ms = None;

    // Optional structural fields (aliases tolerated; absent stays None).
    let version = flat_string(value, properties, &["version"]);
    let session_id = flat_string(value, properties, &["session_id", "run_id"]);
    let explicit_project = flat_string(value, properties, &["project_id", "repo", "project"]);
    let cwd = flat_string(value, properties, &["cwd", "repo", "project"])
        .or_else(|| explicit_project.clone());
    let project_id = explicit_project;

    let reported_cost = resolve_cost(value, properties);
    // Cost: unverified analytics `cost` is never actual; registry estimate is
    // applied upstream when pricing resolves. Raw value is kept in metadata.
    let actual_cost_nanos: Option<i64> = None;
    let estimated_cost_nanos: Option<i64> = None;
    let currency: Option<String> = None;
    let billing_source = BillingSource::Unknown;
    let cost_provenance = CostProvenance::Unknown;
    let cost_confidence = CostConfidence::Unknown;

    let completeness = if had_any_tokens {
        Completeness::Complete
    } else {
        Completeness::Unknown
    };

    // Idempotency: aider:<occurred_at>:<model or ->:<fnv1a(input:output:event)>
    // plus deterministic duplicate-index suffix on collision.
    let token_part = |v: Option<u64>| v.map(|n| n.to_string()).unwrap_or_else(|| "-".to_string());
    let hash_input = format!(
        "{}:{}:{}",
        token_part(input_tokens),
        token_part(output_tokens),
        event
    );
    let model_part = model_identifier.as_deref().unwrap_or("-");
    let base_key = format!(
        "{ADAPTER_ID}:{occurred_at}:{model_part}:{}",
        fnv1a_hex(&hash_input)
    );
    let count = key_counts.entry(base_key.clone()).or_insert(0);
    *count += 1;
    let idempotency_key = if *count == 1 {
        base_key
    } else {
        format!("{base_key}-{count}")
    };

    // Structural metadata (allow-listed structural keys only; never content,
    // prompts, responses, edits or anonymous_id).
    let mut metadata = structural_object(vec![
        ("event", Some(json!(event))),
        ("model", model_identifier.clone().map(Value::String)),
        ("provider", model_provider.clone().map(Value::String)),
        ("duration_ms", duration_ms.map(|v| json!(v))),
        ("version", version.clone().map(Value::String)),
        ("session_id", session_id.clone().map(Value::String)),
        ("cwd", cwd.clone().map(Value::String)),
        ("project_id", project_id.clone().map(Value::String)),
        ("cost", reported_cost.map(|v| json!(v))),
    ])
    .unwrap_or_else(|| json!({}));
    if let (Some(obj), Some(cost)) = (metadata.as_object_mut(), reported_cost) {
        // Documented metadata key (doc 19 §5.2); numeric structural value only.
        obj.insert("reported_cost".to_string(), json!(cost));
    }

    let raw_source_json = structural_object(vec![
        ("event", Some(json!(event))),
        ("model", model_identifier.clone().map(Value::String)),
        ("prompt_tokens", input_tokens.map(|v| json!(v))),
        ("completion_tokens", output_tokens.map(|v| json!(v))),
        ("timestamp", Some(json!(occurred_at))),
        ("duration_ms", duration_ms.map(|v| json!(v))),
        ("version", version.clone().map(Value::String)),
    ]);

    let usage = UsageEvent {
        id: String::new(),
        idempotency_key: Some(idempotency_key),
        occurred_at,
        ingested_at: String::new(),
        source: "agent".to_string(),
        adapter_id: ADAPTER_ID.to_string(),
        adapter_version: Some(ADAPTER_VERSION.to_string()),
        adapter_schema_version: Some(SHARED_SCHEMA_VERSION.to_string()),
        provider_id: model_provider.clone(),
        provider_endpoint: None,
        model_id,
        model_version: None,
        agent_id: Some(ADAPTER_ID.to_string()),
        agent_version: version,
        agent_role: None,
        project_id,
        cwd,
        session_id,
        parent_session_id: None,
        agent_instance_id: None,
        task_id: None,
        agent_vendor: Some("open-source (Aider-AI)".to_string()),
        agent_application: Some(DISPLAY_NAME.to_string()),
        model_provider: model_provider.clone(),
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
        actual_cost_nanos,
        estimated_cost_nanos,
        currency,
        billing_source,
        cost_provenance,
        cost_confidence,
        allowance_consumption: None,
        usage_metadata_json: Some(metadata),
        raw_source_json,
        completeness,
    };

    Ok(IntegrationEvent::from_usage(
        ADAPTER_ID,
        SHARED_SCHEMA_VERSION,
        usage,
    ))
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

    #[test]
    fn fixture_maps_tokens_model_cost_metadata_and_skips_non_usage() {
        let outcome = parse_text(&fixture_text("aider_analytics.jsonl"));
        assert_eq!(outcome.events.len(), 2, "events: {:#?}", outcome.events);
        assert_eq!(outcome.skipped, 1); // `launched`
        assert_eq!(outcome.malformed, 0);
        assert!(outcome.diagnostics.is_empty());

        for event in &outcome.events {
            event.validate().expect("valid integration event");
            usage_of(event).validate().expect("valid usage event");
        }

        // message_send with cost + openrouter prefix.
        let first = usage_of(&outcome.events[0]);
        assert_eq!(first.occurred_at, "2026-12-20T09:25:00.000Z");
        assert_eq!(first.adapter_id, "aider");
        assert_eq!(first.adapter_schema_version.as_deref(), Some("1"));
        assert_eq!(first.agent_id.as_deref(), Some("aider"));
        assert_eq!(first.agent_application.as_deref(), Some("Aider"));
        assert_eq!(
            first.agent_vendor.as_deref(),
            Some("open-source (Aider-AI)")
        );
        assert_eq!(first.agent_version, None);
        assert_eq!(
            first.model_identifier.as_deref(),
            Some("openrouter/example/model-beta")
        );
        assert_eq!(
            first.model_id.as_deref(),
            Some("openrouter/example/model-beta")
        );
        assert_eq!(first.model_provider.as_deref(), Some("openrouter"));
        assert_eq!(first.provider_id.as_deref(), Some("openrouter"));
        assert_eq!(first.input_tokens, Some(1200));
        assert_eq!(first.output_tokens, Some(340));
        assert_eq!(first.reasoning_tokens, None);
        assert_eq!(first.cache_read_tokens, None);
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
        // No synthetic session/parent/project ids.
        assert_eq!(first.session_id, None);
        assert_eq!(first.parent_session_id, None);
        assert_eq!(first.cwd, None);
        assert_eq!(first.project_id, None);
        assert_eq!(first.task_id, None);
        assert_eq!(
            first.idempotency_key.as_deref(),
            Some("aider:2026-12-20T09:25:00.000Z:openrouter/example/model-beta:ea58db")
        );
        let meta = first.usage_metadata_json.as_ref().unwrap();
        assert_eq!(meta["event"], "message_send");
        assert_eq!(meta["reported_cost"], 0.0006504);
        assert!(meta.get("anonymous_id").is_none());
        let raw = first.raw_source_json.as_ref().unwrap();
        assert_eq!(raw["event"], "message_send");
        assert_eq!(raw["model"], "openrouter/example/model-beta");
        assert_eq!(raw["prompt_tokens"], 1200);
        assert_eq!(raw["completion_tokens"], 340);
        assert!(raw.get("anonymous_id").is_none());
        assert!(raw.get("stream").is_none());

        // message_send without cost → no reported_cost, still complete tokens.
        let second = usage_of(&outcome.events[1]);
        assert_eq!(second.occurred_at, "2026-12-20T09:26:00.000Z");
        assert_eq!(second.model_provider.as_deref(), Some("ollama"));
        assert_eq!(
            second.model_identifier.as_deref(),
            Some("ollama/example-local-model")
        );
        assert_eq!(second.input_tokens, Some(900));
        assert_eq!(second.output_tokens, Some(210));
        assert_eq!(second.actual_cost_nanos, None);
        assert_eq!(second.estimated_cost_nanos, None);
        assert_eq!(second.currency, None);
        assert_eq!(second.completeness, Completeness::Complete);
        assert!(second
            .usage_metadata_json
            .as_ref()
            .unwrap()
            .get("reported_cost")
            .is_none());
    }

    #[test]
    fn absent_and_opt_in_disabled_analytics_are_no_data_zero_events() {
        // Absent ~/.aider entirely.
        let home = TempHome::new("aider-absent");
        let detection = detect_in(home.path());
        assert_eq!(detection.status, DetectionStatus::NoData);
        assert_eq!(detection.adapter_id, ADAPTER_ID);
        assert!(detection.source_path.is_none());
        assert!(detection.detail.as_deref().unwrap().contains("not found"));
        let batch = import_in(home.path()).unwrap();
        assert!(batch.events.is_empty());
        assert!(!batch.diagnostics.is_empty());
        let adapter = AiderUsageAdapter;
        assert_eq!(adapter.detect(home.path()).status, DetectionStatus::NoData);
        let via_trait = adapter
            .import(&ImportContext {
                home: home.path().to_path_buf(),
                since: None,
                dry_run: true,
                limit: None,
            })
            .unwrap();
        assert!(via_trait.events.is_empty());

        // ~/.aider exists without opt-in analytics.jsonl.
        let home2 = TempHome::new("aider-optin");
        std::fs::create_dir_all(home2.path().join(".aider")).unwrap();
        let detection2 = detect_in(home2.path());
        assert_eq!(detection2.status, DetectionStatus::NoData);
        assert!(detection2.detail.as_deref().unwrap().contains("opt-in"));
        assert!(import_in(home2.path()).unwrap().events.is_empty());

        // Empty analytics file → zero events, no fabricated sessions.
        let home3 = TempHome::new("aider-empty");
        home3.create_file(".aider/analytics.jsonl", "");
        assert_eq!(detect_in(home3.path()).status, DetectionStatus::Available);
        let empty = import_in(home3.path()).unwrap();
        assert!(empty.events.is_empty());
    }

    #[test]
    fn capability_and_compatibility_declarations_are_explicit_low() {
        use CapabilityState::{Experimental, NotSupported, PartiallySupported, Supported, Unknown};
        let caps = capabilities();
        assert!(caps.validate().is_ok());
        let expect = [
            (RequiredCapability::AgentIdentification, Supported),
            (RequiredCapability::AgentVersion, Experimental),
            (RequiredCapability::ProjectIdentification, Unknown),
            (RequiredCapability::SessionIdentification, Unknown),
            (
                RequiredCapability::ParentSessionIdentification,
                NotSupported,
            ),
            (RequiredCapability::ModelIdentification, Supported),
            (
                RequiredCapability::ProviderIdentification,
                PartiallySupported,
            ),
            (RequiredCapability::RequestLifecycle, PartiallySupported),
            (RequiredCapability::TokenUsage, PartiallySupported),
            (RequiredCapability::CostMetadata, PartiallySupported),
            (RequiredCapability::ToolExecutionEvents, NotSupported),
            (RequiredCapability::SubagentRelationships, NotSupported),
            (RequiredCapability::TaskOutcome, NotSupported),
        ];
        for (cap, state) in expect {
            assert_eq!(caps.state(cap), state, "{}", cap.as_str());
        }
        assert_eq!(caps.tokens_input, PartiallySupported);
        assert_eq!(caps.tokens_output, PartiallySupported);
        assert_eq!(caps.tokens_reasoning, NotSupported);
        assert_eq!(caps.cache_read, NotSupported);
        assert_eq!(caps.cache_write, NotSupported);
        assert_eq!(caps.cost_actual, NotSupported);
        assert_eq!(caps.cost_estimated, PartiallySupported);
        assert_eq!(caps.currency, PartiallySupported);
        assert_eq!(caps.allowance_consumption, NotSupported);
        assert_eq!(caps.ttft, NotSupported);
        assert_eq!(caps.task_id, NotSupported);
        assert!(caps.historical_import);
        assert!(!caps.live_events);

        let compat = compatibility();
        assert!(compat.validate().is_ok());
        assert_eq!(compat.agent_id, "aider");
        assert_eq!(compat.integration_status, IntegrationStatus::Experimental);
        assert_eq!(compat.supported_versions, vec!["aider-analytics-jsonl"]);
        assert_eq!(compat.subagent_support, Some(NotSupported));
        assert_eq!(compat.vendor.as_deref(), Some("open-source (Aider-AI)"));
        assert!(compat
            .integration_methods
            .contains(&IntegrationMethod::StructuredSessionLog));
        assert!(!compat.docs_links.is_empty());

        let adapter = AiderUsageAdapter;
        assert_eq!(IntegrationAdapter::adapter_id(&adapter), "aider");
        assert_eq!(SessionLogImporter::schema_version(&adapter), "1");
        assert_eq!(
            AgentUsageAdapter::supported_formats(&adapter),
            &["aider-analytics-jsonl"]
        );
        assert_eq!(AdapterHealth::new(ADAPTER_ID, "1").adapter_id, "aider");
    }

    #[test]
    fn malformed_lines_and_missing_timestamp_are_skipped_and_counted() {
        let text = concat!(
            "not json\n",
            "[1,2,3]\n",
            "{\"event\":\"message_send\",\"properties\":{\"model\":\"openai/gpt-x\",\"prompt_tokens\":10,\"completion_tokens\":2},\"timestamp\":\"2026-12-20T10:00:00.000Z\"}\n",
            "{\"event\":\"message_send\",\"timestamp\":\"not-a-time\",\"properties\":{\"prompt_tokens\":5}}\n",
            "{\"event\":\"launched\",\"timestamp\":\"2026-12-20T10:00:00Z\"}\n",
        );
        let outcome = parse_text(text);
        assert_eq!(outcome.events.len(), 1);
        assert_eq!(outcome.skipped, 1); // launched
        assert_eq!(outcome.malformed, 3); // invalid JSON, non-object, bad timestamp
        let lines: Vec<Option<usize>> = outcome.diagnostics.iter().map(|d| d.line).collect();
        assert_eq!(lines, vec![Some(1), Some(2), Some(4)]);
        assert!(outcome
            .diagnostics
            .iter()
            .any(|d| d.message.contains("timestamp")));
        let usage = usage_of(&outcome.events[0]);
        assert_eq!(usage.model_provider.as_deref(), Some("openai"));
        assert_eq!(usage.input_tokens, Some(10));
        assert_eq!(usage.output_tokens, Some(2));
        let health = outcome.health(ADAPTER_ID, SHARED_SCHEMA_VERSION, "2026-12-20T12:00:00Z");
        assert_eq!(health.ok_count, 1);
        assert_eq!(health.error_count, 3);
        assert_eq!(health.status.as_deref(), Some("degraded"));
    }

    #[test]
    fn duplicate_reimport_is_idempotent_and_keys_are_unique() {
        let text = fixture_text("aider_analytics.jsonl");
        let first = parse_text(&text);
        let second = parse_text(&text);
        assert_eq!(first, second, "re-parse must be identical");

        // Two identical structural records at the same timestamp: key gets a
        // deterministic collision suffix; re-parse yields the same keys.
        let dup_line = r#"{"event":"message_send","properties":{"model":"openai/x","prompt_tokens":7,"completion_tokens":3},"timestamp":"2026-12-20T11:00:00Z"}"#;
        let dup_text = format!("{dup_line}\n{dup_line}\n");
        let dup_a = parse_text(&dup_text);
        let dup_b = parse_text(&dup_text);
        assert_eq!(dup_a, dup_b);
        assert_eq!(dup_a.events.len(), 2);
        let k1 = usage_of(&dup_a.events[0]).idempotency_key.clone().unwrap();
        let k2 = usage_of(&dup_a.events[1]).idempotency_key.clone().unwrap();
        assert_ne!(k1, k2);
        assert_eq!(k2, format!("{k1}-2"));

        // Unique keys, bounded length, ingest preparation preserves key.
        for fixture in [first, dup_a] {
            let mut keys = std::collections::BTreeSet::new();
            for event in &fixture.events {
                let key = event.idempotency_key.clone().expect("explicit key");
                assert!(key.len() <= 512);
                assert!(keys.insert(key.clone()), "duplicate key {key}");
                let prepared = prepare_integration_event(event.clone()).expect("prepares");
                assert_eq!(prepared.idempotency_key(), key);
            }
        }
    }

    #[test]
    fn content_and_account_canaries_never_leak() {
        let text = concat!(
            "{\"event\":\"message_send\",\"content\":\"UMR_PROMPT_CANARY_SYNTHETIC_A\",\"properties\":{\"model\":\"openrouter/example/model-beta\",\"prompt_tokens\":12,\"completion_tokens\":3,\"prompt\":\"UMR_PROMPT_CANARY_SYNTHETIC_B\",\"response\":\"UMR_PROMPT_CANARY_SYNTHETIC_C\",\"anonymous_id\":\"anon_canary_secret_42\",\"edit_format\":\"diff\"},\"timestamp\":\"2026-12-20T09:25:00.000Z\"}\n",
            "{\"event\":\"message_send\",\"properties\":{\"prompt\":\"UMR_PROMPT_CANARY_SYNTHETIC_D\"",
        );
        let outcome = parse_text(text);
        assert_eq!(outcome.events.len(), 1);
        assert_eq!(outcome.malformed, 1);
        let serialized = serde_json::to_string(&outcome.events).unwrap();
        let diagnostics = serde_json::to_string(&outcome.diagnostics).unwrap();
        for canary in [
            "UMR_PROMPT_CANARY_SYNTHETIC_A",
            "UMR_PROMPT_CANARY_SYNTHETIC_B",
            "UMR_PROMPT_CANARY_SYNTHETIC_C",
            "UMR_PROMPT_CANARY_SYNTHETIC_D",
            "anon_canary_secret_42",
        ] {
            assert!(!serialized.contains(canary), "canary {canary} leaked");
            assert!(
                !diagnostics.contains(canary),
                "canary {canary} in diagnostics"
            );
        }
        assert!(!serialized.contains("\"content\""));
        assert!(!serialized.contains("\"prompt\""));
        assert!(!serialized.contains("\"response\""));
    }

    #[test]
    fn model_prefix_aliases_duration_and_timestamp_forms() {
        for (model, expected) in [
            ("openrouter/anthropic/claude-x", Some("openrouter")),
            ("ollama/llama3", Some("ollama")),
            ("anthropic/claude-x", Some("anthropic")),
            ("openai/gpt-x", Some("openai")),
            ("gemini/gemini-x", Some("gemini")),
            ("google/gemini-x", Some("google")),
            ("deepseek/deepseek-x", Some("deepseek")),
            ("groq/llama", Some("groq")),
            ("azure/gpt", Some("azure")),
            ("bedrock/anthropic.claude", Some("bedrock")),
            ("vertex/gemini", Some("vertex")),
            ("lmstudio/local", Some("lmstudio")),
            ("together/mixtral", Some("together")),
            ("mistral/mistral-large", Some("mistral")),
            ("xai/grok", Some("xai")),
            ("unknown-provider/model", None),
            ("bare-model", None),
        ] {
            assert_eq!(
                provider_from_model(Some(model)).as_deref(),
                expected,
                "{model}"
            );
        }
        assert_eq!(provider_from_model(None), None);

        // Aliases: input_tokens/output_tokens, duration seconds, epoch secs,
        // session_id/project aliases, version.
        let text = concat!(
            "{\"event\":\"llm_request\",\"model\":\"unknown-provider/m\",\"input_tokens\":42,\"output_tokens\":8,\"duration\":3.2,\"session_id\":\"run-1\",\"repo\":\"/work/repo\",\"version\":\"0.86.1\",\"timestamp\":1797763500}\n",
            "{\"event\":\"usage\",\"properties\":{\"model\":\"openai/m\",\"prompt_tokens\":1,\"completion_tokens\":2,\"reasoning_tokens\":3,\"cache_read_tokens\":4,\"cache_write_tokens\":5,\"cost_usd\":0.01,\"time\":1797763500000}}\n",
            "{\"event\":\"message_send\",\"timestamp\":\"2026-12-20T12:45:00Z\"}\n"
        );
        let outcome = parse_text(text);
        assert_eq!(outcome.events.len(), 3);
        assert_eq!(outcome.malformed, 0);

        let first = usage_of(&outcome.events[0]);
        assert_eq!(first.model_provider, None);
        assert_eq!(first.input_tokens, Some(42));
        assert_eq!(first.output_tokens, Some(8));
        assert_eq!(first.duration_ms, Some(3200));
        assert_eq!(first.session_id.as_deref(), Some("run-1"));
        assert_eq!(first.parent_session_id, None);
        assert_eq!(first.cwd.as_deref(), Some("/work/repo"));
        assert_eq!(first.project_id.as_deref(), Some("/work/repo"));
        assert_eq!(first.agent_version.as_deref(), Some("0.86.1"));
        assert_eq!(first.occurred_at, "2026-12-20T10:45:00.000Z");

        let second = usage_of(&outcome.events[1]);
        assert_eq!(second.model_provider.as_deref(), Some("openai"));
        assert_eq!(second.input_tokens, Some(1));
        assert_eq!(second.output_tokens, Some(2));
        assert_eq!(second.reasoning_tokens, Some(3));
        assert_eq!(second.cache_read_tokens, Some(4));
        assert_eq!(second.cache_write_tokens, Some(5));
        assert_eq!(second.occurred_at, "2026-12-20T10:45:00.000Z");
        assert_eq!(
            second.usage_metadata_json.as_ref().unwrap()["reported_cost"],
            0.01
        );
        assert_eq!(second.actual_cost_nanos, None);

        // Minimal record with no tokens/model: nulls preserved, unknown
        // completeness, key uses "-" for missing model.
        let minimal = usage_of(&outcome.events[2]);
        assert_eq!(minimal.model_identifier, None);
        assert_eq!(minimal.model_provider, None);
        assert_eq!(minimal.input_tokens, None);
        assert_eq!(minimal.output_tokens, None);
        assert_eq!(minimal.completeness, Completeness::Unknown);
        assert!(minimal
            .idempotency_key
            .as_deref()
            .unwrap()
            .starts_with("aider:2026-12-20T12:45:00Z:-:"));
    }

    #[test]
    fn temp_home_detection_and_import_roundtrip() {
        let home = TempHome::new("aider-home");
        home.create_file(
            ".aider/analytics.jsonl",
            &fixture_text("aider_analytics.jsonl"),
        );
        let detection = detect_in(home.path());
        assert_eq!(detection.status, DetectionStatus::Available);
        assert!(detection
            .source_path
            .as_deref()
            .unwrap()
            .ends_with(".aider/analytics.jsonl"));

        let batch = import_in(home.path()).unwrap();
        assert_eq!(batch.events.len(), 2);
        let adapter = AiderUsageAdapter;
        let parsed = adapter
            .parse_session_log(&SessionLogInput::new(fixture_text("aider_analytics.jsonl")))
            .unwrap();
        assert_eq!(parsed.events.len(), 2);
        let limited = adapter
            .import(&ImportContext {
                home: home.path().to_path_buf(),
                since: Some("2026-12-20T09:26:00Z".to_string()),
                dry_run: true,
                limit: Some(1),
            })
            .unwrap();
        assert_eq!(limited.events.len(), 1);
        assert_eq!(batch.skipped, 1);
    }

    #[test]
    fn empty_and_unparseable_input_never_panics() {
        assert_eq!(parse_text(""), ParseOutcome::default());
        let garbage = parse_text("not json\n\n{\"event\":\n");
        assert_eq!(garbage.events.len(), 0);
        assert_eq!(garbage.malformed, 2);
        let batch = import_from_path(Path::new("/definitely/not/a/real/aider/path")).unwrap();
        assert!(batch.events.is_empty());
        assert!(!batch.diagnostics.is_empty());
    }
}
