//! OpenRouter generation lookup / backfill (OR-3.1/3.2).
//!
//! Given a known generation id (from a gateway-captured link, a user-pasted id,
//! or the experimental bounded analytics `generation_id` enumeration) this
//! module calls `GET /generation?id=…` and:
//!
//! * **enriches an existing linked event** (provenance/confidence/cost only;
//!   tokens are never changed by ingestion and no duplicate event is created);
//! * **creates one canonical `UsageEvent`** with `source = "openrouter-api"`,
//!   `adapter_id = "openrouter"`, keyed `gateway:<generation_id>` so a later
//!   gateway capture dedupes rather than duplicating — plus an
//!   `openrouter_generation_links` row (`lookup_status = "enriched"`);
//! * records `pending` / `missing` / `error` link states on retryable errors,
//!   404s and malformed bodies without fabricating events, so a later retry
//!   succeeds idempotently.
//!
//! Mapping of the generation object (doc 17 §4, nullable everywhere):
//! `provider_name` -> upstream provider, `provider_responses[]` preserved as
//! structured attempts/fallbacks JSON, `tokens_prompt`/`tokens_completion` ->
//! input/output tokens, `native_tokens_cached` -> cache-read,
//! `native_tokens_reasoning` -> reasoning, `total_cost`/`usage` -> credits
//! charge (actual for PAYG), `upstream_inference_cost` (BYOK-only, explicit)
//! and split `upstream_inference_*_cost` lines kept separate (never summed),
//! `cache_discount`, `latency`/`generation_time`/`moderation_latency` (seconds
//! -> milliseconds), `finish_reason`/`native_finish_reason`, `session_id`,
//! `request_id`, `parent_generation_id` and `deferred_tools_details` (with an
//! explicit final-turn token-scope caveat).
//!
//! The experimental analytics `generation_id` enumeration helper is disabled
//! unless the caller passes `feature_enabled = true`; it validates a raw-path
//! range of at most 31 days and marks its report `Experimental` (coverage is
//! not guaranteed and truncated responses are surfaced as warnings).

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::billing::openrouter::{
    OpenRouterAnalyticsQueryMetadata, OpenRouterAnalyticsQueryRequest, OpenRouterApiError,
    OpenRouterClient, OpenRouterCredential, OpenRouterGeneration,
};
use crate::cost::major_units_to_nanos;
use crate::event::{
    is_valid_rfc3339_utc, BillingSource, Completeness, CostConfidence, CostProvenance,
    IntegrationEvent, UsageEvent,
};
use crate::ingest::fnv1a_hex;
use crate::openrouter::util::{
    date_prefix, date_to_day, is_valid_date, secs_to_ms, ANALYTICS_RAW_MAX_RANGE_SECS,
};
use crate::openrouter::{
    OpenRouterGenerationLink, OpenRouterServiceError, OpenRouterServiceResult, OpenRouterStore,
    OPENROUTER_PROVIDER_ID,
};
use crate::store::{UsageQuery, UsageStore};

/// Value written to `UsageEvent.source` for events created by billing-API
/// generation lookup.
pub const OPENROUTER_API_SOURCE: &str = "openrouter-api";
/// Adapter id written on backfill-created events.
pub const OPENROUTER_ADAPTER_ID: &str = "openrouter";
/// Adapter schema version for generation-backfill events.
pub const OPENROUTER_BACKFILL_SCHEMA_VERSION: &str = "openrouter-generation-backfill-v1";
/// Explicit label for the experimental enumeration surface.
pub const EXPERIMENTAL_ENUMERATION_STATUS: &str = "Experimental";

/// Outcome for one generation lookup/backfill call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BackfillOutcome {
    /// A new canonical event was created from the generation object.
    Created,
    /// An existing linked event was enriched (or already enriched) and the
    /// link updated to `lookup_status = enriched`.
    Enriched,
    /// Provider returned 404; link marked `missing`, no event fabricated.
    #[default]
    Missing,
    /// Retryable failure (429/5xx/transport); link kept/created as `pending`.
    Pending,
    /// Non-retryable parse/client failure; link marked `error`.
    Error,
}

/// Typed report returned by lookup/backfill operations.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct BackfillReport {
    pub generation_id: String,
    pub outcome: BackfillOutcome,
    pub lookup_status: String,
    pub event_id: Option<String>,
    pub event_idempotency_key: Option<String>,
    pub created_event: bool,
    pub enriched_event: bool,
    pub updated_link: bool,
    pub request_id: Option<String>,
    pub parent_generation_id: Option<String>,
    pub provider_name: Option<String>,
    pub upstream_provider: Option<String>,
    pub upstream_endpoint_id: Option<String>,
    pub resolved_model: Option<String>,
    pub is_byok: Option<bool>,
    pub actual_cost_nanos: Option<i64>,
    pub upstream_inference_cost_nanos: Option<i64>,
    pub currency: Option<String>,
    pub latency_ms: Option<u64>,
    pub generation_time_ms: Option<u64>,
    pub finish_reason: Option<String>,
    pub provider_responses_count: usize,
    pub deferred_tools_turns: Option<u64>,
    pub token_caveat: Option<String>,
    pub last_synced_at: String,
    /// Fixed safe message for missing/pending/error states (never key material
    /// or raw response bodies).
    pub message: Option<String>,
}

/// Report for the experimental bounded analytics `generation_id` enumeration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ExperimentalEnumerationReport {
    /// Always `"Experimental"`; coverage is not guaranteed.
    pub status: String,
    pub truncated: bool,
    pub generation_ids_found: usize,
    pub attempted: usize,
    pub reports: Vec<BackfillReport>,
    pub query_metadata: OpenRouterAnalyticsQueryMetadata,
    pub warnings: Vec<String>,
}

/// Generation lookup/backfill service over a mockable client and store.
pub struct OpenRouterGenerationBackfill<'a, S: OpenRouterStore + UsageStore + ?Sized> {
    client: &'a OpenRouterClient,
    store: &'a S,
}

impl<'a, S: OpenRouterStore + UsageStore + ?Sized> OpenRouterGenerationBackfill<'a, S> {
    pub fn new(client: &'a OpenRouterClient, store: &'a S) -> Self {
        Self { client, store }
    }

