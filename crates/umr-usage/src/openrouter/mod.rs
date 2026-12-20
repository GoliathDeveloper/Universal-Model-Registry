//! OpenRouter persistence DTOs and store contract (OR-2.3 / OR-4.1
//! groundwork).
//!
//! These types mirror the additive migration-3 tables in
//! `umr-storage::usage_sqlite`:
//!
//! * `openrouter_connections` — non-secret connection metadata (`SecretRef`
//!   strings only, never raw key material);
//! * `openrouter_generation_links` — sidecar linking a canonical `usage_events`
//!   row to an OpenRouter generation (also usable for lookup-only records);
//! * `openrouter_activity_aggregates` — provider `/activity` daily rollups
//!   (`is_aggregate` is always `true`; never request rows);
//! * `openrouter_credits_snapshots` — account credit-balance snapshots;
//! * `openrouter_credit_purchases` — externally recorded purchases/fees;
//! * `openrouter_key_snapshots` — key-level counters for reconciliation only.
//!
//! All amounts are integer nano-units and every optional field stays `None`
//! (SQL `NULL`) when absent; nothing is fabricated as zero.
//!
//! Service-layer modules (OR-3..OR-6, pure/synchronous library code):
//!
//! * [`backfill`] — generation lookup/backfill (`OpenRouterGenerationBackfill`)
//!   enriching linked gateway events or creating `openrouter-api`-sourced
//!   events plus generation links, with pending/missing retry state and an
//!   experimental bounded analytics `generation_id` enumeration helper.
//! * [`activity`] — `/activity` historical/incremental importer
//!   (`OpenRouterActivityImporter`) producing `is_aggregate=1` rows only
//!   (never `usage_events`), explicit `outside_api_window` reporting.
//! * [`credits`] — `/credits` + `/key` snapshot capture and manual/CSV credit
//!   purchase + fee records (`OpenRouterCreditsService`,
//!   `OpenRouterPurchaseService`).
//! * [`reconciliation`] — pure report engine (`OpenRouterReconciliation`) over
//!   store queries comparing activity / generation / credits / BYOK /
//!   purchases, classifying discrepancies and enforcing anti-double-count
//!   financial totals per currency.
//! * [`connection`] — connection lifecycle (connect/status/rotate/
//!   revoke/validate_auth; `SecretRef` only, never raw keys) and safe
//!   credential resolution for follow-up API/CLI callers.
//! * [`analytics_client`] — `/analytics/meta` caching and guarded
//!   `/analytics/query` wrapper validating requested metrics/dimensions
//!   against the dynamically discovered catalog and flagging truncation/
//!   raw-path 31-day range limits.

pub mod activity;
pub mod analytics_client;
pub mod backfill;
pub mod connection;
pub mod credits;
pub mod reconciliation;
#[cfg(test)]
#[allow(dead_code)]
mod test_support;
pub(crate) mod util;

use crate::billing::openrouter::OpenRouterApiError;
use crate::store::StoreError;
use crate::UsageError;
use thiserror::Error;

/// Service-layer error for the OpenRouter OR-3..OR-6 modules. Messages are
/// fixed/sanitised and never contain credential material or prompt content.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum OpenRouterServiceError {
    #[error("validation error: {0}")]
    Validation(String),
    #[error("authentication error: {0}")]
    Auth(String),
    #[error("insufficient scope: {0}")]
    InsufficientScope(String),
    #[error("connection revoked")]
    Revoked,
    #[error("connection not found: {0}")]
    ConnectionNotFound(String),
    #[error("openrouter api error: {0}")]
    Api(String),
    #[error("store error: {0}")]
    Store(String),
    #[error("unsupported: {0}")]
    Unsupported(String),
}

/// Result alias for OpenRouter service operations.
pub type OpenRouterServiceResult<T> = std::result::Result<T, OpenRouterServiceError>;

impl From<StoreError> for OpenRouterServiceError {
    fn from(value: StoreError) -> Self {
        OpenRouterServiceError::Store(value.to_string())
    }
}

impl From<UsageError> for OpenRouterServiceError {
    fn from(value: UsageError) -> Self {
        match value {
            UsageError::Validation(msg) => OpenRouterServiceError::Validation(msg),
            UsageError::Auth(msg) => OpenRouterServiceError::Auth(msg),
            UsageError::Unsupported(msg) => OpenRouterServiceError::Unsupported(msg),
            other => OpenRouterServiceError::Api(other.to_string()),
        }
    }
}

