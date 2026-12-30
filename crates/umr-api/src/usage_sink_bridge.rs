//! Gateway [`UsageSink`] → canonical usage ledger bridge (OpenRouter OR-2.3
//! and usage-telemetry Inc-7.2 groundwork).
//!
//! Every completed gateway request is mapped to exactly one canonical
//! [`UsageEvent`] (`source = "gateway"`, `adapter_id = "gateway"`) and, when an
//! OpenRouter provider/metadata marker or a provider `generation_id` is
//! present, one `openrouter_generation_links` row. Recording is idempotent:
//! the event key is `gateway:<generation_id>` (or a deterministic request
//! fingerprint when no generation id was reported) and duplicate records never
//! create a second event or downgrade an enriched link.
//!
//! Classification follows `17-openrouter-integration.md` §5.4/§5.5:
//!
//! * OpenRouter PAYG (`usage.cost` numeric, including explicit `0`) →
//!   `billing_source = pay_as_you_go`, `actual_cost_nanos = cost` (USD),
//!   provenance `provider_reported_actual`, confidence `high`.
//! * OpenRouter BYOK (`usage.is_byok == true`) → `billing_source = byok`;
//!   `actual_cost_nanos` uses explicit `cost_details.upstream_inference_cost`
//!   when present, else the explicit `usage.cost` charge; the link keeps the
//!   OpenRouter charge (`actual_cost_nanos`) and upstream cost/split columns
//!   separately so credits and external provider spend are never conflated.
//! * Absent `usage.cost` → null actual + unknown provenance (never `0`).
//! * Other providers use the existing response-metadata classifier
//!   (`umr_usage::billing::response_metadata`).
//! * `record_usage_history = false` skips recording entirely;
//!   `capture_provider_cost_metadata = false` strips provider cost metadata
//!   (cost/cost_details/is_byok) while still recording tokens.

use std::fmt;
use std::sync::Arc;

use serde_json::{json, Map, Value};

use umr_core::registry::{Registry, RegistrySettings};
use umr_gateway::canonical::Usage;
use umr_gateway::usage_sink::{
    CompletedRequest, Completeness as GatewayCompleteness, CompletionStatus, UsageSink,
};
use umr_storage::SqliteUsageStore;
use umr_usage::billing::response_metadata::classify_response_metadata;
use umr_usage::cost::major_units_to_nanos;
use umr_usage::event::{
    is_valid_rfc3339_utc, now_rfc3339_utc, sanitize_metadata_value, BillingSource, Completeness,
    CostConfidence, CostProvenance, IntegrationEvent, UsageEvent,
};
use umr_usage::ingest::fnv1a_hex;
use umr_usage::openrouter::{OpenRouterGenerationLink, OpenRouterStore, OPENROUTER_PROVIDER_ID};
use umr_usage::store::UsageStore;

/// Adapter schema identifier written onto gateway-sourced ledger events.
pub const GATEWAY_SINK_SCHEMA_VERSION: &str = "gateway-usage-sink-v1";

/// Settings snapshot consulted at record time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BridgeSettings {
    /// Master recording switch (`RegistrySettings::record_usage_history`).
    pub record_usage_history: bool,
    /// Whether provider-reported cost metadata may be captured
    /// (`UsageSettings::capture_provider_cost_metadata`).
    pub capture_provider_cost_metadata: bool,
}

impl Default for BridgeSettings {
    fn default() -> Self {
        Self {
            record_usage_history: true,
            capture_provider_cost_metadata: true,
        }
    }
}

impl BridgeSettings {
    /// Derive bridge settings from registry settings.
    pub fn from_registry_settings(settings: &RegistrySettings) -> Self {
        Self {
            record_usage_history: settings.record_usage_history,
            capture_provider_cost_metadata: settings.usage.capture_provider_cost_metadata,
        }
    }

    /// Derive bridge settings from a registry value.
    pub fn from_registry(registry: &Registry) -> Self {
        Self::from_registry_settings(&registry.settings)
    }
}

/// Synchronous gateway sink that persists completed requests into the
/// canonical usage ledger + OpenRouter generation links.
pub struct UsageSinkBridge {
    store: Arc<SqliteUsageStore>,
    settings_provider: Arc<dyn Fn() -> BridgeSettings + Send + Sync>,
    clock: Arc<dyn Fn() -> String + Send + Sync>,
}

impl fmt::Debug for UsageSinkBridge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UsageSinkBridge").finish()
    }
}

impl UsageSinkBridge {
    /// Create a bridge with default settings (recording on, cost metadata on)
    /// and the system UTC clock.
    pub fn new(store: Arc<SqliteUsageStore>) -> Self {
        Self {
            store,
            settings_provider: Arc::new(BridgeSettings::default),
            clock: Arc::new(now_rfc3339_utc),
        }
    }

    /// Inject fixed settings (useful for tests).
    pub fn with_settings(mut self, settings: BridgeSettings) -> Self {
        self.settings_provider = Arc::new(move || settings);
        self
    }

    /// Inject a settings provider evaluated on every recorded request.
    pub fn with_settings_provider<F>(mut self, provider: F) -> Self
    where
        F: Fn() -> BridgeSettings + Send + Sync + 'static,
    {
        self.settings_provider = Arc::new(provider);
        self
    }

    /// Inject a clock provider (RFC3339 UTC timestamps) for tests.
    pub fn with_clock<F>(mut self, clock: F) -> Self
    where
        F: Fn() -> String + Send + Sync + 'static,
    {
        self.clock = Arc::new(clock);
        self
    }