    /// Lookup a generation id and apply it to the store idempotently.
    pub fn lookup_and_apply(
        &self,
        credential: &OpenRouterCredential,
        generation_id: &str,
        now: &str,
    ) -> OpenRouterServiceResult<BackfillReport> {
        let id = generation_id.trim();
        if id.is_empty() {
            return Err(OpenRouterServiceError::Validation(
                "generation id must not be empty".to_string(),
            ));
        }
        if !is_valid_rfc3339_utc(now) {
            return Err(OpenRouterServiceError::Validation(
                "now must be an RFC3339 UTC timestamp".to_string(),
            ));
        }
        let existing = self.store.get_generation_link(id)?;

        let generation = match self.client.get_generation(credential, id) {
            Ok(generation) => generation,
            Err(err) => return self.handle_lookup_error(id, existing, err, now),
        };

        // Link exists with a linked gateway event -> enrich only.
        if let Some(mut link) = existing.clone() {
            if link.event_id.is_some() || link.event_idempotency_key.is_some() {
                let (event_id, event_key) = self.resolve_linked_event(&link);
                let event = self.build_event(&generation, id, &event_key, &event_id, now);
                let stored = self.store.ingest(vec![IntegrationEvent::from_usage(
                    OPENROUTER_ADAPTER_ID,
                    OPENROUTER_BACKFILL_SCHEMA_VERSION,
                    event,
                )])?;
                let updated_link =
                    apply_generation_to_link(&generation, id, Some(link), now, "enriched");
                link = updated_link;
                link.event_id = Some(event_id.clone());
                link.event_idempotency_key = Some(event_key.clone());
                self.store.upsert_generation_link(link.clone())?;
                let mut report = self.report_from_link(&link, now);
                report.outcome = BackfillOutcome::Enriched;
                report.created_event = stored.inserted > 0;
                report.enriched_event = stored.updated > 0;
                report.updated_link = true;
                return Ok(report);
            }
        }

        // No linked event (new id or lookup-only placeholder): create one
        // canonical event keyed `gateway:<generation_id>` so a later gateway
        // capture dedupes instead of duplicating.
        let event_key = format!("gateway:{id}");
        let event_id = format!("evt_{}", fnv1a_hex(&event_key));
        let event = self.build_event(&generation, id, &event_key, &event_id, now);
        let stored = self.store.ingest(vec![IntegrationEvent::from_usage(
            OPENROUTER_ADAPTER_ID,
            OPENROUTER_BACKFILL_SCHEMA_VERSION,
            event,
        )])?;
        let mut link = apply_generation_to_link(&generation, id, existing, now, "enriched");
        link.event_id = Some(event_id.clone());
        link.event_idempotency_key = Some(event_key.clone());
        self.store.upsert_generation_link(link.clone())?;
        let mut report = self.report_from_link(&link, now);
        report.outcome = BackfillOutcome::Created;
        report.created_event = stored.inserted > 0;
        report.enriched_event = stored.updated > 0;
        report.updated_link = true;
        Ok(report)
    }

    /// Retry unresolved links (`pending`, `error`, `missing`) up to `limit`.
    pub fn retry_unresolved(
        &self,
        credential: &OpenRouterCredential,
        limit: usize,
        now: &str,
    ) -> OpenRouterServiceResult<Vec<BackfillReport>> {
        let cap = if limit == 0 { 100 } else { limit };
        let links = self.store.list_generation_links(None, 10_000)?;
        let mut out = Vec::new();
        for link in links {
            if out.len() >= cap {
                break;
            }
            if matches!(link.lookup_status.as_str(), "pending" | "error" | "missing") {
                out.push(self.lookup_and_apply(credential, &link.generation_id, now)?);
            }
        }
        Ok(out)
    }

    /// Experimental bounded enumeration of generation ids through
    /// `POST /analytics/query` using the `generation_id` dimension. Disabled
    /// unless `feature_enabled = true`; requires an explicit `time_range` of
    /// at most 31 days (raw path limit) and at least one non-empty generation
    /// id. Response truncation is surfaced as an explicit warning.
    pub fn enumerate_experimental(
        &self,
        credential: &OpenRouterCredential,
        request: &OpenRouterAnalyticsQueryRequest,
        feature_enabled: bool,
        max_generations: usize,
        now: &str,
    ) -> OpenRouterServiceResult<ExperimentalEnumerationReport> {
        if !feature_enabled {
            return Err(OpenRouterServiceError::Unsupported(
                "experimental analytics generation_id enumeration is disabled (feature flag not enabled)"
                    .to_string(),
            ));
        }
        if !is_valid_rfc3339_utc(now) {
            return Err(OpenRouterServiceError::Validation(
                "now must be an RFC3339 UTC timestamp".to_string(),
            ));
        }
        if !request
            .dimensions
            .iter()
            .any(|dim| dim.trim() == "generation_id")
        {
            return Err(OpenRouterServiceError::Validation(
                "experimental enumeration query must include the generation_id dimension"
                    .to_string(),
            ));
        }
        let range = request.time_range.as_ref().ok_or_else(|| {
            OpenRouterServiceError::Validation(
                "experimental enumeration requires an explicit time_range (start/end RFC3339 UTC)"
                    .to_string(),
            )
        })?;
        let start = range.start.as_deref().ok_or_else(|| {
            OpenRouterServiceError::Validation("time_range.start is required".to_string())
        })?;
        let end = range.end.as_deref().ok_or_else(|| {
            OpenRouterServiceError::Validation("time_range.end is required".to_string())
        })?;
        let start_secs = crate::event::parse_rfc3339_utc_epoch_secs(start).ok_or_else(|| {
            OpenRouterServiceError::Validation(
                "time_range.start must be an RFC3339 UTC timestamp".to_string(),
            )
        })?;
        let end_secs = crate::event::parse_rfc3339_utc_epoch_secs(end).ok_or_else(|| {
            OpenRouterServiceError::Validation(
                "time_range.end must be an RFC3339 UTC timestamp".to_string(),
            )
        })?;
        if end_secs < start_secs {
            return Err(OpenRouterServiceError::Validation(
                "time_range.end must not be before time_range.start".to_string(),
            ));
        }
        if end_secs - start_secs > ANALYTICS_RAW_MAX_RANGE_SECS {
            return Err(OpenRouterServiceError::Validation(
                "experimental raw-path analytics range must be <= 31 days".to_string(),
            ));
        }

        let response = self
            .client
            .query_analytics(credential, request)
            .map_err(OpenRouterServiceError::from_api)?;
        let truncated = response.is_truncated().unwrap_or(false);
        let cap = if max_generations == 0 {
            100
        } else {
            max_generations.min(1000)
        };
        let mut ids: Vec<String> = Vec::new();
        for row in &response.data {
            if let Some(id) = row
                .text("generation_id")
                .or_else(|| {
                    row.fields
                        .iter()
                        .find(|(key, _)| key.starts_with("generation_id__"))
                        .and_then(|(_, value)| value.as_str().map(str::to_string))
                })
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
            {
                if !ids.contains(&id) {
                    ids.push(id);
                }
                if ids.len() >= cap {
                    break;
                }
            }
        }
        let found = ids.len();
        let mut reports = Vec::with_capacity(found);
        let mut warnings = Vec::new();
        if truncated {
            warnings.push(
                "analytics response metadata.truncated=true: generation enumeration is partial"
                    .to_string(),
            );
        }
        for id in ids {
            reports.push(self.lookup_and_apply(credential, &id, now)?);
        }
        Ok(ExperimentalEnumerationReport {
            status: EXPERIMENTAL_ENUMERATION_STATUS.to_string(),
            truncated,
            generation_ids_found: found,
            attempted: reports.len(),
            reports,
            query_metadata: response.metadata,
            warnings,
        })
    }