impl OpenRouterServiceError {
    /// Convert a typed OpenRouter API error into a sanitised service error.
    /// 401 -> `Auth`, 403 -> `InsufficientScope`, everything else -> `Api`
    /// (parse/not-found/rate-limit/config failures are surfaced as their
    /// fixed safe `Display` text).
    pub(crate) fn from_api(err: OpenRouterApiError) -> Self {
        let message = err.to_string();
        match err {
            OpenRouterApiError::Unauthorized { .. } => OpenRouterServiceError::Auth(message),
            OpenRouterApiError::InsufficientScope { .. } => {
                OpenRouterServiceError::InsufficientScope(message)
            }
            _ => OpenRouterServiceError::Api(message),
        }
    }
}

use crate::event::{
    format_rfc3339_utc, is_valid_currency, now_rfc3339_utc, parse_rfc3339_utc_epoch_secs,
};
use crate::ingest::fnv1a_hex;
use crate::store::{IngestReport, StoreResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Default provider id for OpenRouter rows.
pub const OPENROUTER_PROVIDER_ID: &str = "openrouter";

fn default_provider_id() -> String {
    OPENROUTER_PROVIDER_ID.to_string()
}

fn default_true() -> bool {
    true
}

fn default_auth_kind() -> String {
    "inference".to_string()
}

fn default_connection_status() -> String {
    "active".to_string()
}

fn default_cost_source() -> String {
    "unknown".to_string()
}

fn default_lookup_status() -> String {
    "linked".to_string()
}

fn default_activity_source() -> String {
    "openrouter_activity".to_string()
}

fn default_purchase_currency() -> String {
    "USD".to_string()
}

fn default_purchase_source() -> String {
    "manual".to_string()
}

fn key_part(value: Option<&str>) -> String {
    match value.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => s.to_string(),
        None => "-".to_string(),
    }
}

fn observed_at_bucket(observed_at: &str) -> Result<String, String> {
    let secs = parse_rfc3339_utc_epoch_secs(observed_at).ok_or_else(|| {
        format!("observed_at must be an RFC3339 UTC timestamp, got {observed_at:?}")
    })?;
    Ok(format_rfc3339_utc(secs - secs.rem_euclid(60)))
}

fn validate_optional_nanos(field: &str, value: Option<i64>) -> Result<(), String> {
    if let Some(v) = value {
        if v < 0 {
            return Err(format!("{field} must be non-negative"));
        }
    }
    Ok(())
}

/// Non-secret OpenRouter connection row (`openrouter_connections`).
///
/// Only a `SecretRef` string is stored (`environment:...` or `keychain:...`);
/// raw key values, emails and account ids are never part of this DTO.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OpenRouterConnection {
    #[serde(default)]
    pub id: String,
    #[serde(default = "default_provider_id")]
    pub provider_id: String,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub secret_ref: String,
    #[serde(default = "default_auth_kind")]
    pub auth_kind: String,
    #[serde(default)]
    pub capabilities_json: Option<Value>,
    #[serde(default)]
    pub scopes_json: Option<Value>,
    #[serde(default = "default_connection_status")]
    pub status: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub last_verified_at: Option<String>,
    #[serde(default)]
    pub rotated_at: Option<String>,
    #[serde(default)]
    pub revoked_at: Option<String>,
    #[serde(default)]
    pub last_error: Option<String>,
}

impl Default for OpenRouterConnection {
    fn default() -> Self {
        Self {
            id: String::new(),
            provider_id: default_provider_id(),
            label: None,
            secret_ref: String::new(),
            auth_kind: default_auth_kind(),
            capabilities_json: None,
            scopes_json: None,
            status: default_connection_status(),
            created_at: String::new(),
            last_verified_at: None,
            rotated_at: None,
            revoked_at: None,
            last_error: None,
        }
    }
}

impl OpenRouterConnection {
    /// Fill defaults (derived id, timestamps) and validate the connection row.
    pub fn normalize(mut self) -> Result<Self, String> {
        if self.provider_id.trim().is_empty() {
            self.provider_id = default_provider_id();
        }
        let secret_ref = self.secret_ref.trim();
        if secret_ref.is_empty() {
            return Err("secret_ref must not be empty".to_string());
        }
        if !(secret_ref.starts_with("environment:") || secret_ref.starts_with("keychain:")) {
            return Err(
                "secret_ref must be an environment: or keychain: SecretRef (raw keys are never stored)"
                    .to_string(),
            );
        }
        self.secret_ref = secret_ref.to_string();
        self.auth_kind = self.auth_kind.trim().to_ascii_lowercase();
        if self.auth_kind.is_empty() {
            self.auth_kind = default_auth_kind();
        }
        if !matches!(self.auth_kind.as_str(), "inference" | "management") {
            return Err("auth_kind must be 'inference' or 'management'".to_string());
        }
        self.status = self.status.trim().to_ascii_lowercase();
        if self.status.is_empty() {
            self.status = default_connection_status();
        }
        if !matches!(
            self.status.as_str(),
            "active" | "revoked" | "auth_error" | "expired"
        ) {
            return Err("status must be one of: active, revoked, auth_error, expired".to_string());
        }
        if self.created_at.trim().is_empty() {
            self.created_at = now_rfc3339_utc();
        }
        if self.id.trim().is_empty() {
            self.id = format!(
                "or_conn_{}",
                fnv1a_hex(&format!(
                    "{}|{}|{}",
                    self.provider_id, self.secret_ref, self.auth_kind
                ))
            );
        }
        Ok(self)
    }
}