    fn now(&self) -> String {
        (self.clock)()
    }
}

impl UsageSink for UsageSinkBridge {
    fn record(&self, event: &CompletedRequest) {
        let settings = (self.settings_provider)();
        if !settings.record_usage_history {
            return;
        }
        let now = self.now();
        let mapped = map_completed_request(event, settings, &now);

        let envelope = IntegrationEvent::from_usage(
            "gateway",
            GATEWAY_SINK_SCHEMA_VERSION,
            mapped.usage.clone(),
        );
        let _ = self.store.ingest(vec![envelope]);

        if let Some(mut link) = mapped.link {
            // Never downgrade a link that a later generation lookup already
            // enriched; just keep the existing state on duplicate re-record.
            if let Ok(Some(existing)) = self.store.get_generation_link(&link.generation_id) {
                if matches!(existing.lookup_status.as_str(), "enriched" | "linked") {
                    link.lookup_status = existing.lookup_status;
                }
                if link.event_id.is_none() {
                    link.event_id = existing.event_id;
                }
            }
            let _ = self.store.upsert_generation_link(link);
        }
    }
}

struct MappedRequest {
    usage: UsageEvent,
    link: Option<OpenRouterGenerationLink>,
}

fn status_str(status: CompletionStatus) -> &'static str {
    match status {
        CompletionStatus::Success => "success",
        CompletionStatus::UpstreamError => "upstream_error",
        CompletionStatus::Aborted => "aborted",
        CompletionStatus::Interrupted => "interrupted",
    }
}

fn map_completeness(completeness: GatewayCompleteness) -> Completeness {
    match completeness {
        GatewayCompleteness::Complete => Completeness::Complete,
        GatewayCompleteness::Partial => Completeness::Partial,
        GatewayCompleteness::Interrupted => Completeness::Interrupted,
    }
}

fn is_openrouter_request(event: &CompletedRequest) -> bool {
    if event
        .provider
        .as_deref()
        .map(|p| p.eq_ignore_ascii_case(OPENROUTER_PROVIDER_ID))
        .unwrap_or(false)
    {
        return true;
    }
    let Some(usage) = event.usage.as_ref() else {
        return false;
    };
    // OpenCode's own billing block (`opencode.{billing_source,list_cost,allowance}`)
    // also carries a top-level `cost` field — that is not OpenRouter metadata.
    if usage.extra.contains_key("opencode") {
        return false;
    }
    // OpenRouter response usage markers preserved in `Usage.extra`. Only
    // OpenRouter documents numeric `usage.cost` with `cost_details`/`is_byok`
    // (other providers use separate metadata shapes).
    usage.extra.contains_key("cost_details")
        || usage.extra.contains_key("is_byok")
        || usage.extra.contains_key("cost")
}