    fn handle_lookup_error(
        &self,
        id: &str,
        existing: Option<OpenRouterGenerationLink>,
        err: OpenRouterApiError,
        now: &str,
    ) -> OpenRouterServiceResult<BackfillReport> {
        match &err {
            OpenRouterApiError::Unauthorized { .. }
            | OpenRouterApiError::InsufficientScope { .. } => {
                Err(OpenRouterServiceError::from_api(err))
            }
            OpenRouterApiError::Config(_) => Err(OpenRouterServiceError::from_api(err)),
            OpenRouterApiError::Unsupported(_) => Err(OpenRouterServiceError::from_api(err)),
            _ => {
                let (status, outcome, created) = match &err {
                    OpenRouterApiError::NotFound { .. } => {
                        ("missing", BackfillOutcome::Missing, existing.is_none())
                    }
                    e if e.is_retryable() => {
                        ("pending", BackfillOutcome::Pending, existing.is_none())
                    }
                    _ => ("error", BackfillOutcome::Error, existing.is_none()),
                };
                let link = placeholder_link(id, existing, status, now);
                self.store.upsert_generation_link(link.clone())?;
                let mut report = self.report_from_link(&link, now);
                report.outcome = outcome;
                report.created_event = false;
                report.enriched_event = false;
                report.updated_link = true;
                report.message = Some(err.to_string());
                let _ = created;
                Ok(report)
            }
        }
    }

    fn resolve_linked_event(&self, link: &OpenRouterGenerationLink) -> (String, String) {
        if let Some(key) = link
            .event_idempotency_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let event_id = link
                .event_id
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("evt_{}", fnv1a_hex(key)));
            return (event_id, key.to_string());
        }
        if let Some(event_id) = link.event_id.as_deref() {
            // Fall back to scanning events for the linked id (the store has no
            // direct get-by-id method; OR-2.3 always populates the key, so
            // this is a defensive path for legacy/partial rows).
            if let Ok(events) = self.store.query_events(&UsageQuery {
                limit: 10_000,
                ..UsageQuery::default()
            }) {
                if let Some(event) = events.into_iter().find(|ev| ev.id == event_id) {
                    let key = event
                        .idempotency_key
                        .filter(|k| !k.trim().is_empty())
                        .unwrap_or_else(|| event.id.clone());
                    return (event.id, key);
                }
            }
            return (event_id.to_string(), format!("gateway:{event_id}"));
        }
        let key = format!("gateway:{}", link.generation_id);
        (format!("evt_{}", fnv1a_hex(&key)), key)
    }

    fn build_event(
        &self,
        generation: &OpenRouterGeneration,
        generation_id: &str,
        event_key: &str,
        event_id: &str,
        now: &str,
    ) -> UsageEvent {
        let costs = DerivedCosts::from_generation(generation);
        let occurred_at = generation
            .created_at
            .as_deref()
            .filter(|ts| is_valid_rfc3339_utc(ts))
            .map(str::to_string)
            .unwrap_or_else(|| now.to_string());
        let input_tokens = generation.tokens_prompt.or(generation.native_tokens_prompt);
        let output_tokens = generation
            .tokens_completion
            .or(generation.native_tokens_completion);
        let complete = generation.created_at.is_some()
            && generation.model.is_some()
            && (costs.event_actual.is_some() || generation.is_byok.is_some());
        let duration_ms =
            secs_to_ms(generation.generation_time).or_else(|| secs_to_ms(generation.latency));
        let metadata = build_event_metadata(generation, generation_id);
        UsageEvent {
            id: event_id.to_string(),
            idempotency_key: Some(event_key.to_string()),
            occurred_at,
            ingested_at: String::new(),
            source: OPENROUTER_API_SOURCE.to_string(),
            adapter_id: OPENROUTER_ADAPTER_ID.to_string(),
            adapter_version: None,
            adapter_schema_version: Some(OPENROUTER_BACKFILL_SCHEMA_VERSION.to_string()),
            provider_id: Some(OPENROUTER_PROVIDER_ID.to_string()),
            provider_endpoint: None,
            model_id: generation.model.clone(),
            model_version: None,
            agent_id: None,
            agent_version: None,
            agent_role: None,
            project_id: None,
            cwd: None,
            session_id: generation.session_id.clone(),
            parent_session_id: None,
            agent_instance_id: None,
            task_id: None,
            agent_vendor: None,
            agent_application: None,
            model_provider: Some(OPENROUTER_PROVIDER_ID.to_string()),
            inference_endpoint: None,
            model_identifier: generation.model.clone(),
            billing_provider: Some(OPENROUTER_PROVIDER_ID.to_string()),
            input_tokens,
            output_tokens,
            reasoning_tokens: generation.native_tokens_reasoning,
            cache_read_tokens: generation.native_tokens_cached,
            cache_write_tokens: None,
            request_count: 1,
            duration_ms,
            ttft_ms: None,
            tokens_per_second: None,
            actual_cost_nanos: costs.event_actual,
            estimated_cost_nanos: None,
            currency: costs.currency.clone(),
            billing_source: costs.billing_source,
            cost_provenance: costs.provenance,
            cost_confidence: costs.confidence,
            allowance_consumption: None,
            usage_metadata_json: metadata,
            raw_source_json: build_safe_generation_json(generation, generation_id),
            completeness: if complete {
                Completeness::Complete
            } else {
                Completeness::Partial
            },
        }
    }

    fn report_from_link(&self, link: &OpenRouterGenerationLink, now: &str) -> BackfillReport {
        BackfillReport {
            generation_id: link.generation_id.clone(),
            outcome: BackfillOutcome::Missing,
            lookup_status: link.lookup_status.clone(),
            event_id: link.event_id.clone(),
            event_idempotency_key: link.event_idempotency_key.clone(),
            created_event: false,
            enriched_event: false,
            updated_link: false,
            request_id: link.request_id.clone(),
            parent_generation_id: link.parent_generation_id.clone(),
            provider_name: link.upstream_provider.clone(),
            upstream_provider: link.upstream_provider.clone(),
            upstream_endpoint_id: link.upstream_endpoint_id.clone(),
            resolved_model: link.resolved_model.clone(),
            is_byok: link.is_byok,
            actual_cost_nanos: link.actual_cost_nanos,
            upstream_inference_cost_nanos: link.upstream_inference_cost_nanos,
            currency: link.currency.clone(),
            latency_ms: link.latency_ms,
            generation_time_ms: link.generation_time_ms,
            finish_reason: link.finish_reason.clone(),
            provider_responses_count: link
                .provider_responses_json
                .as_ref()
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0),
            deferred_tools_turns: link
                .raw_generation_json
                .as_ref()
                .and_then(|v| v.get("deferred_tools_details"))
                .and_then(|v| v.get("turns"))
                .and_then(Value::as_u64),
            token_caveat: if link
                .raw_generation_json
                .as_ref()
                .and_then(|v| v.get("deferred_tools_token_caveat"))
                .is_some()
            {
                Some(DEFERRED_TOOLS_TOKEN_CAVEAT.to_string())
            } else {
                None
            },
            last_synced_at: if link.last_synced_at.is_empty() {
                now.to_string()
            } else {
                link.last_synced_at.clone()
            },
            message: None,
        }
    }
}