/// Sidecar row linking a canonical `usage_events` row to an OpenRouter
/// generation (`openrouter_generation_links`).
///
/// `generation_id` is the primary key (the provider's `gen-...` id when
/// reported). Gateway captures start with `lookup_status = "pending"` and are
/// enriched later without duplicating the underlying event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OpenRouterGenerationLink {
    #[serde(default)]
    pub generation_id: String,
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(default)]
    pub parent_generation_id: Option<String>,
    #[serde(default)]
    pub event_id: Option<String>,
    #[serde(default)]
    pub event_idempotency_key: Option<String>,
    #[serde(default = "default_provider_id")]
    pub provider_id: String,
    #[serde(default)]
    pub requested_model: Option<String>,
    #[serde(default)]
    pub resolved_model: Option<String>,
    #[serde(default)]
    pub model_variant: Option<String>,
    #[serde(default)]
    pub upstream_provider: Option<String>,
    #[serde(default)]
    pub upstream_endpoint_id: Option<String>,
    #[serde(default)]
    pub is_byok: Option<bool>,
    #[serde(default)]
    pub byok_status: Option<String>,
    #[serde(default)]
    pub actual_cost_nanos: Option<i64>,
    #[serde(default)]
    pub upstream_inference_cost_nanos: Option<i64>,
    #[serde(default)]
    pub upstream_inference_input_cost_nanos: Option<i64>,
    #[serde(default)]
    pub upstream_inference_output_cost_nanos: Option<i64>,
    #[serde(default)]
    pub upstream_inference_request_cost_nanos: Option<i64>,
    #[serde(default)]
    pub cache_discount_nanos: Option<i64>,
    #[serde(default)]
    pub estimated_upstream_cost_nanos: Option<i64>,
    #[serde(default)]
    pub currency: Option<String>,
    #[serde(default = "default_cost_source")]
    pub cost_source: String,
    #[serde(default)]
    pub finish_reason: Option<String>,
    #[serde(default)]
    pub native_finish_reason: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub latency_ms: Option<u64>,
    #[serde(default)]
    pub generation_time_ms: Option<u64>,
    #[serde(default)]
    pub moderation_latency_ms: Option<u64>,
    #[serde(default)]
    pub ttft_ms: Option<u64>,
    #[serde(default)]
    pub tokens_per_second: Option<f64>,
    #[serde(default)]
    pub streamed: Option<bool>,
    #[serde(default)]
    pub cancelled: Option<bool>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub external_user: Option<String>,
    #[serde(default)]
    pub api_key_id: Option<String>,
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub trace_id: Option<String>,
    #[serde(default)]
    pub app_id: Option<String>,
    #[serde(default)]
    pub router: Option<String>,
    #[serde(default)]
    pub service_tier: Option<String>,
    #[serde(default)]
    pub data_region: Option<String>,
    #[serde(default)]
    pub service_tier_billed: Option<String>,
    #[serde(default)]
    pub provider_responses_json: Option<Value>,
    #[serde(default)]
    pub raw_generation_json: Option<Value>,
    #[serde(default)]
    pub first_seen_at: String,
    #[serde(default)]
    pub last_synced_at: String,
    #[serde(default = "default_lookup_status")]
    pub lookup_status: String,
}

impl Default for OpenRouterGenerationLink {
    fn default() -> Self {
        Self {
            generation_id: String::new(),
            request_id: None,
            parent_generation_id: None,
            event_id: None,
            event_idempotency_key: None,
            provider_id: default_provider_id(),
            requested_model: None,
            resolved_model: None,
            model_variant: None,
            upstream_provider: None,
            upstream_endpoint_id: None,
            is_byok: None,
            byok_status: None,
            actual_cost_nanos: None,
            upstream_inference_cost_nanos: None,
            upstream_inference_input_cost_nanos: None,
            upstream_inference_output_cost_nanos: None,
            upstream_inference_request_cost_nanos: None,
            cache_discount_nanos: None,
            estimated_upstream_cost_nanos: None,
            currency: None,
            cost_source: default_cost_source(),
            finish_reason: None,
            native_finish_reason: None,
            status: None,
            latency_ms: None,
            generation_time_ms: None,
            moderation_latency_ms: None,
            ttft_ms: None,
            tokens_per_second: None,
            streamed: None,
            cancelled: None,
            session_id: None,
            external_user: None,
            api_key_id: None,
            workspace_id: None,
            trace_id: None,
            app_id: None,
            router: None,
            service_tier: None,
            data_region: None,
            service_tier_billed: None,
            provider_responses_json: None,
            raw_generation_json: None,
            first_seen_at: String::new(),
            last_synced_at: String::new(),
            lookup_status: default_lookup_status(),
        }
    }
}