fn parse_major_value(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(number) => number.as_f64().and_then(major_units_to_nanos),
        _ => None,
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct CostDetails {
    upstream_inference: Option<i64>,
    input: Option<i64>,
    output: Option<i64>,
    request: Option<i64>,
}

fn parse_cost_details(extras: &Map<String, Value>) -> CostDetails {
    let Some(details) = extras.get("cost_details").and_then(Value::as_object) else {
        return CostDetails::default();
    };
    CostDetails {
        upstream_inference: parse_major_value(details.get("upstream_inference_cost")),
        input: parse_major_value(
            details
                .get("upstream_inference_input_cost")
                .or_else(|| details.get("upstream_inference_prompt_cost")),
        ),
        output: parse_major_value(
            details
                .get("upstream_inference_output_cost")
                .or_else(|| details.get("upstream_inference_completions_cost")),
        ),
        request: parse_major_value(details.get("upstream_inference_request_cost")),
    }
}

fn strip_cost_metadata(metadata: &mut Value) {
    let Some(obj) = metadata.as_object_mut() else {
        return;
    };
    for key in [
        "cost",
        "cost_details",
        "is_byok",
        "cache_discount",
        "total_cost",
        "total_cost_usd",
        "cost_total",
    ] {
        obj.remove(key);
    }
    if let Some(opencode) = obj.get_mut("opencode").and_then(Value::as_object_mut) {
        opencode.remove("list_cost");
        opencode.remove("estimated");
    }
}

struct Classification {
    billing_source: BillingSource,
    actual_cost_nanos: Option<i64>,
    estimated_cost_nanos: Option<i64>,
    currency: Option<String>,
    cost_provenance: CostProvenance,
    cost_confidence: CostConfidence,
    allowance_consumption: Option<Value>,
}

impl Default for Classification {
    fn default() -> Self {
        Self {
            billing_source: BillingSource::Unknown,
            actual_cost_nanos: None,
            estimated_cost_nanos: None,
            currency: None,
            cost_provenance: CostProvenance::Unknown,
            cost_confidence: CostConfidence::Unknown,
            allowance_consumption: None,
        }
    }
}

fn classify(
    openrouter: bool,
    usage: Option<&Usage>,
    metadata_for_classifier: &Value,
    settings: BridgeSettings,
) -> Classification {
    if openrouter {
        let Some(usage) = usage else {
            return Classification::default();
        };
        if !settings.capture_provider_cost_metadata {
            return Classification::default();
        }
        let cost_nanos = parse_major_value(usage.extra.get("cost"));
        let details = parse_cost_details(&usage.extra);
        let is_byok = usage.extra.get("is_byok").and_then(Value::as_bool);
        if is_byok == Some(true) {
            let actual = details.upstream_inference.or(cost_nanos);
            let mut out = Classification {
                billing_source: BillingSource::Byok,
                actual_cost_nanos: actual,
                ..Classification::default()
            };
            if actual.is_some() {
                out.currency = Some("USD".to_string());
                out.cost_provenance = CostProvenance::ProviderReportedActual;
                out.cost_confidence = CostConfidence::High;
            }
            return out;
        }
        if let Some(nanos) = cost_nanos {
            return Classification {
                billing_source: BillingSource::PayAsYouGo,
                actual_cost_nanos: Some(nanos),
                currency: Some("USD".to_string()),
                cost_provenance: CostProvenance::ProviderReportedActual,
                cost_confidence: CostConfidence::High,
                ..Classification::default()
            };
        }
        return Classification::default();
    }

    // OpenCode billing metadata (`opencode.{billing_source,list_cost,…}`) is in USD.
    let currency_hint = metadata_for_classifier
        .get("opencode")
        .filter(|v| v.is_object())
        .map(|_| "USD");
    let class = classify_response_metadata(metadata_for_classifier, currency_hint);
    Classification {
        billing_source: class.billing_source,
        actual_cost_nanos: class.actual_cost_nanos,
        estimated_cost_nanos: class.estimated_cost_nanos,
        currency: class.currency,
        cost_provenance: class.cost_provenance,
        cost_confidence: class.cost_confidence,
        allowance_consumption: class.allowance_consumption,
    }
}

/// Build a safe link-side raw JSON object from allow-listed structural fields
/// only (never request bodies, prompts, completions, or secrets).
fn build_link_raw(
    event: &CompletedRequest,
    openrouter: bool,
    capture_cost_metadata: bool,
    details: CostDetails,
) -> Value {
    let mut raw = Map::new();
    raw.insert("status".into(), json!(status_str(event.status)));
    raw.insert("streaming".into(), json!(event.streaming));
    raw.insert("attempts".into(), json!(event.attempts));
    raw.insert("fallback_used".into(), json!(event.fallback_used));
    raw.insert("duration_ms".into(), json!(event.duration_ms));
    raw.insert(
        "ttft_ms".into(),
        event.ttft_ms.map(Value::from).unwrap_or(Value::Null),
    );
    raw.insert(
        "tokens_per_second".into(),
        event
            .tokens_per_second
            .map(Value::from)
            .unwrap_or(Value::Null),
    );
    raw.insert("requested_model".into(), json!(event.requested_model));
    raw.insert(
        "model_id".into(),
        event
            .model_id
            .clone()
            .map(Value::from)
            .unwrap_or(Value::Null),
    );
    raw.insert(
        "response_model".into(),
        event
            .response_model
            .clone()
            .map(Value::from)
            .unwrap_or(Value::Null),
    );
    raw.insert(
        "provider".into(),
        event
            .provider
            .clone()
            .map(Value::from)
            .unwrap_or(Value::Null),
    );
    raw.insert(
        "protocol".into(),
        event
            .protocol
            .clone()
            .map(Value::from)
            .unwrap_or(Value::Null),
    );
    raw.insert(
        "generation_id".into(),
        event
            .generation_id
            .clone()
            .map(Value::from)
            .unwrap_or(Value::Null),
    );
    raw.insert(
        "finish_reason".into(),
        event
            .finish_reason
            .clone()
            .map(Value::from)
            .unwrap_or(Value::Null),
    );
    raw.insert(
        "upstream_provider".into(),
        event
            .upstream_provider
            .clone()
            .map(Value::from)
            .unwrap_or(Value::Null),
    );
    raw.insert(
        "session_id".into(),
        event
            .session_id
            .clone()
            .map(Value::from)
            .unwrap_or(Value::Null),
    );
    raw.insert(
        "agent_id".into(),
        event
            .agent_id
            .clone()
            .map(Value::from)
            .unwrap_or(Value::Null),
    );
    raw.insert(
        "error".into(),
        event.error.clone().map(Value::from).unwrap_or(Value::Null),
    );
    let mut usage_raw = Map::new();
    if let Some(usage) = event.usage.as_ref() {
        usage_raw.insert("prompt_tokens".into(), json!(usage.prompt_tokens));
        usage_raw.insert("completion_tokens".into(), json!(usage.completion_tokens));
        usage_raw.insert("total_tokens".into(), json!(usage.total_tokens));
        usage_raw.insert(
            "reasoning_tokens".into(),
            usage
                .reasoning_tokens
                .map(Value::from)
                .unwrap_or(Value::Null),
        );
        usage_raw.insert(
            "cache_read_tokens".into(),
            usage
                .cache_read_tokens
                .map(Value::from)
                .unwrap_or(Value::Null),
        );
        usage_raw.insert(
            "cache_write_tokens".into(),
            usage
                .cache_write_tokens
                .map(Value::from)
                .unwrap_or(Value::Null),
        );
        // Only fixed allow-listed structural keys from the raw extras are
        // preserved; unknown provider keys are never copied.
        let allow_cost_keys = capture_cost_metadata;
        for key in [
            "cost",
            "cost_details",
            "is_byok",
            "cache_discount",
            "prompt_tokens_details",
            "completion_tokens_details",
            "deferred_tools_details",
            "opencode",
        ] {
            let is_cost_key = matches!(key, "cost" | "cost_details" | "is_byok" | "cache_discount");
            if is_cost_key && !allow_cost_keys {
                continue;
            }
            if let Some(value) = usage.extra.get(key) {
                if !value.is_null() {
                    usage_raw.insert(key.into(), value.clone());
                }
            }
        }
    }
    if openrouter && capture_cost_metadata {
        let mut normalized = Map::new();
        if let Some(v) = details.upstream_inference {
            normalized.insert("upstream_inference_cost_nanos".into(), json!(v));
        }
        if let Some(v) = details.input {
            normalized.insert("upstream_inference_input_cost_nanos".into(), json!(v));
        }
        if let Some(v) = details.output {
            normalized.insert("upstream_inference_output_cost_nanos".into(), json!(v));
        }
        if let Some(v) = details.request {
            normalized.insert("upstream_inference_request_cost_nanos".into(), json!(v));
        }
        if !normalized.is_empty() {
            raw.insert("cost_details_nanos".into(), Value::Object(normalized));
        }
    }
    if !usage_raw.is_empty() {
        raw.insert("usage".into(), Value::Object(usage_raw));
    }
    Value::Object(raw)
}

fn map_completed_request(
    event: &CompletedRequest,
    settings: BridgeSettings,
    now: &str,
) -> MappedRequest {
    let openrouter = is_openrouter_request(event);
    let usage = event.usage.as_ref();

    let occurred_at = if is_valid_rfc3339_utc(&event.occurred_at) {
        event.occurred_at.clone()
    } else {
        now.to_string()
    };

    let generation_id = event
        .generation_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    // Deterministic gateway event idempotency key:
    // `gateway:<generation_id>` when reported, else a fingerprint of the
    // request identity/outcome fields.
    let event_key = match &generation_id {
        Some(gen_id) => format!("gateway:{gen_id}"),
        None => {
            let fingerprint = format!(
                "{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
                occurred_at,
                event.requested_model,
                event.model_id.as_deref().unwrap_or(""),
                event.provider.as_deref().unwrap_or(""),
                status_str(event.status),
                event.duration_ms,
                event.session_id.as_deref().unwrap_or(""),
                event.agent_id.as_deref().unwrap_or(""),
                event.response_model.as_deref().unwrap_or(""),
                event.finish_reason.as_deref().unwrap_or(""),
                usage.map(|u| u.prompt_tokens).unwrap_or(0),
                usage.map(|u| u.completion_tokens).unwrap_or(0),
                usage.map(|u| u.total_tokens).unwrap_or(0),
            );
            format!("gateway:req:{}", fnv1a_hex(&fingerprint))
        }
    };
    let event_id = format!("evt_{}", fnv1a_hex(&event_key));

    let mut metadata_value = usage
        .and_then(|u| serde_json::to_value(u).ok())
        .unwrap_or_else(|| json!({}));
    if !settings.capture_provider_cost_metadata {
        strip_cost_metadata(&mut metadata_value);
    }
    let sanitized_metadata = if usage.is_some() {
        let clean = sanitize_metadata_value(&metadata_value);
        if clean.is_null() {
            None
        } else {
            Some(clean)
        }
    } else {
        None
    };

    let classification = classify(openrouter, usage, &metadata_value, settings);
    let details = usage
        .map(|u| parse_cost_details(&u.extra))
        .unwrap_or_default();
    let is_byok = if openrouter && settings.capture_provider_cost_metadata {
        usage
            .and_then(|u| u.extra.get("is_byok"))
            .and_then(Value::as_bool)
    } else {
        None
    };
    let cost_nanos = if openrouter && settings.capture_provider_cost_metadata {
        usage.and_then(|u| parse_major_value(u.extra.get("cost")))
    } else {
        None
    };
    let cache_discount_nanos = if openrouter && settings.capture_provider_cost_metadata {
        usage
            .and_then(|u| u.extra.get("cache_discount"))
            .and_then(|v| parse_major_value(Some(v)))
    } else {
        None
    };

    let raw_source = build_link_raw(
        event,
        openrouter,
        settings.capture_provider_cost_metadata,
        details,
    );

    let mut usage_event = UsageEvent {
        id: event_id.clone(),
        idempotency_key: Some(event_key.clone()),
        occurred_at: occurred_at.clone(),
        ingested_at: String::new(),
        source: "gateway".to_string(),
        adapter_id: "gateway".to_string(),
        adapter_version: None,
        adapter_schema_version: Some(GATEWAY_SINK_SCHEMA_VERSION.to_string()),
        provider_id: event.provider.clone(),
        provider_endpoint: None,
        model_id: Some(event.requested_model.clone()),
        model_version: None,
        agent_id: event.agent_id.clone(),
        agent_version: None,
        agent_role: None,
        project_id: None,
        cwd: None,
        session_id: event.session_id.clone(),
        parent_session_id: None,
        agent_instance_id: None,
        task_id: None,
        agent_vendor: None,
        agent_application: None,
        model_provider: event.provider.clone(),
        inference_endpoint: event.protocol.clone(),
        model_identifier: event
            .model_id
            .clone()
            .or_else(|| event.response_model.clone()),
        billing_provider: event.provider.clone(),
        input_tokens: usage.map(|u| u64::from(u.prompt_tokens)),
        output_tokens: usage.map(|u| u64::from(u.completion_tokens)),
        reasoning_tokens: usage.and_then(|u| u.reasoning_tokens),
        cache_read_tokens: usage.and_then(|u| u.cache_read_tokens),
        cache_write_tokens: usage.and_then(|u| u.cache_write_tokens),
        request_count: 1,
        duration_ms: Some(event.duration_ms),
        ttft_ms: event.ttft_ms,
        tokens_per_second: event.tokens_per_second,
        actual_cost_nanos: classification.actual_cost_nanos,
        estimated_cost_nanos: classification.estimated_cost_nanos,
        currency: classification.currency.clone(),
        billing_source: classification.billing_source,
        cost_provenance: classification.cost_provenance,
        cost_confidence: classification.cost_confidence,
        allowance_consumption: classification.allowance_consumption,
        usage_metadata_json: sanitized_metadata,
        raw_source_json: Some(raw_source.clone()),
        completeness: map_completeness(event.completeness),
    };
    // Ensure id/ingest fields match what the store will derive.
    usage_event.ingested_at = String::new();

    let should_link = generation_id.is_some() || openrouter;
    let link = if should_link {
        let link_generation_id = generation_id.clone().unwrap_or_else(|| event_key.clone());
        let lookup_status = if generation_id.is_some() {
            "pending"
        } else {
            "missing"
        };
        Some(OpenRouterGenerationLink {
            generation_id: link_generation_id,
            request_id: None,
            parent_generation_id: None,
            event_id: Some(event_id),
            event_idempotency_key: Some(event_key.clone()),
            provider_id: event
                .provider
                .clone()
                .filter(|p| !p.trim().is_empty())
                .unwrap_or_else(|| OPENROUTER_PROVIDER_ID.to_string()),
            requested_model: Some(event.requested_model.clone()),
            resolved_model: event.response_model.clone(),
            upstream_provider: event.upstream_provider.clone(),
            is_byok,
            byok_status: is_byok.map(|byok| {
                if byok {
                    "byok".to_string()
                } else {
                    "credits".to_string()
                }
            }),
            actual_cost_nanos: cost_nanos,
            upstream_inference_cost_nanos: if openrouter && settings.capture_provider_cost_metadata
            {
                details.upstream_inference
            } else {
                None
            },
            upstream_inference_input_cost_nanos: if openrouter
                && settings.capture_provider_cost_metadata
            {
                details.input
            } else {
                None
            },
            upstream_inference_output_cost_nanos: if openrouter
                && settings.capture_provider_cost_metadata
            {
                details.output
            } else {
                None
            },
            upstream_inference_request_cost_nanos: if openrouter
                && settings.capture_provider_cost_metadata
            {
                details.request
            } else {
                None
            },
            cache_discount_nanos,
            estimated_upstream_cost_nanos: None,
            currency: classification.currency.clone(),
            cost_source: if openrouter {
                "gateway_response".to_string()
            } else {
                "unknown".to_string()
            },
            finish_reason: event.finish_reason.clone(),
            status: Some(status_str(event.status).to_string()),
            ttft_ms: event.ttft_ms,
            tokens_per_second: event.tokens_per_second,
            streamed: Some(event.streaming),
            cancelled: Some(matches!(
                event.status,
                CompletionStatus::Aborted | CompletionStatus::Interrupted
            )),
            session_id: event.session_id.clone(),
            raw_generation_json: Some(raw_source),
            first_seen_at: now.to_string(),
            last_synced_at: now.to_string(),
            lookup_status: lookup_status.to_string(),
            ..OpenRouterGenerationLink::default()
        })
    } else {
        None
    };

    MappedRequest {
        usage: usage_event,
        link,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    use umr_gateway::usage_sink::UsageSink;
    use umr_usage::event::{
        BillingSource, Completeness as EventCompleteness, CostConfidence, CostProvenance,
    };
    use umr_usage::openrouter::OpenRouterStore;
    use umr_usage::store::{UsageQuery, UsageStore};

    fn base_request() -> CompletedRequest {
        CompletedRequest {
            requested_model: "openai/gpt-x".to_string(),
            model_id: Some("openai/gpt-x".to_string()),
            provider: Some("openrouter".to_string()),
            protocol: Some("openai-chat-completions".to_string()),
            streaming: false,
            status: CompletionStatus::Success,
            completeness: GatewayCompleteness::Complete,
            usage: None,
            duration_ms: 1200,
            ttft_ms: Some(100),
            tokens_per_second: Some(40.0),
            attempts: 1,
            fallback_used: false,
            session_id: Some("sess-1".to_string()),
            agent_id: Some("pi".to_string()),
            generation_id: Some("gen-abc".to_string()),
            response_model: Some("openai/gpt-x".to_string()),
            finish_reason: Some("stop".to_string()),
            upstream_provider: None,
            occurred_at: "2026-12-20T10:00:00Z".to_string(),
            error: None,
        }
    }

    fn usage_with(extra: &[(&str, Value)]) -> Usage {
        Usage {
            prompt_tokens: 100,
            completion_tokens: 20,
            total_tokens: 120,
            reasoning_tokens: Some(5),
            cache_read_tokens: Some(40),
            cache_write_tokens: Some(8),
            extra: extra
                .iter()
                .map(|(k, v)| ((*k).to_string(), v.clone()))
                .collect(),
        }
    }

    fn bridge_with_store(clock: &'static str) -> (Arc<SqliteUsageStore>, UsageSinkBridge) {
        let store = Arc::new(SqliteUsageStore::memory().expect("memory store"));
        let bridge = UsageSinkBridge::new(Arc::clone(&store)).with_clock(move || clock.to_string());
        (store, bridge)
    }

    #[test]
    fn payg_actual_event_and_pending_link_are_recorded() {
        let (store, bridge) = bridge_with_store("2026-12-20T10:00:05Z");
        let mut req = base_request();
        req.usage = Some(usage_with(&[
            ("cost", json!(0.0123)),
            ("cost_details", json!({"upstream_inference_cost": 0.004})),
            ("is_byok", json!(false)),
            (
                "deferred_tools_details",
                json!({"turns": 2, "prompt_tokens": 90, "completion_tokens": 15, "total_tokens": 105}),
            ),
        ]));
        bridge.record(&req);

        let events = store.query_events(&UsageQuery::default()).unwrap();
        assert_eq!(events.len(), 1);
        let ev = &events[0];
        assert_eq!(ev.source, "gateway");
        assert_eq!(ev.adapter_id, "gateway");
        assert_eq!(
            ev.adapter_schema_version.as_deref(),
            Some(GATEWAY_SINK_SCHEMA_VERSION)
        );
        assert_eq!(ev.provider_id.as_deref(), Some("openrouter"));
        assert_eq!(ev.model_id.as_deref(), Some("openai/gpt-x"));
        assert_eq!(ev.model_identifier.as_deref(), Some("openai/gpt-x"));
        assert_eq!(ev.session_id.as_deref(), Some("sess-1"));
        assert_eq!(ev.agent_id.as_deref(), Some("pi"));
        assert_eq!(ev.input_tokens, Some(100));
        assert_eq!(ev.output_tokens, Some(20));
        assert_eq!(ev.reasoning_tokens, Some(5));
        assert_eq!(ev.cache_read_tokens, Some(40));
        assert_eq!(ev.cache_write_tokens, Some(8));
        assert_eq!(ev.request_count, 1);
        assert_eq!(ev.duration_ms, Some(1200));
        assert_eq!(ev.ttft_ms, Some(100));
        assert_eq!(ev.tokens_per_second, Some(40.0));
        assert_eq!(ev.actual_cost_nanos, Some(12_300_000));
        assert_eq!(ev.currency.as_deref(), Some("USD"));
        assert_eq!(ev.billing_source, BillingSource::PayAsYouGo);
        assert_eq!(ev.cost_provenance, CostProvenance::ProviderReportedActual);
        assert_eq!(ev.cost_confidence, CostConfidence::High);
        assert_eq!(ev.completeness, EventCompleteness::Complete);
        assert_eq!(ev.idempotency_key.as_deref(), Some("gateway:gen-abc"));
        // Sanitized metadata keeps the numeric cost + token anchors, but no
        // secret/prompt content.
        let meta = ev.usage_metadata_json.as_ref().expect("usage metadata");
        assert_eq!(meta["cost"], json!(0.0123));
        let text = meta.to_string();
        assert!(!text.contains("authorization"));
        assert!(!text.contains("prompt_canary"));

        let link = store
            .get_generation_link("gen-abc")
            .unwrap()
            .expect("generation link");
        assert_eq!(link.event_id.as_deref(), Some(ev.id.as_str()));
        assert_eq!(
            link.event_idempotency_key.as_deref(),
            Some("gateway:gen-abc")
        );
        assert_eq!(link.lookup_status, "pending");
        assert_eq!(link.cost_source, "gateway_response");
        assert_eq!(link.provider_id, "openrouter");
        assert_eq!(link.requested_model.as_deref(), Some("openai/gpt-x"));
        assert_eq!(link.resolved_model.as_deref(), Some("openai/gpt-x"));
        assert_eq!(link.finish_reason.as_deref(), Some("stop"));
        assert_eq!(link.actual_cost_nanos, Some(12_300_000));
        assert_eq!(link.upstream_inference_cost_nanos, Some(4_000_000));
        assert_eq!(link.is_byok, Some(false));
        assert_eq!(link.byok_status.as_deref(), Some("credits"));
        assert_eq!(link.currency.as_deref(), Some("USD"));
        assert_eq!(link.streamed, Some(false));
        assert_eq!(link.cancelled, Some(false));
        assert_eq!(link.session_id.as_deref(), Some("sess-1"));
        assert_eq!(link.first_seen_at, "2026-12-20T10:00:05Z");
        assert_eq!(link.last_synced_at, "2026-12-20T10:00:05Z");
        let raw = link.raw_generation_json.as_ref().expect("safe raw");
        assert_eq!(raw["usage"]["cost"], json!(0.0123));
        assert_eq!(raw["usage"]["is_byok"], json!(false));
        assert_eq!(
            raw["usage"]["cost_details"]["upstream_inference_cost"],
            json!(0.004)
        );
        assert_eq!(raw["usage"]["deferred_tools_details"]["turns"], json!(2));
        assert_eq!(
            raw["cost_details_nanos"]["upstream_inference_cost_nanos"],
            json!(4_000_000)
        );
    }

    #[test]
    fn explicit_zero_cost_is_actual_zero_high_confidence() {
        let (store, bridge) = bridge_with_store("2026-12-20T10:00:05Z");
        let mut req = base_request();
        req.usage = Some(usage_with(&[("cost", json!(0))]));
        bridge.record(&req);
        let events = store.query_events(&UsageQuery::default()).unwrap();
        assert_eq!(events.len(), 1);
        let ev = &events[0];
        assert_eq!(ev.actual_cost_nanos, Some(0));
        assert_eq!(ev.currency.as_deref(), Some("USD"));
        assert_eq!(ev.billing_source, BillingSource::PayAsYouGo);
        assert_eq!(ev.cost_provenance, CostProvenance::ProviderReportedActual);
        assert_eq!(ev.cost_confidence, CostConfidence::High);
    }

    #[test]
    fn opencode_go_allowance_event_is_not_openrouter_payg() {
        let (store, bridge) = bridge_with_store("2026-12-30T10:00:05Z");
        let mut req = base_request();
        req.provider = Some("opencode-go".to_string());
        req.requested_model = "deepseek-v4.1-flash".to_string();
        req.model_id = Some("deepseek-v4.1-flash".to_string());
        req.generation_id = None;
        req.usage = Some(usage_with(&[
            ("cost", json!(0)),
            (
                "opencode",
                json!({
                    "allowance": 0.00002953,
                    "billing_source": "go",
                    "list_cost": 0.00004922,
                    "tokens": {"cache_read": 256, "input": 211, "output": 28, "reasoning": 25}
                }),
            ),
        ]));
        bridge.record(&req);
        let events = store.query_events(&UsageQuery::default()).unwrap();
        assert_eq!(events.len(), 1);
        let ev = &events[0];
        assert_eq!(ev.billing_source, BillingSource::SubscriptionAllowance);
        assert_eq!(ev.actual_cost_nanos, None);
        assert_eq!(ev.estimated_cost_nanos, Some(49_220));
        assert_eq!(ev.currency.as_deref(), Some("USD"));
        assert_eq!(ev.cost_provenance, CostProvenance::CatalogEstimate);
        assert!(
            ev.allowance_consumption.is_some(),
            "allowance consumption should be recorded from opencode metadata"
        );
    }

    #[test]
    fn absent_cost_stays_null_unknown_and_never_zero() {
        let (store, bridge) = bridge_with_store("2026-12-20T10:00:05Z");
        let mut req = base_request();
        req.usage = Some(usage_with(&[]));
        bridge.record(&req);
        let events = store.query_events(&UsageQuery::default()).unwrap();
        assert_eq!(events.len(), 1);
        let ev = &events[0];
        assert_eq!(ev.actual_cost_nanos, None);
        assert_eq!(ev.estimated_cost_nanos, None);
        assert_eq!(ev.currency, None);
        assert_eq!(ev.billing_source, BillingSource::Unknown);
        assert_eq!(ev.cost_provenance, CostProvenance::Unknown);
        assert_eq!(ev.cost_confidence, CostConfidence::Unknown);
        assert_eq!(ev.input_tokens, Some(100));
        assert_eq!(ev.output_tokens, Some(20));
        let link = store
            .get_generation_link("gen-abc")
            .unwrap()
            .expect("generation link");
        assert_eq!(link.actual_cost_nanos, None);
        assert_eq!(link.upstream_inference_cost_nanos, None);
        assert_eq!(link.is_byok, None);
        assert_eq!(link.byok_status, None);
        assert_eq!(link.lookup_status, "pending");
    }

    #[test]
    fn byok_keeps_upstream_cost_and_router_charge_separate() {
        let (store, bridge) = bridge_with_store("2026-12-20T10:00:05Z");
        let mut req = base_request();
        req.usage = Some(usage_with(&[
            ("cost", json!(0.01)),
            (
                "cost_details",
                json!({
                    "upstream_inference_cost": 0.004,
                    "upstream_inference_input_cost": 0.002,
                    "upstream_inference_output_cost": 0.0015,
                    "upstream_inference_request_cost": 0.0005
                }),
            ),
            ("is_byok", json!(true)),
        ]));
        bridge.record(&req);

        let events = store.query_events(&UsageQuery::default()).unwrap();
        assert_eq!(events.len(), 1);
        let ev = &events[0];
        assert_eq!(ev.billing_source, BillingSource::Byok);
        assert_eq!(ev.actual_cost_nanos, Some(4_000_000));
        assert_eq!(ev.currency.as_deref(), Some("USD"));
        assert_eq!(ev.cost_provenance, CostProvenance::ProviderReportedActual);
        assert_eq!(ev.cost_confidence, CostConfidence::High);

        let link = store
            .get_generation_link("gen-abc")
            .unwrap()
            .expect("generation link");
        assert_eq!(link.is_byok, Some(true));
        assert_eq!(link.byok_status.as_deref(), Some("byok"));
        assert_eq!(link.actual_cost_nanos, Some(10_000_000));
        assert_eq!(link.upstream_inference_cost_nanos, Some(4_000_000));
        assert_eq!(link.upstream_inference_input_cost_nanos, Some(2_000_000));
        assert_eq!(link.upstream_inference_output_cost_nanos, Some(1_500_000));
        assert_eq!(link.upstream_inference_request_cost_nanos, Some(500_000));
    }

    #[test]
    fn duplicate_record_is_idempotent_and_does_not_downgrade_enriched_link() {
        let (store, bridge) = bridge_with_store("2026-12-20T10:00:05Z");
        let mut req = base_request();
        req.usage = Some(usage_with(&[("cost", json!(0.01))]));
        bridge.record(&req);
        bridge.record(&req);
        let events = store.query_events(&UsageQuery::default()).unwrap();
        assert_eq!(events.len(), 1);
        let links = store.list_generation_links(None, 10).unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].lookup_status, "pending");

        // Simulate OR-3 enrichment; a later duplicate gateway record must not
        // reset the status back to pending.
        let mut enriched = links[0].clone();
        enriched.lookup_status = "enriched".to_string();
        enriched.upstream_provider = Some("OpenAI".to_string());
        store.upsert_generation_link(enriched).unwrap();
        bridge.record(&req);
        let link = store.get_generation_link("gen-abc").unwrap().unwrap();
        assert_eq!(link.lookup_status, "enriched");
        assert_eq!(link.upstream_provider.as_deref(), Some("OpenAI"));
        assert_eq!(store.query_events(&UsageQuery::default()).unwrap().len(), 1);
    }

    #[test]
    fn settings_switches_skip_recording_and_strip_cost_metadata() {
        let store = Arc::new(SqliteUsageStore::memory().unwrap());
        let record_flag = Arc::new(AtomicBool::new(false));
        let cost_flag = Arc::new(AtomicBool::new(true));
        let rf = Arc::clone(&record_flag);
        let cf = Arc::clone(&cost_flag);
        let bridge = UsageSinkBridge::new(Arc::clone(&store)).with_settings_provider(move || {
            BridgeSettings {
                record_usage_history: rf.load(Ordering::SeqCst),
                capture_provider_cost_metadata: cf.load(Ordering::SeqCst),
            }
        });

        let mut req = base_request();
        req.usage = Some(usage_with(&[
            ("cost", json!(0.02)),
            ("is_byok", json!(false)),
            ("cost_details", json!({"upstream_inference_cost": 0.004})),
        ]));
        bridge.record(&req);
        assert!(store
            .query_events(&UsageQuery::default())
            .unwrap()
            .is_empty());
        assert!(store.list_generation_links(None, 10).unwrap().is_empty());

        record_flag.store(true, Ordering::SeqCst);
        cost_flag.store(false, Ordering::SeqCst);
        bridge.record(&req);
        let events = store.query_events(&UsageQuery::default()).unwrap();
        assert_eq!(events.len(), 1);
        let ev = &events[0];
        // Tokens still captured, provider cost metadata stripped.
        assert_eq!(ev.input_tokens, Some(100));
        assert_eq!(ev.output_tokens, Some(20));
        assert_eq!(ev.actual_cost_nanos, None);
        assert_eq!(ev.billing_source, BillingSource::Unknown);
        assert_eq!(ev.cost_provenance, CostProvenance::Unknown);
        let meta = ev.usage_metadata_json.as_ref().unwrap();
        assert!(meta.get("cost").is_none());
        assert!(meta.get("cost_details").is_none());
        assert!(meta.get("is_byok").is_none());
        let link = store.get_generation_link("gen-abc").unwrap().unwrap();
        assert_eq!(link.actual_cost_nanos, None);
        assert_eq!(link.upstream_inference_cost_nanos, None);
        assert_eq!(link.is_byok, None);
        assert_eq!(link.byok_status, None);
        let raw = link.raw_generation_json.as_ref().unwrap();
        assert!(raw["usage"].get("cost").is_none());
        assert!(raw["usage"].get("is_byok").is_none());
        assert!(raw.get("cost_details_nanos").is_none());
    }

    #[test]
    fn aborted_no_usage_stays_null_and_non_openrouter_without_generation_has_no_link() {
        let (store, bridge) = bridge_with_store("2026-12-20T10:00:05Z");
        let mut aborted = base_request();
        aborted.generation_id = None;
        aborted.status = CompletionStatus::Aborted;
        aborted.completeness = GatewayCompleteness::Interrupted;
        aborted.usage = None;
        aborted.error = Some("client disconnected".to_string());
        bridge.record(&aborted);
        let events = store.query_events(&UsageQuery::default()).unwrap();
        assert_eq!(events.len(), 1);
        let ev = &events[0];
        assert!(ev
            .idempotency_key
            .as_deref()
            .unwrap()
            .starts_with("gateway:req:"));
        assert_eq!(ev.input_tokens, None);
        assert_eq!(ev.output_tokens, None);
        assert_eq!(ev.actual_cost_nanos, None);
        assert_eq!(ev.completeness, EventCompleteness::Interrupted);
        assert_eq!(ev.billing_source, BillingSource::Unknown);
        // OpenRouter detected but no generation id: synthetic link marked missing.
        let links = store.list_generation_links(None, 10).unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].lookup_status, "missing");
        assert_eq!(links[0].cancelled, Some(true));
        assert!(links[0].generation_id.starts_with("gateway:req:"));

        // Non-OpenRouter event without a generation id creates no link.
        let (store2, bridge2) = bridge_with_store("2026-12-20T10:00:05Z");
        let mut other = base_request();
        other.provider = Some("openai".to_string());
        other.generation_id = None;
        other.status = CompletionStatus::UpstreamError;
        other.completeness = GatewayCompleteness::Partial;
        other.error = Some("upstream 502".to_string());
        bridge2.record(&other);
        assert_eq!(
            store2.query_events(&UsageQuery::default()).unwrap().len(),
            1
        );
        assert!(store2.list_generation_links(None, 10).unwrap().is_empty());

        // A non-OpenRouter event that does report a generation id still links
        // pending for later lookup.
        let mut other_gen = base_request();
        other_gen.provider = Some("openai".to_string());
        other_gen.generation_id = Some("gen-other".to_string());
        bridge2.record(&other_gen);
        let link = store2.get_generation_link("gen-other").unwrap().unwrap();
        assert_eq!(link.lookup_status, "pending");
        assert_eq!(link.provider_id, "openai");
    }
}