/// Caveat surfaced when `deferred_tools_details` is present.
pub const DEFERRED_TOOLS_TOKEN_CAVEAT: &str =
    "deferred_tools_details present: cost covers all turns while token fields cover only the final turn";

fn placeholder_link(
    id: &str,
    existing: Option<OpenRouterGenerationLink>,
    status: &str,
    now: &str,
) -> OpenRouterGenerationLink {
    let mut link = existing.unwrap_or_else(|| OpenRouterGenerationLink {
        generation_id: id.to_string(),
        provider_id: OPENROUTER_PROVIDER_ID.to_string(),
        first_seen_at: now.to_string(),
        ..OpenRouterGenerationLink::default()
    });
    if link.generation_id.trim().is_empty() {
        link.generation_id = id.to_string();
    }
    if link.first_seen_at.trim().is_empty() {
        link.first_seen_at = now.to_string();
    }
    link.last_synced_at = now.to_string();
    link.lookup_status = status.to_string();
    link
}

#[derive(Debug, Clone)]
struct DerivedCosts {
    event_actual: Option<i64>,
    credits_charge: Option<i64>,
    upstream: Option<i64>,
    upstream_prompt: Option<i64>,
    upstream_completions: Option<i64>,
    upstream_request: Option<i64>,
    cache_discount: Option<i64>,
    currency: Option<String>,
    is_byok: Option<bool>,
    byok_status: Option<String>,
    billing_source: BillingSource,
    provenance: CostProvenance,
    confidence: CostConfidence,
}

impl DerivedCosts {
    fn from_generation(generation: &OpenRouterGeneration) -> Self {
        let total = generation.total_cost.and_then(major_units_to_nanos);
        let usage = generation.usage.and_then(major_units_to_nanos);
        let credits_charge = total.or(usage);
        let is_byok = generation.is_byok;
        let upstream = generation
            .upstream_inference_cost
            .and_then(major_units_to_nanos)
            .filter(|_| is_byok != Some(false));
        let upstream_prompt = generation
            .upstream_inference_prompt_cost
            .and_then(major_units_to_nanos)
            .filter(|_| is_byok != Some(false));
        let upstream_completions = generation
            .upstream_inference_completions_cost
            .and_then(major_units_to_nanos)
            .filter(|_| is_byok != Some(false));
        let upstream_request = generation
            .upstream_inference_request_cost
            .and_then(major_units_to_nanos)
            .filter(|_| is_byok != Some(false));
        let cache_discount = generation.cache_discount.and_then(major_units_to_nanos);
        let has_money = total.is_some()
            || usage.is_some()
            || upstream.is_some()
            || upstream_prompt.is_some()
            || upstream_completions.is_some()
            || upstream_request.is_some()
            || cache_discount.is_some();
        let currency = if has_money {
            Some("USD".to_string())
        } else {
            None
        };
        let event_actual = if is_byok == Some(true) {
            upstream.or(credits_charge)
        } else {
            credits_charge
        };
        let billing_source = if is_byok == Some(true) {
            BillingSource::Byok
        } else if credits_charge.is_some() {
            BillingSource::PayAsYouGo
        } else {
            BillingSource::Unknown
        };
        let (provenance, confidence) = if event_actual.is_some() {
            (CostProvenance::ProviderBillingApi, CostConfidence::High)
        } else {
            (CostProvenance::Unknown, CostConfidence::Unknown)
        };
        let byok_status = is_byok.map(|byok| {
            if byok {
                "byok".to_string()
            } else {
                "credits".to_string()
            }
        });
        Self {
            event_actual,
            credits_charge,
            upstream,
            upstream_prompt,
            upstream_completions,
            upstream_request,
            cache_discount,
            currency,
            is_byok,
            byok_status,
            billing_source,
            provenance,
            confidence,
        }
    }
}