impl OpenRouterGenerationLink {
    /// Deterministic idempotency key for a generation link row.
    pub fn generation_key(generation_id: &str) -> String {
        format!("or_gen:{generation_id}")
    }

    /// Normalise defaults/timestamps and validate the link row.
    pub fn normalize(mut self) -> Result<Self, String> {
        self.generation_id = self.generation_id.trim().to_string();
        if self.generation_id.is_empty() {
            return Err("generation_id must not be empty".to_string());
        }
        if self.provider_id.trim().is_empty() {
            self.provider_id = default_provider_id();
        }
        self.cost_source = self.cost_source.trim().to_ascii_lowercase();
        if self.cost_source.is_empty() {
            self.cost_source = default_cost_source();
        }
        if !matches!(
            self.cost_source.as_str(),
            "unknown" | "gateway_response" | "generation_lookup" | "analytics" | "manual"
        ) {
            return Err(
                "cost_source must be one of: unknown, gateway_response, generation_lookup, analytics, manual"
                    .to_string(),
            );
        }
        self.lookup_status = self.lookup_status.trim().to_ascii_lowercase();
        if self.lookup_status.is_empty() {
            self.lookup_status = default_lookup_status();
        }
        if !matches!(
            self.lookup_status.as_str(),
            "linked" | "pending" | "enriched" | "missing" | "error"
        ) {
            return Err(
                "lookup_status must be one of: linked, pending, enriched, missing, error"
                    .to_string(),
            );
        }
        if let Some(byok_status) = &self.byok_status {
            let normalized = byok_status.trim().to_ascii_lowercase();
            if !matches!(normalized.as_str(), "byok" | "credits" | "unknown") {
                return Err("byok_status must be one of: byok, credits, unknown".to_string());
            }
            self.byok_status = Some(normalized);
        }
        if let Some(currency) = &self.currency {
            if !is_valid_currency(currency) {
                return Err(format!(
                    "currency must be a 3-letter uppercase ISO-4217 code, got {currency:?}"
                ));
            }
        }
        for (field, value) in [
            ("actual_cost_nanos", self.actual_cost_nanos),
            (
                "upstream_inference_cost_nanos",
                self.upstream_inference_cost_nanos,
            ),
            (
                "upstream_inference_input_cost_nanos",
                self.upstream_inference_input_cost_nanos,
            ),
            (
                "upstream_inference_output_cost_nanos",
                self.upstream_inference_output_cost_nanos,
            ),
            (
                "upstream_inference_request_cost_nanos",
                self.upstream_inference_request_cost_nanos,
            ),
            ("cache_discount_nanos", self.cache_discount_nanos),
            (
                "estimated_upstream_cost_nanos",
                self.estimated_upstream_cost_nanos,
            ),
        ] {
            validate_optional_nanos(field, value)?;
        }
        if let Some(tps) = self.tokens_per_second {
            if !tps.is_finite() || tps < 0.0 {
                return Err("tokens_per_second must be finite and non-negative".to_string());
            }
        }
        let now = now_rfc3339_utc();
        if self.first_seen_at.trim().is_empty() {
            self.first_seen_at = now.clone();
        }
        if self.last_synced_at.trim().is_empty() {
            self.last_synced_at = now;
        }
        Ok(self)
    }
}

/// Query filter for `openrouter_activity_aggregates`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct OpenRouterAggregateQuery {
    #[serde(default)]
    pub activity_date: Option<String>,
    #[serde(default)]
    pub date_from: Option<String>,
    #[serde(default)]
    pub date_to: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub model_permaslug: Option<String>,
    #[serde(default)]
    pub endpoint_id: Option<String>,
    #[serde(default)]
    pub provider_name: Option<String>,
    #[serde(default)]
    pub workspace_id: Option<String>,
    /// Maximum rows to return (defaults to 100, capped by the store).
    #[serde(default)]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
}

/// Provider `/activity` daily aggregate row (`openrouter_activity_aggregates`).
///
/// These are **never** request-level ledger rows: `is_aggregate` is invariant
/// `true` and the store rejects `false`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OpenRouterActivityAggregate {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub activity_date: String,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub model_permaslug: Option<String>,
    #[serde(default)]
    pub endpoint_id: Option<String>,
    #[serde(default)]
    pub provider_name: Option<String>,
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub requests: Option<u64>,
    #[serde(default)]
    pub prompt_tokens: Option<u64>,
    #[serde(default)]
    pub completion_tokens: Option<u64>,
    #[serde(default)]
    pub reasoning_tokens: Option<u64>,
    #[serde(default)]
    pub cached_tokens: Option<u64>,
    #[serde(default)]
    pub usage_nanos: Option<i64>,
    #[serde(default)]
    pub byok_usage_inference_nanos: Option<i64>,
    #[serde(default)]
    pub currency: Option<String>,
    #[serde(default = "default_true")]
    pub is_aggregate: bool,
    #[serde(default = "default_activity_source")]
    pub source: String,
    #[serde(default)]
    pub imported_at: String,
    #[serde(default)]
    pub raw_source_json: Option<Value>,
}

impl Default for OpenRouterActivityAggregate {
    fn default() -> Self {
        Self {
            id: String::new(),
            idempotency_key: None,
            activity_date: String::new(),
            model: String::new(),
            model_permaslug: None,
            endpoint_id: None,
            provider_name: None,
            workspace_id: None,
            requests: None,
            prompt_tokens: None,
            completion_tokens: None,
            reasoning_tokens: None,
            cached_tokens: None,
            usage_nanos: None,
            byok_usage_inference_nanos: None,
            currency: None,
            is_aggregate: true,
            source: default_activity_source(),
            imported_at: String::new(),
            raw_source_json: None,
        }
    }
}

impl OpenRouterActivityAggregate {
    /// Deterministic aggregate idempotency key per design §5.3:
    /// `or_activity:<date>:<model>:<model_permaslug>:<endpoint_id>:<provider>:<workspace|->`.
    #[allow(clippy::too_many_arguments)]
    pub fn activity_key(
        activity_date: &str,
        model: &str,
        model_permaslug: Option<&str>,
        endpoint_id: Option<&str>,
        provider_name: Option<&str>,
        workspace_id: Option<&str>,
    ) -> String {
        format!(
            "or_activity:{}:{}:{}:{}:{}:{}",
            activity_date.trim(),
            model.trim(),
            key_part(model_permaslug),
            key_part(endpoint_id),
            key_part(provider_name),
            key_part(workspace_id)
        )
    }

    /// Fill deterministic key/id defaults and validate the aggregate row.
    pub fn normalize(mut self) -> Result<Self, String> {
        if !self.is_aggregate {
            return Err("openrouter activity aggregates must have is_aggregate=true".to_string());
        }
        self.is_aggregate = true;
        if self.activity_date.trim().is_empty() {
            return Err("activity_date must not be empty".to_string());
        }
        if self.model.trim().is_empty() {
            return Err("model must not be empty".to_string());
        }
        let computed = Self::activity_key(
            &self.activity_date,
            &self.model,
            self.model_permaslug.as_deref(),
            self.endpoint_id.as_deref(),
            self.provider_name.as_deref(),
            self.workspace_id.as_deref(),
        );
        let key = self
            .idempotency_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(str::to_string)
            .unwrap_or(computed);
        self.idempotency_key = Some(key.clone());
        if self.id.trim().is_empty() {
            self.id = format!("or_act_{}", fnv1a_hex(&key));
        }
        if self.source.trim().is_empty() {
            self.source = default_activity_source();
        }
        if self.imported_at.trim().is_empty() {
            self.imported_at = now_rfc3339_utc();
        }
        if let Some(currency) = &self.currency {
            if !is_valid_currency(currency) {
                return Err(format!(
                    "currency must be a 3-letter uppercase ISO-4217 code, got {currency:?}"
                ));
            }
        }
        validate_optional_nanos("usage_nanos", self.usage_nanos)?;
        validate_optional_nanos(
            "byok_usage_inference_nanos",
            self.byok_usage_inference_nanos,
        )?;
        Ok(self)
    }
}

/// Account credits snapshot (`openrouter_credits_snapshots`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct OpenRouterCreditsSnapshot {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub observed_at: String,
    #[serde(default)]
    pub total_credits_nanos: Option<i64>,
    #[serde(default)]
    pub total_usage_nanos: Option<i64>,
    #[serde(default)]
    pub grant_credits_nanos: Option<i64>,
    #[serde(default)]
    pub grant_usage_nanos: Option<i64>,
    #[serde(default)]
    pub remaining_credit_nanos: Option<i64>,
    #[serde(default)]
    pub currency: Option<String>,
    #[serde(default)]
    pub raw_source_json: Option<Value>,
}

impl OpenRouterCreditsSnapshot {
    pub fn credits_key(observed_at: &str) -> Result<String, String> {
        let bucket = observed_at_bucket(observed_at)?;
        Ok(format!("or_credits:{bucket}"))
    }