fn build_event_metadata(generation: &OpenRouterGeneration, generation_id: &str) -> Option<Value> {
    let mut usage = Map::new();
    if let Some(cost) = generation.total_cost.or(generation.usage) {
        usage.insert("cost".to_string(), json!(cost));
    }
    if let Some(prompt) = generation.tokens_prompt.or(generation.native_tokens_prompt) {
        usage.insert("prompt_tokens".to_string(), json!(prompt));
    }
    if let Some(completion) = generation
        .tokens_completion
        .or(generation.native_tokens_completion)
    {
        usage.insert("completion_tokens".to_string(), json!(completion));
    }
    if let Some(reasoning) = generation.native_tokens_reasoning {
        usage.insert("reasoning_tokens".to_string(), json!(reasoning));
    }
    if let Some(cached) = generation.native_tokens_cached {
        usage.insert("cached_tokens".to_string(), json!(cached));
    }
    let mut root = Map::new();
    root.insert("id".to_string(), json!(generation_id));
    if let Some(request_id) = &generation.request_id {
        root.insert("request_id".to_string(), json!(request_id));
    }
    if let Some(model) = &generation.model {
        root.insert("model".to_string(), json!(model));
    }
    if let Some(provider) = &generation.provider_name {
        root.insert("provider".to_string(), json!(provider));
    }
    if let Some(session) = &generation.session_id {
        root.insert("session_id".to_string(), json!(session));
    }
    if let Some(finish) = &generation.finish_reason {
        root.insert("finish_reason".to_string(), json!(finish));
    }
    if let Some(created) = &generation.created_at {
        root.insert("timestamp".to_string(), json!(created));
    }
    if let Some(duration) =
        secs_to_ms(generation.generation_time).or_else(|| secs_to_ms(generation.latency))
    {
        root.insert("duration_ms".to_string(), json!(duration));
    }
    if !usage.is_empty() {
        root.insert("usage".to_string(), Value::Object(usage));
    }
    if let Some(deferred) = &generation.deferred_tools_details {
        let mut details = Map::new();
        if let Some(turns) = deferred.turns {
            details.insert("turns".to_string(), json!(turns));
        }
        if let Some(total) = deferred.total_tokens {
            details.insert("total_tokens".to_string(), json!(total));
        }
        root.insert("details".to_string(), Value::Object(details));
    }
    if root.is_empty() {
        None
    } else {
        Some(Value::Object(root))
    }
}

/// Build the structured, allow-listed raw generation JSON stored on the link.
/// Free-form request fields (`metadata`, `user_agent`, `http_referer`,
/// `origin`, `external_user` already lives on the link column) are excluded.
fn build_safe_generation_json(
    generation: &OpenRouterGeneration,
    generation_id: &str,
) -> Option<Value> {
    let mut raw = Map::new();
    raw.insert(
        "id".to_string(),
        json!(generation.id.as_deref().unwrap_or(generation_id)),
    );
    let mut put_str = |key: &str, value: &Option<String>| {
        if let Some(v) = value {
            raw.insert(key.to_string(), json!(v));
        }
    };
    put_str("request_id", &generation.request_id);
    put_str("parent_generation_id", &generation.parent_generation_id);
    put_str("spawned_by", &generation.spawned_by);
    put_str("created_at", &generation.created_at);
    put_str("model", &generation.model);
    put_str("provider_name", &generation.provider_name);
    put_str("finish_reason", &generation.finish_reason);
    put_str("native_finish_reason", &generation.native_finish_reason);
    put_str("api_type", &generation.api_type);
    put_str("router", &generation.router);
    put_str("service_tier", &generation.service_tier);
    put_str("data_region", &generation.data_region);
    put_str("session_id", &generation.session_id);
    put_str("workspace_id", &generation.workspace_id);
    put_str("external_user", &generation.external_user);
    put_str("app_id", &generation.app_id);
    put_str("upstream_id", &generation.upstream_id);

    if let Some(v) = generation.is_byok {
        raw.insert("is_byok".to_string(), json!(v));
    }
    for (key, value) in [
        ("tokens_prompt", generation.tokens_prompt),
        ("tokens_completion", generation.tokens_completion),
        ("native_tokens_prompt", generation.native_tokens_prompt),
        (
            "native_tokens_completion",
            generation.native_tokens_completion,
        ),
        ("native_tokens_cached", generation.native_tokens_cached),
        (
            "native_tokens_reasoning",
            generation.native_tokens_reasoning,
        ),
    ] {
        if let Some(v) = value {
            raw.insert(key.to_string(), json!(v));
        }
    }
    for (key, value) in [
        ("total_cost", generation.total_cost),
        ("usage", generation.usage),
        (
            "upstream_inference_cost",
            generation.upstream_inference_cost,
        ),
        (
            "upstream_inference_prompt_cost",
            generation.upstream_inference_prompt_cost,
        ),
        (
            "upstream_inference_completions_cost",
            generation.upstream_inference_completions_cost,
        ),
        (
            "upstream_inference_request_cost",
            generation.upstream_inference_request_cost,
        ),
        ("cache_discount", generation.cache_discount),
        ("latency", generation.latency),
        ("generation_time", generation.generation_time),
        ("moderation_latency", generation.moderation_latency),
    ] {
        if let Some(v) = value {
            raw.insert(key.to_string(), json!(v));
        }
    }
    if let Some(v) = generation.streamed {
        raw.insert("streamed".to_string(), json!(v));
    }
    if let Some(v) = generation.cancelled {
        raw.insert("cancelled".to_string(), json!(v));
    }
    if !generation.provider_responses.is_empty() {
        if let Ok(value) = serde_json::to_value(&generation.provider_responses) {
            raw.insert("provider_responses".to_string(), value);
        }
    }
    if let Some(deferred) = &generation.deferred_tools_details {
        if let Ok(value) = serde_json::to_value(deferred) {
            raw.insert("deferred_tools_details".to_string(), value);
        }
        raw.insert(
            "token_scope".to_string(),
            json!("final_turn_only_for_deferred_tools"),
        );
        raw.insert(
            "deferred_tools_token_caveat".to_string(),
            json!(DEFERRED_TOOLS_TOKEN_CAVEAT),
        );
    }
    if raw.is_empty() {
        None
    } else {
        Some(Value::Object(raw))
    }
}