    /// Fill derived remaining balance when absent, compute dedupe key/id and
    /// validate the snapshot row.
    pub fn normalize(mut self) -> Result<Self, String> {
        if self.observed_at.trim().is_empty() {
            return Err("observed_at must not be empty".to_string());
        }
        let computed = Self::credits_key(&self.observed_at)?;
        let key = self
            .idempotency_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(str::to_string)
            .unwrap_or(computed);
        self.idempotency_key = Some(key.clone());
        if self.id.trim().is_empty() {
            self.id = format!("or_cred_{}", fnv1a_hex(&key));
        }
        for (field, value) in [
            ("total_credits_nanos", self.total_credits_nanos),
            ("total_usage_nanos", self.total_usage_nanos),
            ("grant_credits_nanos", self.grant_credits_nanos),
            ("grant_usage_nanos", self.grant_usage_nanos),
        ] {
            validate_optional_nanos(field, value)?;
        }
        if self.remaining_credit_nanos.is_none() {
            if let (Some(credits), Some(usage)) = (self.total_credits_nanos, self.total_usage_nanos)
            {
                self.remaining_credit_nanos = Some(credits - usage);
            }
        }
        if let Some(currency) = &self.currency {
            if !is_valid_currency(currency) {
                return Err(format!(
                    "currency must be a 3-letter uppercase ISO-4217 code, got {currency:?}"
                ));
            }
        }
        Ok(self)
    }
}

/// Externally recorded credit purchase / fee row
/// (`openrouter_credit_purchases`). There is no public purchase-history API;
/// records come from manual/CSV entry or a supplied MPP purchase object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OpenRouterCreditPurchase {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub external_id: Option<String>,
    #[serde(default)]
    pub purchased_at: String,
    #[serde(default)]
    pub credit_amount_nanos: i64,
    #[serde(default)]
    pub platform_fee_nanos: Option<i64>,
    #[serde(default)]
    pub total_charged_nanos: Option<i64>,
    #[serde(default = "default_purchase_currency")]
    pub currency: String,
    #[serde(default = "default_purchase_source")]
    pub source: String,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub raw_source_json: Option<Value>,
    #[serde(default)]
    pub recorded_at: String,
}

impl Default for OpenRouterCreditPurchase {
    fn default() -> Self {
        Self {
            id: String::new(),
            idempotency_key: None,
            external_id: None,
            purchased_at: String::new(),
            credit_amount_nanos: 0,
            platform_fee_nanos: None,
            total_charged_nanos: None,
            currency: default_purchase_currency(),
            source: default_purchase_source(),
            notes: None,
            raw_source_json: None,
            recorded_at: String::new(),
        }
    }
}

impl OpenRouterCreditPurchase {
    pub fn purchase_key(
        external_id: Option<&str>,
        purchased_at: &str,
        credit_amount_nanos: i64,
        total_charged_nanos: Option<i64>,
    ) -> String {
        if let Some(id) = external_id.map(str::trim).filter(|s| !s.is_empty()) {
            return format!("or_purchase:{id}");
        }
        let total = total_charged_nanos
            .map(|v| v.to_string())
            .unwrap_or_else(|| "-".to_string());
        let hash = fnv1a_hex(&format!(
            "{total}|{}|{credit_amount_nanos}",
            purchased_at.trim()
        ));
        format!("or_purchase:{hash}")
    }

    /// Compute dedupe key/id defaults and validate the purchase row.
    pub fn normalize(mut self) -> Result<Self, String> {
        if self.purchased_at.trim().is_empty() {
            return Err("purchased_at must not be empty".to_string());
        }
        let computed = Self::purchase_key(
            self.external_id.as_deref(),
            &self.purchased_at,
            self.credit_amount_nanos,
            self.total_charged_nanos,
        );
        let key = self
            .idempotency_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(str::to_string)
            .unwrap_or(computed);
        self.idempotency_key = Some(key.clone());
        if self.id.trim().is_empty() {
            self.id = format!("or_pur_{}", fnv1a_hex(&key));
        }
        if self.credit_amount_nanos < 0 {
            return Err("credit_amount_nanos must be non-negative".to_string());
        }
        validate_optional_nanos("platform_fee_nanos", self.platform_fee_nanos)?;
        validate_optional_nanos("total_charged_nanos", self.total_charged_nanos)?;
        self.currency = self.currency.trim().to_ascii_uppercase();
        if self.currency.is_empty() {
            self.currency = default_purchase_currency();
        }
        if !is_valid_currency(&self.currency) {
            return Err(format!(
                "currency must be a 3-letter uppercase ISO-4217 code, got {:?}",
                self.currency
            ));
        }
        self.source = self.source.trim().to_ascii_lowercase();
        if self.source.is_empty() {
            self.source = default_purchase_source();
        }
        if !matches!(self.source.as_str(), "manual" | "csv" | "mpp_purchase") {
            return Err("source must be one of: manual, csv, mpp_purchase".to_string());
        }
        if self.recorded_at.trim().is_empty() {
            self.recorded_at = now_rfc3339_utc();
        }
        Ok(self)
    }
}

/// Key-level aggregate counters snapshot (`openrouter_key_snapshots`), kept
/// for reconciliation only and never used as request-level accounting.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct OpenRouterKeySnapshot {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub key_hash: Option<String>,
    #[serde(default)]
    pub observed_at: String,
    #[serde(default)]
    pub usage_nanos: Option<i64>,
    #[serde(default)]
    pub byok_usage_nanos: Option<i64>,
    #[serde(default)]
    pub usage_daily_nanos: Option<i64>,
    #[serde(default)]
    pub usage_weekly_nanos: Option<i64>,
    #[serde(default)]
    pub usage_monthly_nanos: Option<i64>,
    #[serde(default)]
    pub byok_usage_daily_nanos: Option<i64>,
    #[serde(default)]
    pub byok_usage_weekly_nanos: Option<i64>,
    #[serde(default)]
    pub byok_usage_monthly_nanos: Option<i64>,
    #[serde(default)]
    pub limit_nanos: Option<i64>,
    #[serde(default)]
    pub limit_remaining_nanos: Option<i64>,
    #[serde(default)]
    pub is_free_tier: Option<bool>,
    #[serde(default)]
    pub currency: Option<String>,
    #[serde(default)]
    pub raw_source_json: Option<Value>,
}

impl OpenRouterKeySnapshot {
    pub fn key_snapshot_key(key_hash: Option<&str>, observed_at: &str) -> Result<String, String> {
        let bucket = observed_at_bucket(observed_at)?;
        Ok(format!("or_key:{}:{bucket}", key_part(key_hash)))
    }

    pub fn normalize(mut self) -> Result<Self, String> {
        if self.observed_at.trim().is_empty() {
            return Err("observed_at must not be empty".to_string());
        }
        let computed = Self::key_snapshot_key(self.key_hash.as_deref(), &self.observed_at)?;
        let key = self
            .idempotency_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(str::to_string)
            .unwrap_or(computed);
        self.idempotency_key = Some(key.clone());
        if self.id.trim().is_empty() {
            self.id = format!("or_key_{}", fnv1a_hex(&key));
        }
        for (field, value) in [
            ("usage_nanos", self.usage_nanos),
            ("byok_usage_nanos", self.byok_usage_nanos),
            ("usage_daily_nanos", self.usage_daily_nanos),
            ("usage_weekly_nanos", self.usage_weekly_nanos),
            ("usage_monthly_nanos", self.usage_monthly_nanos),
            ("byok_usage_daily_nanos", self.byok_usage_daily_nanos),
            ("byok_usage_weekly_nanos", self.byok_usage_weekly_nanos),
            ("byok_usage_monthly_nanos", self.byok_usage_monthly_nanos),
        ] {
            validate_optional_nanos(field, value)?;
        }
        // Limits may legitimately be negative? OpenRouter documents limits as
        // non-negative credits; keep nullable and avoid fabricating values.
        validate_optional_nanos("limit_remaining_nanos", self.limit_remaining_nanos)?;
        if let Some(currency) = &self.currency {
            if !is_valid_currency(currency) {
                return Err(format!(
                    "currency must be a 3-letter uppercase ISO-4217 code, got {currency:?}"
                ));
            }
        }
        Ok(self)
    }
}

/// Additive OpenRouter persistence contract (implemented by
/// `SqliteUsageStore`; separate from [`crate::store::UsageStore`] so existing
/// store mocks/tests remain source-compatible).
pub trait OpenRouterStore {
    fn upsert_openrouter_connection(&self, conn: OpenRouterConnection) -> StoreResult<bool>;
    fn get_openrouter_connection(&self, id: &str) -> StoreResult<Option<OpenRouterConnection>>;
    fn list_openrouter_connections(&self) -> StoreResult<Vec<OpenRouterConnection>>;

    fn upsert_generation_link(&self, link: OpenRouterGenerationLink) -> StoreResult<bool>;
    fn get_generation_link(
        &self,
        generation_id: &str,
    ) -> StoreResult<Option<OpenRouterGenerationLink>>;
    fn list_generation_links(
        &self,
        lookup_status: Option<&str>,
        limit: usize,
    ) -> StoreResult<Vec<OpenRouterGenerationLink>>;
    fn update_generation_link_status(
        &self,
        generation_id: &str,
        lookup_status: &str,
        last_synced_at: &str,
    ) -> StoreResult<bool>;