/// Merge generation-derived fields into a link row, preserving existing
/// gateway-captured fields (TTFT, tokens/s, request id, etc.) via `Option::or`.
fn apply_generation_to_link(
    generation: &OpenRouterGeneration,
    generation_id: &str,
    existing: Option<OpenRouterGenerationLink>,
    now: &str,
    lookup_status: &str,
) -> OpenRouterGenerationLink {
    let costs = DerivedCosts::from_generation(generation);
    let base = existing.unwrap_or_else(|| OpenRouterGenerationLink {
        generation_id: generation_id.to_string(),
        provider_id: OPENROUTER_PROVIDER_ID.to_string(),
        first_seen_at: now.to_string(),
        ..OpenRouterGenerationLink::default()
    });
    let endpoint_id = generation
        .provider_responses
        .last()
        .and_then(|r| r.endpoint_id.clone());
    let routed_tier = generation
        .provider_responses
        .last()
        .and_then(|r| r.routed_service_tier.clone());
    let provider_responses_json = if generation.provider_responses.is_empty() {
        base.provider_responses_json
    } else {
        serde_json::to_value(&generation.provider_responses)
            .ok()
            .or(base.provider_responses_json)
    };
    let raw_generation_json =
        build_safe_generation_json(generation, generation_id).or(base.raw_generation_json);
    let status = if generation.cancelled == Some(true) {
        Some("cancelled".to_string())
    } else {
        base.status
    };
    OpenRouterGenerationLink {
        generation_id: generation_id.to_string(),
        provider_id: if base.provider_id.trim().is_empty() {
            OPENROUTER_PROVIDER_ID.to_string()
        } else {
            base.provider_id
        },
        request_id: generation.request_id.clone().or(base.request_id),
        parent_generation_id: generation
            .parent_generation_id
            .clone()
            .or(base.parent_generation_id),
        event_id: base.event_id,
        event_idempotency_key: base.event_idempotency_key,
        requested_model: base.requested_model,
        resolved_model: generation.model.clone().or(base.resolved_model),
        model_variant: base.model_variant,
        upstream_provider: generation.provider_name.clone().or(base.upstream_provider),
        upstream_endpoint_id: endpoint_id.or(base.upstream_endpoint_id),
        is_byok: costs.is_byok.or(base.is_byok),
        byok_status: costs.byok_status.clone().or(base.byok_status),
        actual_cost_nanos: costs.credits_charge.or(base.actual_cost_nanos),
        upstream_inference_cost_nanos: costs.upstream.or(base.upstream_inference_cost_nanos),
        upstream_inference_input_cost_nanos: costs
            .upstream_prompt
            .or(base.upstream_inference_input_cost_nanos),
        upstream_inference_output_cost_nanos: costs
            .upstream_completions
            .or(base.upstream_inference_output_cost_nanos),
        upstream_inference_request_cost_nanos: costs
            .upstream_request
            .or(base.upstream_inference_request_cost_nanos),
        cache_discount_nanos: costs.cache_discount.or(base.cache_discount_nanos),
        estimated_upstream_cost_nanos: base.estimated_upstream_cost_nanos,
        currency: costs.currency.clone().or(base.currency),
        cost_source: if base.cost_source == "unknown" {
            "generation_lookup".to_string()
        } else {
            base.cost_source
        },
        finish_reason: generation.finish_reason.clone().or(base.finish_reason),
        native_finish_reason: generation
            .native_finish_reason
            .clone()
            .or(base.native_finish_reason),
        status,
        latency_ms: secs_to_ms(generation.latency).or(base.latency_ms),
        generation_time_ms: secs_to_ms(generation.generation_time).or(base.generation_time_ms),
        moderation_latency_ms: secs_to_ms(generation.moderation_latency)
            .or(base.moderation_latency_ms),
        ttft_ms: base.ttft_ms,
        tokens_per_second: base.tokens_per_second,
        streamed: generation.streamed.or(base.streamed),
        cancelled: generation.cancelled.or(base.cancelled),
        session_id: generation.session_id.clone().or(base.session_id),
        external_user: generation.external_user.clone().or(base.external_user),
        api_key_id: base.api_key_id,
        workspace_id: generation.workspace_id.clone().or(base.workspace_id),
        trace_id: base.trace_id,
        app_id: generation.app_id.clone().or(base.app_id),
        router: generation.router.clone().or(base.router),
        service_tier: generation.service_tier.clone().or(base.service_tier),
        data_region: generation.data_region.clone().or(base.data_region),
        service_tier_billed: routed_tier.or(base.service_tier_billed),
        provider_responses_json,
        raw_generation_json,
        first_seen_at: if base.first_seen_at.trim().is_empty() {
            now.to_string()
        } else {
            base.first_seen_at
        },
        last_synced_at: now.to_string(),
        lookup_status: lookup_status.to_string(),
    }
}