    fn upsert_activity_aggregates(
        &self,
        rows: Vec<OpenRouterActivityAggregate>,
    ) -> StoreResult<IngestReport>;
    fn query_activity_aggregates(
        &self,
        q: &OpenRouterAggregateQuery,
    ) -> StoreResult<Vec<OpenRouterActivityAggregate>>;

    fn insert_credits_snapshot(&self, snap: OpenRouterCreditsSnapshot) -> StoreResult<bool>;
    fn latest_credits_snapshot(&self) -> StoreResult<Option<OpenRouterCreditsSnapshot>>;
    fn list_credits_snapshots(&self, limit: usize) -> StoreResult<Vec<OpenRouterCreditsSnapshot>>;

    fn insert_key_snapshot(&self, snap: OpenRouterKeySnapshot) -> StoreResult<bool>;
    fn latest_key_snapshot(
        &self,
        key_hash: Option<&str>,
    ) -> StoreResult<Option<OpenRouterKeySnapshot>>;

    fn insert_purchase(&self, purchase: OpenRouterCreditPurchase) -> StoreResult<bool>;
    fn list_purchases(
        &self,
        from: Option<&str>,
        to: Option<&str>,
    ) -> StoreResult<Vec<OpenRouterCreditPurchase>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_keys_are_deterministic_and_workspace_sensitive() {
        let base = OpenRouterActivityAggregate {
            activity_date: "2026-12-19".into(),
            model: "openai/gpt-x".into(),
            model_permaslug: Some("openai/gpt-x".into()),
            endpoint_id: Some("ep-1".into()),
            provider_name: Some("OpenAI".into()),
            workspace_id: None,
            ..OpenRouterActivityAggregate::default()
        };
        let a = base.clone().normalize().unwrap();
        let b = base.clone().normalize().unwrap();
        assert_eq!(a.idempotency_key, b.idempotency_key);
        assert!(a.is_aggregate);
        assert_eq!(
            a.idempotency_key.as_deref(),
            Some("or_activity:2026-12-19:openai/gpt-x:openai/gpt-x:ep-1:OpenAI:-")
        );
        let mut ws = base;
        ws.workspace_id = Some("ws-1".into());
        let c = ws.normalize().unwrap();
        assert_ne!(a.idempotency_key, c.idempotency_key);
        let non_agg = OpenRouterActivityAggregate {
            activity_date: "2026-12-19".into(),
            model: "m".into(),
            is_aggregate: false,
            ..OpenRouterActivityAggregate::default()
        };
        assert!(non_agg.normalize().is_err());
    }

    #[test]
    fn connection_rejects_raw_key_refs() {
        let raw = OpenRouterConnection {
            secret_ref: "sk-or-v1-secret".into(),
            ..OpenRouterConnection::default()
        };
        assert!(raw.normalize().is_err());
        let ok = OpenRouterConnection {
            secret_ref: "environment:OPENROUTER_API_KEY".into(),
            ..OpenRouterConnection::default()
        }
        .normalize()
        .unwrap();
        assert_eq!(ok.auth_kind, "inference");
        assert_eq!(ok.status, "active");
        assert!(!ok.id.is_empty());
    }

    #[test]
    fn credits_purchase_and_key_normalization() {
        let snap = OpenRouterCreditsSnapshot {
            observed_at: "2026-12-20T10:00:10Z".into(),
            total_credits_nanos: Some(10_000),
            total_usage_nanos: Some(4_000),
            ..OpenRouterCreditsSnapshot::default()
        }
        .normalize()
        .unwrap();
        assert_eq!(snap.remaining_credit_nanos, Some(6_000));
        assert_eq!(
            snap.idempotency_key.as_deref(),
            Some("or_credits:2026-12-20T10:00:00Z")
        );

        let purchase = OpenRouterCreditPurchase {
            external_id: Some("pay_1".into()),
            purchased_at: "2026-12-20T10:00:00Z".into(),
            credit_amount_nanos: 5_000,
            platform_fee_nanos: Some(100),
            total_charged_nanos: Some(5_100),
            ..OpenRouterCreditPurchase::default()
        }
        .normalize()
        .unwrap();
        assert_eq!(
            purchase.idempotency_key.as_deref(),
            Some("or_purchase:pay_1")
        );
        assert_eq!(purchase.source, "manual");
        assert_eq!(purchase.currency, "USD");

        let key = OpenRouterKeySnapshot {
            observed_at: "2026-12-20T10:00:10Z".into(),
            key_hash: Some("hash-1".into()),
            ..OpenRouterKeySnapshot::default()
        }
        .normalize()
        .unwrap();
        assert_eq!(
            key.idempotency_key.as_deref(),
            Some("or_key:hash-1:2026-12-20T10:00:00Z")
        );
    }
}