// Keep unused-import lint quiet for helper reserved for future date-filtered
// backfill enumeration; referenced in debug assertions of tests.
#[allow(dead_code)]
fn _reserved_date_helpers(from: &str, to: &str) -> bool {
    date_prefix(from).is_some()
        && date_prefix(to).is_some()
        && date_to_day(from).is_some()
        && is_valid_date(to)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::billing::openrouter::OpenRouterCredential;
    use crate::openrouter::test_support::{test_credential, FakeStore, MockHttp};
    use crate::openrouter::OpenRouterStore;
    use crate::store::{UsageQuery, UsageStore};
    use std::sync::Arc;

    const FIX_CREDIT: &str = include_str!(
        "../../../umr-adapters/tests/fixtures/usage/openrouter_generation_credit.json"
    );
    const FIX_BYOK: &str = include_str!(
        "../../../umr-adapters/tests/fixtures/usage/openrouter_generation_byok_fallbacks.json"
    );
    const FIX_DEFERRED: &str = include_str!(
        "../../../umr-adapters/tests/fixtures/usage/openrouter_generation_deferred_tools.json"
    );
    const FIX_MISSING: &str = include_str!(
        "../../../umr-adapters/tests/fixtures/usage/openrouter_generation_missing.json"
    );
    const NOW: &str = "2026-12-20T12:00:00Z";

    fn setup(
        body: &str,
    ) -> (
        Arc<MockHttp>,
        OpenRouterClient,
        FakeStore,
        OpenRouterCredential,
    ) {
        let (_backend, credential) = test_credential("sk-or-v1-backfill-test");
        let http = Arc::new(MockHttp::new());
        http.add_persistent("/generation", 200, body);
        let client = OpenRouterClient::new(http.clone());
        (http, client, FakeStore::new(), credential)
    }

    #[test]
    fn t_or_01_02_credit_and_byok_generation_mapping() {
        let (_http, client, store, credential) = setup(FIX_CREDIT);
        let svc = OpenRouterGenerationBackfill::new(&client, &store);
        let report = svc
            .lookup_and_apply(&credential, "gen-synth-or-credit-0001", NOW)
            .unwrap();
        assert_eq!(report.outcome, BackfillOutcome::Created);
        assert!(report.created_event);
        assert_eq!(report.lookup_status, "enriched");
        assert_eq!(
            report.event_idempotency_key.as_deref(),
            Some("gateway:gen-synth-or-credit-0001")
        );
        assert_eq!(
            report.upstream_provider.as_deref(),
            Some("Example Provider Alpha")
        );
        let events = store.events();
        assert_eq!(events.len(), 1);
        let ev = &events[0];
        assert_eq!(ev.source, "openrouter-api");
        assert_eq!(ev.adapter_id, "openrouter");
        assert_eq!(ev.billing_source, BillingSource::PayAsYouGo);
        assert_eq!(ev.actual_cost_nanos, Some(650_400));
        assert_eq!(ev.currency.as_deref(), Some("USD"));
        assert_eq!(ev.cost_provenance, CostProvenance::ProviderBillingApi);
        assert_eq!(ev.input_tokens, Some(1500));
        assert_eq!(ev.output_tokens, Some(420));
        assert_eq!(ev.cache_read_tokens, Some(200));
        assert_eq!(ev.reasoning_tokens, Some(64));
        let link = store
            .get_generation_link("gen-synth-or-credit-0001")
            .unwrap()
            .unwrap();
        assert_eq!(link.actual_cost_nanos, Some(650_400));
        assert_eq!(link.upstream_inference_cost_nanos, None); // non-BYOK 0 is not actual
        assert_eq!(link.cache_discount_nanos, Some(0));
        assert_eq!(link.latency_ms, Some(420));
        assert_eq!(link.generation_time_ms, Some(1830));
        assert_eq!(link.finish_reason.as_deref(), Some("stop"));
        assert_eq!(link.session_id.as_deref(), Some("sess-synth-or-0001"));
        assert_eq!(link.request_id.as_deref(), Some("req-synth-or-credit-0001"));
        assert_eq!(link.cost_source, "generation_lookup");

        // BYOK + fallback attempts + split upstream costs (not summed).
        let (_http2, client2, store2, credential2) = setup(FIX_BYOK);
        let svc2 = OpenRouterGenerationBackfill::new(&client2, &store2);
        let r2 = svc2
            .lookup_and_apply(&credential2, "gen-synth-or-byok-0002", NOW)
            .unwrap();
        assert_eq!(r2.provider_responses_count, 2);
        let ev2 = &store2.events()[0];
        assert_eq!(ev2.billing_source, BillingSource::Byok);
        assert_eq!(ev2.actual_cost_nanos, Some(12_300_000));
        let link2 = store2
            .get_generation_link("gen-synth-or-byok-0002")
            .unwrap()
            .unwrap();
        assert_eq!(link2.is_byok, Some(true));
        assert_eq!(link2.actual_cost_nanos, Some(0)); // explicit OpenRouter charge
        assert_eq!(link2.upstream_inference_cost_nanos, Some(12_300_000));
        assert_eq!(link2.upstream_inference_input_cost_nanos, Some(8_000_000));
        assert_eq!(link2.upstream_inference_output_cost_nanos, Some(3_500_000));
        assert_eq!(link2.upstream_inference_request_cost_nanos, Some(200_000));
        assert_eq!(link2.cache_discount_nanos, Some(500_000));
        let attempts = link2.provider_responses_json.unwrap();
        assert_eq!(attempts.as_array().unwrap().len(), 2);
        assert_eq!(attempts[0]["status"], "429");
        assert_eq!(attempts[1]["provider_name"], "Example Provider Beta");
    }

    #[test]
    fn t_or_03_deferred_tools_child_keeps_parent_and_caveat() {
        let (_http, client, store, credential) = setup(FIX_DEFERRED);
        let svc = OpenRouterGenerationBackfill::new(&client, &store);
        let report = svc
            .lookup_and_apply(&credential, "gen-synth-or-deferred-child-0003", NOW)
            .unwrap();
        assert_eq!(
            report.parent_generation_id.as_deref(),
            Some("gen-synth-or-deferred-parent-0003")
        );
        assert_eq!(report.deferred_tools_turns, Some(5));
        assert!(report.token_caveat.is_some());
        let link = store
            .get_generation_link("gen-synth-or-deferred-child-0003")
            .unwrap()
            .unwrap();
        assert_eq!(link.actual_cost_nanos, Some(4_100_000));
        let raw = link.raw_generation_json.unwrap();
        assert_eq!(raw["deferred_tools_details"]["turns"], 5);
        assert!(raw["deferred_tools_token_caveat"].is_string());
        // One event only, no invented per-turn rows.
        assert_eq!(store.events().len(), 1);
    }

    #[test]
    fn t_or_13_14_enrichment_retry_and_missing_states_no_duplicates() {
        let (http, client, store, credential) = setup(FIX_CREDIT);
        // Seed gateway event + pending link.
        let gateway_event = UsageEvent {
            id: "evt_gw".into(),
            idempotency_key: Some("gateway:gen-synth-or-credit-0001".into()),
            occurred_at: NOW.into(),
            source: "gateway".into(),
            adapter_id: "gateway".into(),
            provider_id: Some("openrouter".into()),
            model_id: Some("example/model-beta".into()),
            input_tokens: Some(1500),
            output_tokens: Some(420),
            actual_cost_nanos: Some(999),
            currency: Some("USD".into()),
            billing_source: BillingSource::PayAsYouGo,
            cost_provenance: CostProvenance::ProviderReportedActual,
            cost_confidence: CostConfidence::Medium,
            ..UsageEvent::default()
        };
        store
            .ingest(vec![IntegrationEvent::from_usage(
                "gateway",
                "v1",
                gateway_event,
            )])
            .unwrap();
        store
            .upsert_generation_link(OpenRouterGenerationLink {
                generation_id: "gen-synth-or-credit-0001".into(),
                event_id: Some("evt_gw".into()),
                event_idempotency_key: Some("gateway:gen-synth-or-credit-0001".into()),
                lookup_status: "pending".into(),
                ..OpenRouterGenerationLink::default()
            })
            .unwrap();

        let svc = OpenRouterGenerationBackfill::new(&client, &store);
        let report = svc
            .lookup_and_apply(&credential, "gen-synth-or-credit-0001", NOW)
            .unwrap();
        assert_eq!(report.outcome, BackfillOutcome::Enriched);
        assert!(report.enriched_event);
        assert!(!report.created_event);
        assert_eq!(report.event_id.as_deref(), Some("evt_gw"));
        assert_eq!(store.events().len(), 1);
        let ev = &store.events()[0];
        assert_eq!(ev.actual_cost_nanos, Some(650_400));
        assert_eq!(ev.cost_provenance, CostProvenance::ProviderBillingApi);
        assert_eq!(ev.cost_confidence, CostConfidence::High);
        assert_eq!(ev.input_tokens, Some(1500));
        assert_eq!(ev.output_tokens, Some(420));

        // Idempotent re-lookup: still one event, link stays enriched.
        let again = svc
            .lookup_and_apply(&credential, "gen-synth-or-credit-0001", NOW)
            .unwrap();
        assert_eq!(again.outcome, BackfillOutcome::Enriched);
        assert_eq!(store.events().len(), 1);

        // 404/missing then retry success.
        let http2 = Arc::new(MockHttp::new());
        http2.add_persistent("/generation", 404, FIX_MISSING);
        let client2 = OpenRouterClient::new(http2.clone());
        let store2 = FakeStore::new();
        let svc2 = OpenRouterGenerationBackfill::new(&client2, &store2);
        let missing = svc2
            .lookup_and_apply(&credential, "gen-missing", NOW)
            .unwrap();
        assert_eq!(missing.outcome, BackfillOutcome::Missing);
        assert_eq!(missing.lookup_status, "missing");
        assert!(store2.events().is_empty());
        assert!(store2.get_generation_link("gen-missing").unwrap().is_some());

        http2.add_persistent("/generation", 200, FIX_CREDIT);
        let retry = svc2
            .lookup_and_apply(&credential, "gen-missing", NOW)
            .unwrap();
        assert_eq!(retry.outcome, BackfillOutcome::Created);
        assert_eq!(store2.events().len(), 1);

        // 429 marks pending; malformed body marks error; retry succeeds.
        let http3 = Arc::new(MockHttp::new());
        http3.add_persistent("/generation", 429, "{}");
        let client3 = OpenRouterClient::new(http3.clone());
        let store3 = FakeStore::new();
        let svc3 = OpenRouterGenerationBackfill::new(&client3, &store3);
        let pending = svc3
            .lookup_and_apply(&credential, "gen-retry", NOW)
            .unwrap();
        assert_eq!(pending.outcome, BackfillOutcome::Pending);
        assert!(store3.events().is_empty());
        assert_eq!(
            store3
                .get_generation_link("gen-retry")
                .unwrap()
                .unwrap()
                .lookup_status,
            "pending"
        );

        // Malformed body -> error.
        let http4 = Arc::new(MockHttp::new());
        http4.add_persistent("/generation", 200, "not json");
        let client4 = OpenRouterClient::new(http4.clone());
        let store4 = FakeStore::new();
        let svc4 = OpenRouterGenerationBackfill::new(&client4, &store4);
        let err = svc4.lookup_and_apply(&credential, "gen-bad", NOW).unwrap();
        assert_eq!(err.outcome, BackfillOutcome::Error);
        assert!(err.message.as_deref().unwrap().contains("parse error"));
        assert!(store4.events().is_empty());

        // Missing/null fields stay null (never zero-filled).
        let http5 = Arc::new(MockHttp::new());
        http5.add_persistent("/generation", 200, FIX_MISSING);
        let client5 = OpenRouterClient::new(http5.clone());
        let store5 = FakeStore::new();
        let svc5 = OpenRouterGenerationBackfill::new(&client5, &store5);
        let partial = svc5
            .lookup_and_apply(&credential, "gen-synth-or-partial-0004", NOW)
            .unwrap();
        assert_eq!(partial.outcome, BackfillOutcome::Created);
        let ev = &store5.events()[0];
        assert_eq!(ev.actual_cost_nanos, None);
        assert_eq!(ev.currency, None);
        assert_eq!(ev.billing_source, BillingSource::Unknown);
        assert_eq!(ev.input_tokens, Some(10));
        assert_eq!(ev.output_tokens, None);
        assert_eq!(partial.currency, None);
        let _ = http;
        let _ = store.query_events(&UsageQuery::default()).unwrap().len();
    }

    #[test]
    fn experimental_enumeration_requires_flag_and_bounded_range() {
        let (http, client, store, credential) = setup(FIX_CREDIT);
        let svc = OpenRouterGenerationBackfill::new(&client, &store);
        let request = OpenRouterAnalyticsQueryRequest {
            metrics: vec!["request_count".into()],
            dimensions: vec!["generation_id".into()],
            time_range: Some(crate::billing::openrouter::OpenRouterAnalyticsTimeRange {
                start: Some("2026-12-01T00:00:00Z".into()),
                end: Some("2026-12-19T23:59:59Z".into()),
            }),
            ..Default::default()
        };
        assert!(svc
            .enumerate_experimental(&credential, &request, false, 10, NOW)
            .is_err());

        let query_body = r#"{"data":{"data":[{"generation_id":"gen-synth-or-credit-0001","request_count":"1"}],"metadata":{"row_count":"1","truncated":true},"warnings":[]}}"#;
        http.add_persistent("/analytics/query", 200, query_body);
        let report = svc
            .enumerate_experimental(&credential, &request, true, 10, NOW)
            .unwrap();
        assert_eq!(report.status, "Experimental");
        assert!(report.truncated);
        assert_eq!(report.generation_ids_found, 1);
        assert_eq!(report.reports.len(), 1);
        assert_eq!(report.reports[0].outcome, BackfillOutcome::Created);

        let over_31 = OpenRouterAnalyticsQueryRequest {
            time_range: Some(crate::billing::openrouter::OpenRouterAnalyticsTimeRange {
                start: Some("2026-11-01T00:00:00Z".into()),
                end: Some("2026-12-19T00:00:00Z".into()),
            }),
            ..request
        };
        assert!(svc
            .enumerate_experimental(&credential, &over_31, true, 10, NOW)
            .is_err());
    }
}
