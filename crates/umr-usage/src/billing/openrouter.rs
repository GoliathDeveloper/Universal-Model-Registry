//! OpenRouter billing client, typed DTOs and credential resolution (OR-1).
//!
//! Synchronous and mockable over [`BillingHttp`]. Endpoints implemented (see
//! `Markdowns/17-openrouter-integration.md` §4, docs/OpenAPI verified):
//!
//! * `GET /generation?id=<generation_id>`
//! * `GET /activity` (management key; documented `date`, `api_key_hash`,
//!   `user_id`, `group_by=workspace`, `workspace_id` — **no** `limit`/`offset`)
//! * `GET /credits`
//! * `GET /key`
//! * `GET /analytics/meta` (management key)
//! * `POST /analytics/query` (management key; needs the additive
//!   [`BillingHttp::post_json`] extension)
//!
//! The prompt/completion content endpoint is intentionally never implemented
//! and never called. All DTO fields are nullable (`Option`) and tolerate
//! missing/unknown fields; missing values stay `None` and are never
//! zero-filled. Credentials resolve from `umr-secrets` `SecretRef`s only and
//! are never serialized, logged or embedded in error messages.

use crate::billing::credentials::{scrub_secret, CredentialSource};
use crate::billing::{
    BillingCapabilities, BillingError, BillingHttp, BillingHttpResponse, PlanMetadata,
    ProviderBillingAdapter,
};
use crate::event::AllowanceSnapshot;
use crate::health::AdapterHealth;
use crate::UsageError;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use std::fmt;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;
use umr_core::secret::{SecretRef, SecretStore};
use umr_secrets::{resolve_secret, SecretStoreBackend};

/// Canonical provider/adapter id.
pub const OPENROUTER_PROVIDER_ID: &str = "openrouter";
/// Default OpenRouter API base URL (documented server in the OpenAPI spec).
pub const OPENROUTER_API_BASE: &str = "https://openrouter.ai/api/v1";
/// Environment variable holding the inference API key.
pub const OPENROUTER_API_KEY_ENV: &str = "OPENROUTER_API_KEY";
/// Environment variable holding the management API key (activity/analytics).
pub const OPENROUTER_MANAGEMENT_API_KEY_ENV: &str = "OPENROUTER_MANAGEMENT_API_KEY";
/// Keychain secret name for the inference key (`keychain:umr/openrouter`).
pub const OPENROUTER_KEYCHAIN_NAME: &str = "umr/openrouter";
/// Keychain secret name for the management key.
pub const OPENROUTER_MANAGEMENT_KEYCHAIN_NAME: &str = "umr/openrouter-management";
/// Default poll interval hint (15 minutes); OpenRouter is PAYG, not polled by
/// default and never auto-enabled.
pub const OPENROUTER_POLL_INTERVAL_SECS: u64 = 900;

const PATH_GENERATION: &str = "/generation";
const PATH_ACTIVITY: &str = "/activity";
const PATH_CREDITS: &str = "/credits";
const PATH_KEY: &str = "/key";
const PATH_ANALYTICS_META: &str = "/analytics/meta";
const PATH_ANALYTICS_QUERY: &str = "/analytics/query";

// ---------------------------------------------------------------------------
// Auth status / credential kind / endpoint capability
// ---------------------------------------------------------------------------

/// Auth/scope status for OpenRouter health reporting. Values are stable
/// lowercase strings and never carry credential material.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenRouterAuthStatus {
    Ok,
    Missing,
    Expired,
    Unauthorized,
    /// The key authenticated but lacks the management scope for the endpoint
    /// (HTTP 403).
    InsufficientScope,
}

impl OpenRouterAuthStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            OpenRouterAuthStatus::Ok => "ok",
            OpenRouterAuthStatus::Missing => "missing",
            OpenRouterAuthStatus::Expired => "expired",
            OpenRouterAuthStatus::Unauthorized => "unauthorized",
            OpenRouterAuthStatus::InsufficientScope => "insufficient_scope",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "ok" => Some(OpenRouterAuthStatus::Ok),
            "missing" => Some(OpenRouterAuthStatus::Missing),
            "expired" => Some(OpenRouterAuthStatus::Expired),
            "unauthorized" => Some(OpenRouterAuthStatus::Unauthorized),
            "insufficient_scope" => Some(OpenRouterAuthStatus::InsufficientScope),
            _ => None,
        }
    }
}

/// Record a secret-free auth status into adapter health.
pub fn record_auth_status(health: &mut AdapterHealth, status: OpenRouterAuthStatus) {
    health.auth_status = Some(status.as_str().to_string());
}

/// Which kind of OpenRouter key a credential holds. Management keys must
/// never be used for inference; inference keys cannot call management-only
/// endpoints (`/activity`, `/analytics/*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OpenRouterKeyKind {
    #[default]
    Unknown,
    Inference,
    Management,
}

impl OpenRouterKeyKind {
    pub fn as_str(self) -> &'static str {
        match self {
            OpenRouterKeyKind::Unknown => "unknown",
            OpenRouterKeyKind::Inference => "inference",
            OpenRouterKeyKind::Management => "management",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "unknown" => Some(OpenRouterKeyKind::Unknown),
            "inference" | "inference_key" => Some(OpenRouterKeyKind::Inference),
            "management" | "management_key" => Some(OpenRouterKeyKind::Management),
            _ => None,
        }
    }
}

/// Documented OpenRouter billing endpoints used by UMR.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OpenRouterEndpoint {
    Generation,
    Activity,
    Credits,
    Key,
    AnalyticsMeta,
    AnalyticsQuery,
}

impl OpenRouterEndpoint {
    /// Whether the official docs require a management API key for this
    /// endpoint (`/activity`, `/analytics/meta`, `/analytics/query`).
    pub fn requires_management_key(self) -> bool {
        matches!(
            self,
            OpenRouterEndpoint::Activity
                | OpenRouterEndpoint::AnalyticsMeta
                | OpenRouterEndpoint::AnalyticsQuery
        )
    }

    /// Whether the endpoint is inference-path and a management key must never
    /// be used for it.
    pub fn forbids_management_key(self) -> bool {
        matches!(self, OpenRouterEndpoint::Generation)
    }

    /// Whether a credential of `kind` is compatible with this endpoint.
    pub fn accepts_kind(self, kind: OpenRouterKeyKind) -> bool {
        match kind {
            OpenRouterKeyKind::Unknown => true,
            OpenRouterKeyKind::Inference => !self.requires_management_key(),
            OpenRouterKeyKind::Management => !self.forbids_management_key(),
        }
    }
}

// ---------------------------------------------------------------------------
// Credential resolution (OR-1.1)
// ---------------------------------------------------------------------------

/// Failure resolving an OpenRouter credential. Messages are fixed safe
/// descriptions and never contain key material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenRouterCredentialError {
    Missing,
    Expired,
    Malformed,
}

impl OpenRouterCredentialError {
    pub fn auth_status(&self) -> OpenRouterAuthStatus {
        match self {
            OpenRouterCredentialError::Missing | OpenRouterCredentialError::Malformed => {
                OpenRouterAuthStatus::Missing
            }
            OpenRouterCredentialError::Expired => OpenRouterAuthStatus::Expired,
        }
    }

    pub fn message(&self) -> &'static str {
        match self {
            OpenRouterCredentialError::Missing => {
                "no OpenRouter credential found (OPENROUTER_API_KEY or keychain ref)"
            }
            OpenRouterCredentialError::Expired => "OpenRouter credential expired",
            OpenRouterCredentialError::Malformed => "OpenRouter credential is empty or malformed",
        }
    }
}

impl fmt::Display for OpenRouterCredentialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message())
    }
}

impl std::error::Error for OpenRouterCredentialError {}

/// In-memory resolved OpenRouter credential. Not `Serialize`; `Debug` is
/// redacted so key material never reaches logs/errors/snapshots.
#[derive(Clone, PartialEq, Eq)]
pub struct OpenRouterCredential {
    token: String,
    source: CredentialSource,
    key_kind: OpenRouterKeyKind,
    expires_epoch: Option<i64>,
}

impl OpenRouterCredential {
    pub fn source(&self) -> &CredentialSource {
        &self.source
    }

    pub fn key_kind(&self) -> OpenRouterKeyKind {
        self.key_kind
    }

    pub fn expires_epoch(&self) -> Option<i64> {
        self.expires_epoch
    }

    /// In-memory header pair for one billing HTTP request.
    pub fn bearer_headers(&self) -> Vec<(String, String)> {
        vec![(
            "Authorization".to_string(),
            format!("Bearer {}", self.token),
        )]
    }

    /// Raw token for scrubbing transport errors; never print or store this.
    pub(crate) fn token(&self) -> &str {
        &self.token
    }
}

impl fmt::Debug for OpenRouterCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenRouterCredential")
            .field("token", &"[redacted]")
            .field("source", &self.source)
            .field("key_kind", &self.key_kind)
            .field("expires_epoch", &self.expires_epoch)
            .finish()
    }
}

/// Default inference `SecretRef` chain: environment first, then keychain.
pub fn default_secret_refs() -> Vec<SecretRef> {
    vec![
        SecretRef::new(SecretStore::Environment, OPENROUTER_API_KEY_ENV),
        SecretRef::new(SecretStore::Keychain, OPENROUTER_KEYCHAIN_NAME),
    ]
}

/// Default management `SecretRef` chain: environment first, then keychain.
pub fn default_management_secret_refs() -> Vec<SecretRef> {
    vec![
        SecretRef::new(SecretStore::Environment, OPENROUTER_MANAGEMENT_API_KEY_ENV),
        SecretRef::new(SecretStore::Keychain, OPENROUTER_MANAGEMENT_KEYCHAIN_NAME),
    ]
}

/// Resolves OpenRouter credentials from `umr-secrets` `SecretRef`s only (no
/// console-OAuth fallback exists for OpenRouter).
pub struct OpenRouterCredentialResolver {
    refs: Vec<SecretRef>,
    key_kind: OpenRouterKeyKind,
    backend: Arc<dyn SecretStoreBackend>,
}

impl fmt::Debug for OpenRouterCredentialResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenRouterCredentialResolver")
            .field("refs", &self.refs)
            .field("key_kind", &self.key_kind)
            .finish()
    }
}

impl OpenRouterCredentialResolver {
    /// Inference-key resolver with the default env/keychain ref chain.
    pub fn new(backend: Arc<dyn SecretStoreBackend>) -> Self {
        Self {
            refs: default_secret_refs(),
            key_kind: OpenRouterKeyKind::Inference,
            backend,
        }
    }

    /// Management-key resolver (`OPENROUTER_MANAGEMENT_API_KEY` / keychain).
    /// Never use this credential for inference requests.
    pub fn for_management(backend: Arc<dyn SecretStoreBackend>) -> Self {
        Self {
            refs: default_management_secret_refs(),
            key_kind: OpenRouterKeyKind::Management,
            backend,
        }
    }

    /// Override the `SecretRef` resolution chain.
    pub fn with_refs(mut self, refs: Vec<SecretRef>) -> Self {
        self.refs = refs;
        self
    }

    /// Declare which kind of key the configured refs hold.
    pub fn with_kind(mut self, key_kind: OpenRouterKeyKind) -> Self {
        self.key_kind = key_kind;
        self
    }

    pub fn refs(&self) -> &[SecretRef] {
        &self.refs
    }

    pub fn key_kind(&self) -> OpenRouterKeyKind {
        self.key_kind
    }

    /// Resolve the first non-empty secret along the configured ref chain.
    pub fn resolve(&self) -> Result<OpenRouterCredential, OpenRouterCredentialError> {
        for reference in &self.refs {
            if let Ok(value) = resolve_secret(self.backend.as_ref(), reference) {
                let trimmed = value.trim();
                if !trimmed.is_empty() {
                    return Ok(OpenRouterCredential {
                        token: trimmed.to_string(),
                        source: CredentialSource::SecretRef(reference.to_ref_string()),
                        key_kind: self.key_kind,
                        expires_epoch: None,
                    });
                }
            }
        }
        Err(OpenRouterCredentialError::Missing)
    }
}

// ---------------------------------------------------------------------------
// Typed API errors
// ---------------------------------------------------------------------------

/// Secret-free typed OpenRouter API error. Messages are fixed per category;
/// response bodies are never echoed because they may contain user text.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum OpenRouterApiError {
    #[error("openrouter api unauthorized (http {status})")]
    Unauthorized { status: u16 },
    #[error("openrouter api insufficient scope (http {status})")]
    InsufficientScope { status: u16 },
    #[error("openrouter api payment required (http {status})")]
    PaymentRequired { status: u16 },
    #[error("openrouter api resource not found (http {status})")]
    NotFound { status: u16 },
    #[error("openrouter api rate limited (http {status})")]
    RateLimited { status: u16 },
    #[error("openrouter api server error (http {status})")]
    Server { status: u16 },
    #[error("openrouter api request rejected (http {status})")]
    Client { status: u16 },
    #[error("openrouter transport error: {0}")]
    Http(String),
    #[error("openrouter response parse error: {0}")]
    Parse(String),
    #[error("openrouter configuration error: {0}")]
    Config(String),
    #[error("openrouter operation unsupported: {0}")]
    Unsupported(String),
}

impl OpenRouterApiError {
    /// HTTP status for status-mapped errors, `None` for transport/parse errors.
    pub fn status(&self) -> Option<u16> {
        match self {
            OpenRouterApiError::Unauthorized { status }
            | OpenRouterApiError::InsufficientScope { status }
            | OpenRouterApiError::PaymentRequired { status }
            | OpenRouterApiError::NotFound { status }
            | OpenRouterApiError::RateLimited { status }
            | OpenRouterApiError::Server { status }
            | OpenRouterApiError::Client { status } => Some(*status),
            OpenRouterApiError::Http(_)
            | OpenRouterApiError::Parse(_)
            | OpenRouterApiError::Config(_)
            | OpenRouterApiError::Unsupported(_) => None,
        }
    }

    /// Auth-health mapping for 401/403; `None` for non-auth failures.
    pub fn auth_status(&self) -> Option<OpenRouterAuthStatus> {
        match self {
            OpenRouterApiError::Unauthorized { .. } => Some(OpenRouterAuthStatus::Unauthorized),
            OpenRouterApiError::InsufficientScope { .. } => {
                Some(OpenRouterAuthStatus::InsufficientScope)
            }
            _ => None,
        }
    }

    pub fn is_not_found(&self) -> bool {
        matches!(self, OpenRouterApiError::NotFound { .. })
    }

    /// Whether a retry may later succeed (429, 5xx, transport failure).
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            OpenRouterApiError::RateLimited { .. }
                | OpenRouterApiError::Server { .. }
                | OpenRouterApiError::Http(_)
        )
    }

    fn from_status(status: u16) -> Self {
        match status {
            401 => OpenRouterApiError::Unauthorized { status },
            402 => OpenRouterApiError::PaymentRequired { status },
            403 => OpenRouterApiError::InsufficientScope { status },
            404 => OpenRouterApiError::NotFound { status },
            429 => OpenRouterApiError::RateLimited { status },
            400..=499 => OpenRouterApiError::Client { status },
            500..=599 => OpenRouterApiError::Server { status },
            _ => OpenRouterApiError::Client { status },
        }
    }

    fn from_billing_error(err: BillingError, token: &str) -> Self {
        let scrub = |message: String| scrub_secret(&message, token);
        match err {
            BillingError::Http(message) => OpenRouterApiError::Http(scrub(message)),
            BillingError::Status(status) => OpenRouterApiError::from_status(status),
            BillingError::Auth(_) => OpenRouterApiError::Unauthorized { status: 401 },
            BillingError::Parse(message) => OpenRouterApiError::Parse(scrub(message)),
            BillingError::Config(message) => OpenRouterApiError::Config(scrub(message)),
            BillingError::Unsupported(message) => OpenRouterApiError::Unsupported(scrub(message)),
        }
    }
}

// ---------------------------------------------------------------------------
// Lenient serde helpers (null / string-or-number tolerance, never fabricated)
// ---------------------------------------------------------------------------

fn value_to_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Number(number) => number
            .as_u64()
            .or_else(|| number.as_i64().and_then(|v| u64::try_from(v).ok()))
            .or_else(|| {
                let f = number.as_f64()?;
                if f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= u64::MAX as f64 {
                    Some(f as u64)
                } else {
                    None
                }
            }),
        Value::String(text) => {
            let trimmed = text.trim();
            trimmed.parse::<u64>().ok().or_else(|| {
                trimmed.parse::<f64>().ok().and_then(|f| {
                    if f.is_finite() && f >= 0.0 && f.fract() == 0.0 && f <= u64::MAX as f64 {
                        Some(f as u64)
                    } else {
                        None
                    }
                })
            })
        }
        _ => None,
    }
}

fn value_to_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok().filter(|f| f.is_finite()),
        _ => None,
    }
}

fn value_to_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::Number(number) => match number.as_i64() {
            Some(0) => Some(false),
            Some(1) => Some(true),
            _ => None,
        },
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn value_to_string(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

fn de_opt_u64<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(value.as_ref().and_then(value_to_u64))
}

fn de_opt_f64<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(value.as_ref().and_then(value_to_f64))
}

fn de_opt_bool<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(value.as_ref().and_then(value_to_bool))
}

fn de_opt_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(value.as_ref().and_then(value_to_string))
}

fn de_vec_lenient<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    match value {
        Some(Value::Array(items)) => Ok(items
            .into_iter()
            .filter_map(|item| serde_json::from_value(item).ok())
            .collect()),
        _ => Ok(Vec::new()),
    }
}

fn de_string_vec_lenient<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    match value {
        Some(Value::Array(items)) => Ok(items.iter().filter_map(value_to_string).collect()),
        _ => Ok(Vec::new()),
    }
}

/// JSON value whose `Debug` output is redacted (used for user-supplied
/// metadata/filters/budgets that may carry free text). Serialization remains
/// transparent for structured persistence/requests.
#[derive(Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(transparent)]
pub struct SanitizedValue(pub Value);

impl SanitizedValue {
    pub fn get(&self) -> &Value {
        &self.0
    }
}

impl fmt::Debug for SanitizedValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("\"[redacted]\"")
    }
}

impl From<Value> for SanitizedValue {
    fn from(value: Value) -> Self {
        SanitizedValue(value)
    }
}

// ---------------------------------------------------------------------------
// Generation DTO (`GET /generation?id=...`)
// ---------------------------------------------------------------------------

/// One upstream routing attempt from `provider_responses[]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct OpenRouterProviderResponse {
    #[serde(default)]
    pub provider_name: Option<String>,
    #[serde(default)]
    pub endpoint_id: Option<String>,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default, deserialize_with = "de_opt_bool")]
    pub is_byok: Option<bool>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub latency: Option<f64>,
    #[serde(default)]
    pub model_permaslug: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub status: Option<String>,
    #[serde(default)]
    pub routed_service_tier: Option<String>,
}

/// Deferred-tools (multi-turn `universal` profile) rollup. When present,
/// `cost` covers all turns while token fields cover only the final turn.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct OpenRouterDeferredToolsDetails {
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub turns: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub prompt_tokens: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub completion_tokens: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub total_tokens: Option<u64>,
}

/// `data` object of `GET /generation?id=...`. Every field is optional; missing
/// fields stay `None` (never fabricated zeros). The split
/// `upstream_inference_*_cost` lines are **not** the sum of
/// `upstream_inference_cost` and are kept separate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct OpenRouterGeneration {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(default)]
    pub parent_generation_id: Option<String>,
    #[serde(default)]
    pub spawned_by: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub created_at: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub provider_name: Option<String>,
    #[serde(default, deserialize_with = "de_vec_lenient")]
    pub provider_responses: Vec<OpenRouterProviderResponse>,
    #[serde(default, deserialize_with = "de_opt_bool")]
    pub is_byok: Option<bool>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub tokens_prompt: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub tokens_completion: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub native_tokens_prompt: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub native_tokens_completion: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub native_tokens_cached: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub native_tokens_reasoning: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub total_cost: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub usage: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub upstream_inference_cost: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub upstream_inference_prompt_cost: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub upstream_inference_completions_cost: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub upstream_inference_request_cost: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub cache_discount: Option<f64>,
    #[serde(default)]
    pub finish_reason: Option<String>,
    #[serde(default)]
    pub native_finish_reason: Option<String>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub latency: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub generation_time: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub moderation_latency: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_bool")]
    pub streamed: Option<bool>,
    #[serde(default, deserialize_with = "de_opt_bool")]
    pub cancelled: Option<bool>,
    #[serde(default)]
    pub api_type: Option<String>,
    #[serde(default)]
    pub router: Option<String>,
    #[serde(default)]
    pub service_tier: Option<String>,
    #[serde(default)]
    pub data_region: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default)]
    pub external_user: Option<String>,
    #[serde(default)]
    pub http_referer: Option<String>,
    #[serde(default)]
    pub origin: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub app_id: Option<String>,
    #[serde(default)]
    pub preset_id: Option<String>,
    #[serde(default)]
    pub response_cache_source_id: Option<String>,
    #[serde(default)]
    pub metadata: Option<SanitizedValue>,
    #[serde(default)]
    pub web_search_engine: Option<String>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub num_fetches: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub num_media_prompt: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub num_media_completion: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub num_search_results: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub billed_duration_ms: Option<u64>,
    #[serde(default)]
    pub upstream_id: Option<String>,
    #[serde(default)]
    pub deferred_tools_details: Option<OpenRouterDeferredToolsDetails>,
}

// ---------------------------------------------------------------------------
// Activity DTO (`GET /activity`)
// ---------------------------------------------------------------------------

/// Documented query parameters for `GET /activity`. There is **no**
/// `limit`/`offset` pagination and no arbitrary history range (rolling last 30
/// completed UTC days only); only a single `date` filter is supported.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct OpenRouterActivityParams {
    /// Single UTC day `YYYY-MM-DD`.
    #[serde(default)]
    pub date: Option<String>,
    #[serde(default)]
    pub api_key_hash: Option<String>,
    #[serde(default)]
    pub user_id: Option<String>,
    /// When true sends `group_by=workspace`.
    #[serde(default)]
    pub group_by_workspace: bool,
    #[serde(default)]
    pub workspace_id: Option<String>,
}

impl OpenRouterActivityParams {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_date(mut self, date: impl Into<String>) -> Self {
        self.date = Some(date.into());
        self
    }

    pub fn with_workspace_group(mut self, workspace_id: Option<String>) -> Self {
        self.group_by_workspace = true;
        self.workspace_id = workspace_id;
        self
    }
}

/// One aggregate row from `GET /activity`: daily × model × endpoint ×
/// provider (× workspace) aggregate. This is **never** a request-level row and
/// must not be converted into a `UsageEvent`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct OpenRouterActivityRow {
    #[serde(default)]
    pub date: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub model_permaslug: Option<String>,
    #[serde(default)]
    pub endpoint_id: Option<String>,
    #[serde(default)]
    pub provider_name: Option<String>,
    /// Credits spent in USD (documented convention).
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub usage: Option<f64>,
    /// BYOK inference cost in USD (external provider spend, kept separate
    /// from credits spent).
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub byok_usage_inference: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub requests: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub prompt_tokens: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub completion_tokens: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub reasoning_tokens: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub cached_tokens: Option<u64>,
    #[serde(default)]
    pub workspace_id: Option<String>,
    /// Provider-supplied aggregate marker (camelCase `isAggregate` in the
    /// dashboard export; tolerated as bool/int/string or absent).
    #[serde(
        default,
        rename = "isAggregate",
        alias = "is_aggregate",
        deserialize_with = "de_opt_bool"
    )]
    pub is_aggregate: Option<bool>,
}

impl OpenRouterActivityRow {
    /// All `/activity` rows are provider aggregates by definition. The marker
    /// defaults to `true` when the API omits `isAggregate`.
    pub fn row_is_aggregate(&self) -> bool {
        self.is_aggregate.unwrap_or(true)
    }
}

// ---------------------------------------------------------------------------
// Credits DTO (`GET /credits`)
// ---------------------------------------------------------------------------

/// `GET /credits` account-level lifetime totals (USD credits by convention, no
/// currency field, no period dimension). Grant fields are present only when
/// active grants exist.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct OpenRouterCredits {
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub total_credits: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub total_usage: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub grant_credits: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub grant_usage: Option<f64>,
}

impl OpenRouterCredits {
    /// Derived remaining balance (`total_credits − total_usage`), only when
    /// both documented fields are present. Never fabricated.
    pub fn remaining_credits(&self) -> Option<f64> {
        match (self.total_credits, self.total_usage) {
            (Some(credits), Some(usage)) => Some(credits - usage),
            _ => None,
        }
    }

    pub fn has_grants(&self) -> bool {
        self.grant_credits.is_some() || self.grant_usage.is_some()
    }
}

// ---------------------------------------------------------------------------
// Key DTO (`GET /key`)
// ---------------------------------------------------------------------------

/// `GET /key` metadata and spend counters for the current key. Never contains
/// the raw key value; fields that may carry free-form policy text use
/// `SanitizedValue` so `Debug` stays redacted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct OpenRouterKey {
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub limit: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub limit_remaining: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub limit_reset: Option<String>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub usage: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub usage_daily: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub usage_weekly: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub usage_monthly: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub byok_usage: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub byok_usage_daily: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub byok_usage_weekly: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub byok_usage_monthly: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_bool")]
    pub is_free_tier: Option<bool>,
    #[serde(default, deserialize_with = "de_opt_bool")]
    pub is_management_key: Option<bool>,
    #[serde(default, deserialize_with = "de_opt_bool")]
    pub is_provisioning_key: Option<bool>,
    #[serde(default, deserialize_with = "de_opt_bool")]
    pub include_byok_in_limit: Option<bool>,
    #[serde(default, deserialize_with = "de_vec_lenient")]
    pub budgets: Vec<SanitizedValue>,
    #[serde(default)]
    pub effective_budget: Option<SanitizedValue>,
    #[serde(default)]
    pub organization_id: Option<String>,
    #[serde(default)]
    pub workspace_id: Option<String>,
    #[serde(default, deserialize_with = "de_string_vec_lenient")]
    pub allowed_data_regions: Vec<String>,
    #[serde(default)]
    pub data_policy: Option<SanitizedValue>,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub expires_at: Option<String>,
    #[serde(default)]
    pub rate_limit: Option<SanitizedValue>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub free_model_daily_requests: Option<u64>,
    #[serde(default)]
    pub creator_user_id: Option<String>,
}

// ---------------------------------------------------------------------------
// Analytics metadata + query DTOs (`GET /analytics/meta`, `POST /analytics/query`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct OpenRouterAnalyticsMetric {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub display_label: Option<String>,
    #[serde(default, deserialize_with = "de_opt_bool")]
    pub is_rate: Option<bool>,
    #[serde(default)]
    pub display_format: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct OpenRouterAnalyticsDimension {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub display_label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct OpenRouterAnalyticsOperator {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub value_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct OpenRouterAnalyticsGranularity {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub display_label: Option<String>,
}

/// Dynamically served analytics catalog. Must be fetched and cached rather
/// than hard-coding a metric/dimension catalog.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct OpenRouterAnalyticsMeta {
    #[serde(default, deserialize_with = "de_vec_lenient")]
    pub metrics: Vec<OpenRouterAnalyticsMetric>,
    #[serde(default, deserialize_with = "de_vec_lenient")]
    pub dimensions: Vec<OpenRouterAnalyticsDimension>,
    #[serde(default, deserialize_with = "de_vec_lenient")]
    pub operators: Vec<OpenRouterAnalyticsOperator>,
    #[serde(default, deserialize_with = "de_vec_lenient")]
    pub granularities: Vec<OpenRouterAnalyticsGranularity>,
}

impl OpenRouterAnalyticsMeta {
    pub fn metric_names(&self) -> Vec<&str> {
        self.metrics
            .iter()
            .filter_map(|metric| metric.name.as_deref())
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct OpenRouterAnalyticsFilter {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dimension: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<SanitizedValue>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct OpenRouterAnalyticsTimeRange {
    /// RFC3339 UTC timestamp with seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct OpenRouterAnalyticsOrderBy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<String>,
}

/// Request body for `POST /analytics/query` (documented shape; nullable
/// optionals are omitted when `None`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct OpenRouterAnalyticsQueryRequest {
    #[serde(default)]
    pub metrics: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dimensions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filters: Vec<OpenRouterAnalyticsFilter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub granularity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_range: Option<OpenRouterAnalyticsTimeRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order_by: Option<OpenRouterAnalyticsOrderBy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group_limit: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_tag_key: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub classifier_dimensions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub classifier_filters: Vec<SanitizedValue>,
}

/// One analytics result row with dynamically named dimension/metric columns.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct OpenRouterAnalyticsRow {
    #[serde(flatten)]
    pub fields: Map<String, Value>,
}

impl OpenRouterAnalyticsRow {
    /// Raw value for a column name.
    pub fn value(&self, key: &str) -> Option<&Value> {
        self.fields.get(key)
    }

    /// Parse a count-like column tolerating string or numeric encodings
    /// (the API may return count metrics as strings).
    pub fn count(&self, key: &str) -> Option<u64> {
        self.fields.get(key).and_then(value_to_u64)
    }

    /// Parse a numeric column tolerating string or numeric encodings.
    pub fn number(&self, key: &str) -> Option<f64> {
        self.fields.get(key).and_then(value_to_f64)
    }

    /// Parse a string column tolerating numeric encodings.
    pub fn text(&self, key: &str) -> Option<String> {
        self.fields.get(key).and_then(value_to_string)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct OpenRouterAnalyticsQueryMetadata {
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub query_time_ms: Option<f64>,
    #[serde(default, deserialize_with = "de_opt_u64")]
    pub row_count: Option<u64>,
    #[serde(default, deserialize_with = "de_opt_bool")]
    pub truncated: Option<bool>,
}

/// `data` object of `POST /analytics/query`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct OpenRouterAnalyticsQueryResponse {
    #[serde(default, deserialize_with = "de_vec_lenient")]
    pub data: Vec<OpenRouterAnalyticsRow>,
    #[serde(default)]
    pub metadata: OpenRouterAnalyticsQueryMetadata,
    #[serde(default, deserialize_with = "de_vec_lenient")]
    pub warnings: Vec<SanitizedValue>,
    #[serde(default, rename = "cachedAt", alias = "cached_at")]
    pub cached_at: Option<String>,
}

impl OpenRouterAnalyticsQueryResponse {
    /// `true` only when the server explicitly reported truncation; `None`
    /// when the flag was absent.
    pub fn is_truncated(&self) -> Option<bool> {
        self.metadata.truncated
    }
}

// ---------------------------------------------------------------------------
// URL / JSON helpers
// ---------------------------------------------------------------------------

fn encode_query_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            other => {
                out.push('%');
                out.push_str(&format!("{other:02X}"));
            }
        }
    }
    out
}

fn is_valid_activity_date(date: &str) -> bool {
    let bytes = date.as_bytes();
    bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(idx, b)| idx == 4 || idx == 7 || b.is_ascii_digit())
}

fn parse_json_body(body: &str) -> Result<Value, OpenRouterApiError> {
    serde_json::from_str(body).map_err(|err| {
        OpenRouterApiError::Parse(format!(
            "invalid openrouter response json (line {}, column {})",
            err.line(),
            err.column()
        ))
    })
}

/// Extract the documented `data` member of an OpenRouter envelope. The raw
/// body is never included in errors.
fn extract_data(value: Value) -> Result<Value, OpenRouterApiError> {
    match value {
        Value::Object(mut map) => map.remove("data").ok_or_else(|| {
            OpenRouterApiError::Parse("openrouter response missing data field".into())
        }),
        _ => Err(OpenRouterApiError::Parse(
            "openrouter response root is not an object".into(),
        )),
    }
}

fn decode_data<T: DeserializeOwned>(value: Value) -> Result<T, OpenRouterApiError> {
    serde_json::from_value(value)
        .map_err(|_| OpenRouterApiError::Parse("openrouter response data schema mismatch".into()))
}

// ---------------------------------------------------------------------------
// Client (OR-1.2)
// ---------------------------------------------------------------------------

/// Synchronous OpenRouter billing client over the mockable [`BillingHttp`].
/// Holds no credential material; each call takes an
/// [`OpenRouterCredential`] resolved via [`OpenRouterCredentialResolver`].
pub struct OpenRouterClient {
    base_url: String,
    http: Arc<dyn BillingHttp>,
}

impl fmt::Debug for OpenRouterClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenRouterClient")
            .field("base_url", &self.base_url)
            .finish()
    }
}

impl OpenRouterClient {
    pub fn new(http: Arc<dyn BillingHttp>) -> Self {
        Self {
            base_url: OPENROUTER_API_BASE.to_string(),
            http,
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn endpoint_url(&self, path: &str) -> String {
        format!("{}{}", self.base_url.trim_end_matches('/'), path)
    }

    fn handle_response(response: BillingHttpResponse) -> Result<Value, OpenRouterApiError> {
        if !(200..=299).contains(&response.status) {
            return Err(OpenRouterApiError::from_status(response.status));
        }
        parse_json_body(&response.body)
    }

    fn get_data(
        &self,
        credential: &OpenRouterCredential,
        path_and_query: &str,
    ) -> Result<Value, OpenRouterApiError> {
        let url = self.endpoint_url(path_and_query);
        let headers = credential.bearer_headers();
        let response = self
            .http
            .get(&url, &headers)
            .map_err(|err| OpenRouterApiError::from_billing_error(err, credential.token()))?;
        Self::handle_response(response)
    }

    fn post_data(
        &self,
        credential: &OpenRouterCredential,
        path: &str,
        body: &Value,
    ) -> Result<Value, OpenRouterApiError> {
        let url = self.endpoint_url(path);
        let mut headers = credential.bearer_headers();
        headers.push(("Content-Type".to_string(), "application/json".to_string()));
        let response = self
            .http
            .post_json(&url, &headers, body)
            .map_err(|err| OpenRouterApiError::from_billing_error(err, credential.token()))?;
        Self::handle_response(response)
    }

    /// `GET /generation?id=<generation_id>` — single generation lookup. A 404
    /// surfaces as [`OpenRouterApiError::NotFound`].
    pub fn get_generation(
        &self,
        credential: &OpenRouterCredential,
        generation_id: &str,
    ) -> Result<OpenRouterGeneration, OpenRouterApiError> {
        let id = generation_id.trim();
        if id.is_empty() {
            return Err(OpenRouterApiError::Config(
                "generation id must not be empty".into(),
            ));
        }
        let path = format!("{PATH_GENERATION}?id={}", encode_query_component(id));
        let value = self.get_data(credential, &path)?;
        let data = extract_data(value)?;
        decode_data(data)
    }

    /// `GET /activity` with documented filters only (no pagination).
    pub fn get_activity(
        &self,
        credential: &OpenRouterCredential,
        params: &OpenRouterActivityParams,
    ) -> Result<Vec<OpenRouterActivityRow>, OpenRouterApiError> {
        let mut query: Vec<String> = Vec::new();
        if let Some(date) = &params.date {
            if !is_valid_activity_date(date) {
                return Err(OpenRouterApiError::Config(
                    "activity date must be YYYY-MM-DD".into(),
                ));
            }
            query.push(format!("date={}", encode_query_component(date)));
        }
        if let Some(api_key_hash) = &params.api_key_hash {
            query.push(format!(
                "api_key_hash={}",
                encode_query_component(api_key_hash)
            ));
        }
        if let Some(user_id) = &params.user_id {
            query.push(format!("user_id={}", encode_query_component(user_id)));
        }
        if params.group_by_workspace {
            query.push("group_by=workspace".to_string());
        }
        if let Some(workspace_id) = &params.workspace_id {
            query.push(format!(
                "workspace_id={}",
                encode_query_component(workspace_id)
            ));
        }
        let path = if query.is_empty() {
            PATH_ACTIVITY.to_string()
        } else {
            format!("{PATH_ACTIVITY}?{}", query.join("&"))
        };
        let value = self.get_data(credential, &path)?;
        let data = extract_data(value)?;
        decode_data(data)
    }

    /// `GET /credits` — account-level lifetime credit totals.
    pub fn get_credits(
        &self,
        credential: &OpenRouterCredential,
    ) -> Result<OpenRouterCredits, OpenRouterApiError> {
        let value = self.get_data(credential, PATH_CREDITS)?;
        let data = extract_data(value)?;
        decode_data(data)
    }

    /// `GET /key` — current key metadata and spend counters (never the key).
    pub fn get_key(
        &self,
        credential: &OpenRouterCredential,
    ) -> Result<OpenRouterKey, OpenRouterApiError> {
        let value = self.get_data(credential, PATH_KEY)?;
        let data = extract_data(value)?;
        decode_data(data)
    }

    /// `GET /analytics/meta` — dynamic metrics/dimensions/operators catalog.
    pub fn get_analytics_meta(
        &self,
        credential: &OpenRouterCredential,
    ) -> Result<OpenRouterAnalyticsMeta, OpenRouterApiError> {
        let value = self.get_data(credential, PATH_ANALYTICS_META)?;
        let data = extract_data(value)?;
        decode_data(data)
    }

    /// `POST /analytics/query` — programmatic activity explore query. Uses the
    /// additive [`BillingHttp::post_json`] extension; GET-only transports
    /// surface [`OpenRouterApiError::Unsupported`].
    pub fn query_analytics(
        &self,
        credential: &OpenRouterCredential,
        request: &OpenRouterAnalyticsQueryRequest,
    ) -> Result<OpenRouterAnalyticsQueryResponse, OpenRouterApiError> {
        if request.metrics.is_empty() {
            return Err(OpenRouterApiError::Config(
                "analytics query requires at least one metric".into(),
            ));
        }
        let body = serde_json::to_value(request).map_err(|err| {
            OpenRouterApiError::Config(format!(
                "analytics query serialization failed: {:?}",
                err.classify()
            ))
        })?;
        let value = self.post_data(credential, PATH_ANALYTICS_QUERY, &body)?;
        let data = extract_data(value)?;
        decode_data(data)
    }
}

// ---------------------------------------------------------------------------
// Provider billing adapter (capability declaration only; OR-3/OR-5 consume
// the client directly)
// ---------------------------------------------------------------------------

/// OpenRouter [`ProviderBillingAdapter`] declaration. OpenRouter is pay-as-you-
/// go and exposes no subscription allowance or plan metadata API, so the
/// allowance/plan methods honestly report [`UsageError::Unsupported`]; billing
/// work happens through [`OpenRouterClient`].
pub struct OpenRouterBillingAdapter {
    provider_id: String,
    base_url: String,
    resolver: OpenRouterCredentialResolver,
    poll_interval: Duration,
}

impl OpenRouterBillingAdapter {
    pub fn new(resolver: OpenRouterCredentialResolver) -> Self {
        Self {
            provider_id: OPENROUTER_PROVIDER_ID.to_string(),
            base_url: OPENROUTER_API_BASE.to_string(),
            resolver,
            poll_interval: Duration::from_secs(OPENROUTER_POLL_INTERVAL_SECS),
        }
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.base_url = base_url.into();
        self
    }

    pub fn with_poll_interval(mut self, interval: Duration) -> Self {
        self.poll_interval = interval;
        self
    }

    pub fn resolver(&self) -> &OpenRouterCredentialResolver {
        &self.resolver
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Build a client bound to the supplied transport for this adapter.
    pub fn client(&self, http: Arc<dyn BillingHttp>) -> OpenRouterClient {
        OpenRouterClient::new(http).with_base_url(self.base_url.clone())
    }
}

impl ProviderBillingAdapter for OpenRouterBillingAdapter {
    fn provider_id(&self) -> &str {
        &self.provider_id
    }

    fn capabilities(&self) -> BillingCapabilities {
        BillingCapabilities {
            usage_endpoint: None,
            windows: Vec::new(),
            models_endpoint: None,
            plan_metadata: false,
        }
    }

    fn fetch_allowance(
        &self,
        _http: &dyn BillingHttp,
    ) -> Result<Vec<AllowanceSnapshot>, UsageError> {
        Err(UsageError::Unsupported(
            "openrouter exposes no subscription allowance endpoint; use the credits/generation/activity client"
                .to_string(),
        ))
    }

    fn fetch_plan_metadata(
        &self,
        _http: &dyn BillingHttp,
    ) -> Result<Vec<PlanMetadata>, UsageError> {
        Err(UsageError::Unsupported(
            "openrouter exposes no plan metadata endpoint; use the analytics metadata client"
                .to_string(),
        ))
    }

    fn poll_interval(&self) -> Duration {
        self.poll_interval
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::billing::credentials::AuthStatus;
    use std::sync::Mutex;
    use umr_secrets::InMemorySecretStore;

    const FIX_GEN_CREDIT: &str = include_str!(
        "../../../umr-adapters/tests/fixtures/usage/openrouter_generation_credit.json"
    );
    const FIX_GEN_BYOK: &str = include_str!(
        "../../../umr-adapters/tests/fixtures/usage/openrouter_generation_byok_fallbacks.json"
    );
    const FIX_GEN_DEFERRED: &str = include_str!(
        "../../../umr-adapters/tests/fixtures/usage/openrouter_generation_deferred_tools.json"
    );
    const FIX_GEN_MISSING: &str = include_str!(
        "../../../umr-adapters/tests/fixtures/usage/openrouter_generation_missing.json"
    );
    const FIX_ACTIVITY: &str =
        include_str!("../../../umr-adapters/tests/fixtures/usage/openrouter_activity_multi.json");
    const FIX_CREDITS_GRANTS: &str =
        include_str!("../../../umr-adapters/tests/fixtures/usage/openrouter_credits_grants.json");
    const FIX_CREDITS_NO_GRANTS: &str = include_str!(
        "../../../umr-adapters/tests/fixtures/usage/openrouter_credits_no_grants.json"
    );
    const FIX_KEY: &str =
        include_str!("../../../umr-adapters/tests/fixtures/usage/openrouter_key.json");
    const FIX_ANALYTICS_META: &str =
        include_str!("../../../umr-adapters/tests/fixtures/usage/openrouter_analytics_meta.json");
    const FIX_ANALYTICS_QUERY: &str =
        include_str!("../../../umr-adapters/tests/fixtures/usage/openrouter_analytics_query.json");
    const FIX_RESPONSE_COST: &str = include_str!(
        "../../../umr-adapters/tests/fixtures/usage/openrouter_response_cost_details.json"
    );

    const CREDENTIAL_CANARY: &str = "sk-or-v1-SYNTHETIC_CANARY_NEVER_LEAK_0001";
    const PROMPT_CANARY: &str = "UMR_PROMPT_CANARY_SYNTHETIC_openrouter_response_cost_details";

    /// GET-only fake, used to prove existing-style adapters still compile and
    /// the default `post_json` reports `Unsupported`.
    struct GetOnlyHttp {
        status: u16,
        body: String,
    }

    impl GetOnlyHttp {
        fn new(status: u16, body: impl Into<String>) -> Self {
            Self {
                status,
                body: body.into(),
            }
        }
    }

    impl BillingHttp for GetOnlyHttp {
        fn get(
            &self,
            _url: &str,
            _headers: &[(String, String)],
        ) -> Result<BillingHttpResponse, BillingError> {
            Ok(BillingHttpResponse {
                status: self.status,
                headers: Vec::new(),
                body: self.body.clone(),
            })
        }
    }

    /// Recording fake implementing both GET and `post_json`.
    struct FakeHttp {
        status: u16,
        body: String,
        get_error: Option<BillingError>,
        requests: Mutex<Vec<(String, String, String, Value)>>,
    }

    impl FakeHttp {
        fn ok(body: impl Into<String>) -> Self {
            Self {
                status: 200,
                body: body.into(),
                get_error: None,
                requests: Mutex::new(Vec::new()),
            }
        }

        fn status(status: u16, body: impl Into<String>) -> Self {
            Self {
                status,
                body: body.into(),
                get_error: None,
                requests: Mutex::new(Vec::new()),
            }
        }

        fn failure(err: BillingError) -> Self {
            Self {
                status: 200,
                body: String::new(),
                get_error: Some(err),
                requests: Mutex::new(Vec::new()),
            }
        }

        fn recorded(&self) -> Vec<(String, String, String, Value)> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl BillingHttp for FakeHttp {
        fn get(
            &self,
            url: &str,
            headers: &[(String, String)],
        ) -> Result<BillingHttpResponse, BillingError> {
            self.requests.lock().unwrap().push((
                "GET".to_string(),
                url.to_string(),
                headers
                    .iter()
                    .map(|(k, v)| format!("{k}: {v}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
                Value::Null,
            ));
            if let Some(err) = &self.get_error {
                return Err(err.clone());
            }
            Ok(BillingHttpResponse {
                status: self.status,
                headers: Vec::new(),
                body: self.body.clone(),
            })
        }

        fn post_json(
            &self,
            url: &str,
            headers: &[(String, String)],
            body: &Value,
        ) -> Result<BillingHttpResponse, BillingError> {
            self.requests.lock().unwrap().push((
                "POST".to_string(),
                url.to_string(),
                headers
                    .iter()
                    .map(|(k, v)| format!("{k}: {v}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
                body.clone(),
            ));
            if let Some(err) = &self.get_error {
                return Err(err.clone());
            }
            Ok(BillingHttpResponse {
                status: self.status,
                headers: Vec::new(),
                body: self.body.clone(),
            })
        }
    }

    fn credential() -> OpenRouterCredential {
        OpenRouterCredential {
            token: CREDENTIAL_CANARY.to_string(),
            source: CredentialSource::SecretRef("environment:UMR_TEST_OPENROUTER_KEY".to_string()),
            key_kind: OpenRouterKeyKind::Inference,
            expires_epoch: None,
        }
    }

    fn test_client(http: Arc<dyn BillingHttp>) -> OpenRouterClient {
        OpenRouterClient::new(http)
    }

    // -- OR-1.1 credential resolution ------------------------------------

    #[test]
    fn credential_resolver_defaults_refs_and_kinds() {
        let refs = default_secret_refs();
        assert_eq!(refs[0].to_ref_string(), "environment:OPENROUTER_API_KEY");
        assert_eq!(refs[1].to_ref_string(), "keychain:umr/openrouter");
        let management = default_management_secret_refs();
        assert_eq!(
            management[0].to_ref_string(),
            "environment:OPENROUTER_MANAGEMENT_API_KEY"
        );
        assert_eq!(
            management[1].to_ref_string(),
            "keychain:umr/openrouter-management"
        );

        let backend = Arc::new(InMemorySecretStore::new());
        let inference = OpenRouterCredentialResolver::new(backend.clone());
        assert_eq!(inference.key_kind(), OpenRouterKeyKind::Inference);
        let management = OpenRouterCredentialResolver::for_management(backend);
        assert_eq!(management.key_kind(), OpenRouterKeyKind::Management);

        // capability matrix
        assert!(OpenRouterEndpoint::Generation.accepts_kind(OpenRouterKeyKind::Inference));
        assert!(!OpenRouterEndpoint::Activity.accepts_kind(OpenRouterKeyKind::Inference));
        assert!(!OpenRouterEndpoint::AnalyticsQuery.accepts_kind(OpenRouterKeyKind::Inference));
        assert!(!OpenRouterEndpoint::Generation.accepts_kind(OpenRouterKeyKind::Management));
        assert!(OpenRouterEndpoint::Activity.accepts_kind(OpenRouterKeyKind::Management));
        assert!(OpenRouterEndpoint::Credits.accepts_kind(OpenRouterKeyKind::Inference));
        assert!(OpenRouterEndpoint::Key.accepts_kind(OpenRouterKeyKind::Management));
        assert!(OpenRouterEndpoint::Activity.requires_management_key());
        assert!(OpenRouterEndpoint::Generation.forbids_management_key());
        assert!(OpenRouterEndpoint::Activity.accepts_kind(OpenRouterKeyKind::Unknown));
    }

    #[test]
    fn credential_resolves_from_keychain_ref_redacted_and_not_serialized() {
        let backend = Arc::new(InMemorySecretStore::new());
        let reference = SecretRef::new(SecretStore::Keychain, OPENROUTER_KEYCHAIN_NAME);
        backend
            .write(reference.store, &reference.key, CREDENTIAL_CANARY)
            .unwrap();
        let resolver = OpenRouterCredentialResolver::new(backend).with_refs(vec![
            SecretRef::new(SecretStore::Environment, "UMR_TEST_UNSET_OPENROUTER_ENV_X"),
            reference,
        ]);
        let cred = resolver.resolve().expect("credential");
        assert_eq!(
            cred.source(),
            &CredentialSource::SecretRef("keychain:umr/openrouter".to_string())
        );
        assert_eq!(cred.key_kind(), OpenRouterKeyKind::Inference);
        let headers = cred.bearer_headers();
        assert_eq!(headers[0].0, "Authorization");
        assert_eq!(headers[0].1, format!("Bearer {CREDENTIAL_CANARY}"));
        let debug = format!("{cred:?}");
        assert!(!debug.contains(CREDENTIAL_CANARY));
        assert!(debug.contains("redacted"));
        // There is no Serialize impl: credential can only be Debug-printed.
        let debug_resolver = format!("{resolver:?}");
        assert!(!debug_resolver.contains(CREDENTIAL_CANARY));
    }

    #[test]
    fn credential_resolves_from_environment_and_maps_missing_safely() {
        std::env::set_var("UMR_TEST_OPENROUTER_ENV_CANARY", CREDENTIAL_CANARY);
        let backend = Arc::new(InMemorySecretStore::new());
        let resolver = OpenRouterCredentialResolver::new(backend.clone())
            .with_refs(vec![SecretRef::new(
                SecretStore::Environment,
                "UMR_TEST_OPENROUTER_ENV_CANARY",
            )])
            .with_kind(OpenRouterKeyKind::Management);
        let cred = resolver.resolve().expect("credential");
        assert_eq!(
            cred.source(),
            &CredentialSource::SecretRef("environment:UMR_TEST_OPENROUTER_ENV_CANARY".to_string())
        );
        assert_eq!(cred.key_kind(), OpenRouterKeyKind::Management);
        std::env::remove_var("UMR_TEST_OPENROUTER_ENV_CANARY");

        let missing = OpenRouterCredentialResolver::new(backend).with_refs(vec![SecretRef::new(
            SecretStore::Environment,
            "UMR_TEST_OPENROUTER_MISSING_ENV_XYZ",
        )]);
        let err = missing.resolve().expect_err("missing");
        assert_eq!(err, OpenRouterCredentialError::Missing);
        assert_eq!(err.auth_status(), OpenRouterAuthStatus::Missing);
        assert_eq!(err.auth_status().as_str(), "missing");
        assert!(!err.message().is_empty());
        assert!(!format!("{err:?}").contains(CREDENTIAL_CANARY));

        let mut health = AdapterHealth::new("openrouter", "openrouter-billing-v1");
        record_auth_status(&mut health, err.auth_status());
        assert_eq!(health.auth_status.as_deref(), Some("missing"));
    }

    #[test]
    fn auth_status_roundtrip_includes_insufficient_scope() {
        for status in [
            OpenRouterAuthStatus::Ok,
            OpenRouterAuthStatus::Missing,
            OpenRouterAuthStatus::Expired,
            OpenRouterAuthStatus::Unauthorized,
            OpenRouterAuthStatus::InsufficientScope,
        ] {
            assert_eq!(
                OpenRouterAuthStatus::parse_str(status.as_str()),
                Some(status)
            );
        }
        assert_eq!(
            OpenRouterAuthStatus::parse_str("insufficient_scope"),
            Some(OpenRouterAuthStatus::InsufficientScope)
        );
        // Shared credentials::AuthStatus vocabulary remains compatible.
        assert_eq!(
            AuthStatus::parse_str("unauthorized"),
            Some(AuthStatus::Unauthorized)
        );
    }

    // -- OR-1.2 POST extension + client -----------------------------------

    #[test]
    fn default_post_json_reports_unsupported_for_get_only_transport() {
        let http = GetOnlyHttp::new(200, "{}");
        let err = http
            .post_json(
                "https://openrouter.ai/api/v1/analytics/query",
                &[],
                &serde_json::json!({"metrics":["request_count"]}),
            )
            .expect_err("post unsupported");
        assert!(matches!(err, BillingError::Unsupported(_)));
        // Existing BillingError -> UsageError mapping preserved.
        let usage: UsageError = err.into();
        assert!(matches!(usage, UsageError::Unsupported(_)));
    }

    #[test]
    fn get_generation_credit_fixture_maps_documented_fields() {
        let http = Arc::new(FakeHttp::ok(FIX_GEN_CREDIT));
        let client = test_client(http.clone());
        let generation = client
            .get_generation(&credential(), "gen-synth-or-credit-0001")
            .expect("generation");
        let request = &http.recorded()[0];
        assert_eq!(request.0, "GET");
        assert_eq!(
            request.1,
            "https://openrouter.ai/api/v1/generation?id=gen-synth-or-credit-0001"
        );
        assert!(request.2.contains("Authorization: Bearer"));

        assert_eq!(generation.id.as_deref(), Some("gen-synth-or-credit-0001"));
        assert_eq!(
            generation.request_id.as_deref(),
            Some("req-synth-or-credit-0001")
        );
        assert_eq!(generation.model.as_deref(), Some("example/model-beta"));
        assert_eq!(
            generation.provider_name.as_deref(),
            Some("Example Provider Alpha")
        );
        assert_eq!(generation.provider_responses.len(), 1);
        let attempt = &generation.provider_responses[0];
        assert_eq!(attempt.status.as_deref(), Some("200"));
        assert_eq!(attempt.is_byok, Some(false));
        assert_eq!(attempt.endpoint_id.as_deref(), Some("ep-synth-alpha-01"));
        assert_eq!(generation.is_byok, Some(false));
        assert_eq!(generation.tokens_prompt, Some(1500));
        assert_eq!(generation.tokens_completion, Some(420));
        assert_eq!(generation.native_tokens_cached, Some(200));
        assert_eq!(generation.native_tokens_reasoning, Some(64));
        assert_eq!(generation.total_cost, Some(0.0006504));
        assert_eq!(generation.usage, Some(0.0006504));
        assert_eq!(generation.latency, Some(0.42));
        assert_eq!(generation.generation_time, Some(1.83));
        assert_eq!(generation.streamed, Some(false));
        assert_eq!(generation.cancelled, Some(false));
        assert_eq!(generation.finish_reason.as_deref(), Some("stop"));
        assert_eq!(generation.api_type.as_deref(), Some("chat.completions"));
        assert_eq!(generation.router.as_deref(), Some("openrouter"));
        assert_eq!(generation.service_tier.as_deref(), Some("standard"));
        assert_eq!(generation.data_region.as_deref(), Some("us"));
        assert_eq!(generation.session_id.as_deref(), Some("sess-synth-or-0001"));
        assert_eq!(generation.workspace_id.as_deref(), Some("ws-synth-or-0001"));
        assert_eq!(
            generation.upstream_id.as_deref(),
            Some("upstream-synth-or-0001")
        );
        assert_eq!(generation.billed_duration_ms, None);
        assert_eq!(generation.response_cache_source_id, None);
        let metadata = generation.metadata.as_ref().expect("metadata");
        assert_eq!(
            metadata.get().get("umr_trace").and_then(Value::as_str),
            Some("trace-synth-or-0001")
        );
        let debug = format!("{generation:?}");
        assert!(!debug.contains("trace-synth-or-0001"));
    }

    #[test]
    fn generation_byok_fallbacks_keep_upstream_cost_and_splits_separate() {
        let http = Arc::new(FakeHttp::ok(FIX_GEN_BYOK));
        let generation = test_client(http)
            .get_generation(&credential(), "gen-synth-or-byok-0002")
            .expect("byok generation");
        assert_eq!(generation.is_byok, Some(true));
        assert_eq!(generation.upstream_inference_cost, Some(0.0123));
        let prompt_cost = generation
            .upstream_inference_prompt_cost
            .expect("prompt split");
        let completion_cost = generation
            .upstream_inference_completions_cost
            .expect("completion split");
        let request_cost = generation
            .upstream_inference_request_cost
            .expect("request split");
        // Documented: split lines are NOT the sum of upstream_inference_cost.
        assert!((prompt_cost + completion_cost + request_cost - 0.0117).abs() < 1e-12);
        assert_ne!(
            (prompt_cost + completion_cost + request_cost),
            generation.upstream_inference_cost.unwrap()
        );
        assert_eq!(generation.cache_discount, Some(0.0005));
        assert_eq!(generation.upstream_inference_cost, Some(0.0123));
        assert_eq!(generation.total_cost, Some(0.0));
        assert_eq!(
            generation.provider_name.as_deref(),
            Some("Example Provider Beta")
        );
        assert_eq!(generation.provider_responses.len(), 2);
        assert_eq!(
            generation.provider_responses[0].status.as_deref(),
            Some("429")
        );
        assert_eq!(
            generation.provider_responses[0].provider_name.as_deref(),
            Some("Example Provider Alpha")
        );
        assert_eq!(
            generation.provider_responses[1].status.as_deref(),
            Some("200")
        );
        assert_eq!(
            generation.provider_responses[1].provider_name.as_deref(),
            Some("Example Provider Beta")
        );
        assert_eq!(
            generation.provider_responses[1]
                .routed_service_tier
                .as_deref(),
            Some("priority")
        );
        assert_eq!(generation.streamed, Some(true));
        assert_eq!(generation.finish_reason.as_deref(), Some("length"));
        assert_eq!(
            generation.native_finish_reason.as_deref(),
            Some("max_tokens")
        );
        assert_eq!(generation.moderation_latency, None);
        assert_eq!(generation.data_region, None);
        assert_eq!(generation.session_id, None);
        assert_eq!(generation.metadata, None);
    }

    #[test]
    fn generation_deferred_tools_preserves_parent_link_and_details() {
        let http = Arc::new(FakeHttp::ok(FIX_GEN_DEFERRED));
        let generation = test_client(http)
            .get_generation(&credential(), "gen-synth-or-deferred-child-0003")
            .expect("deferred generation");
        assert_eq!(
            generation.parent_generation_id.as_deref(),
            Some("gen-synth-or-deferred-parent-0003")
        );
        assert_eq!(generation.spawned_by.as_deref(), Some("tool_search"));
        assert_eq!(generation.total_cost, Some(0.0041));
        let deferred = generation
            .deferred_tools_details
            .as_ref()
            .expect("deferred details");
        assert_eq!(deferred.turns, Some(5));
        assert_eq!(deferred.prompt_tokens, Some(4500));
        assert_eq!(deferred.completion_tokens, Some(600));
        assert_eq!(deferred.total_tokens, Some(5100));
        // Final-turn tokens stay distinct from deferred rollup tokens.
        assert_eq!(generation.tokens_prompt, Some(900));
        assert_eq!(generation.tokens_completion, Some(120));
    }

    #[test]
    fn generation_missing_fields_stay_null_and_404_error_shape_is_documented() {
        let value: Value = serde_json::from_str(FIX_GEN_MISSING).expect("fixture json");
        let http = Arc::new(FakeHttp::ok(
            serde_json::json!({ "data": value["data"].clone() }).to_string(),
        ));
        let generation = test_client(http)
            .get_generation(&credential(), "gen-synth-or-partial-0004")
            .expect("partial generation");
        assert_eq!(generation.id.as_deref(), Some("gen-synth-or-partial-0004"));
        assert_eq!(generation.tokens_prompt, Some(10));
        assert_eq!(generation.total_cost, None);
        assert_eq!(generation.usage, None);
        assert_eq!(generation.provider_name, None);
        assert_eq!(generation.finish_reason, None);
        assert_eq!(generation.tokens_completion, None);
        assert_eq!(generation.generation_time, None);
        assert_eq!(generation.is_byok, None);
        assert!(generation.provider_responses.is_empty());
        assert!(generation.deferred_tools_details.is_none());
        // 404 error body shape -> typed NotFound, status preserved.
        let not_found_body = value["not_found_error"].to_string();
        let http = Arc::new(FakeHttp::status(404, not_found_body));
        let err = test_client(http)
            .get_generation(&credential(), "gen-synth-missing")
            .expect_err("404");
        assert!(err.is_not_found());
        assert_eq!(err.status(), Some(404));
        assert!(err.auth_status().is_none());
        assert!(!err.is_retryable());
    }

    #[test]
    fn activity_fixture_parses_multi_day_model_provider_workspace_rows() {
        let http = Arc::new(FakeHttp::ok(FIX_ACTIVITY));
        let client = test_client(http.clone());
        let params = OpenRouterActivityParams::new()
            .with_date("2026-12-19")
            .with_workspace_group(Some("ws-synth-or-0001".to_string()));
        let rows = client
            .get_activity(&credential(), &params)
            .expect("activity");
        assert_eq!(rows.len(), 4);
        let request = &http.recorded()[0];
        assert_eq!(
            request.1,
            "https://openrouter.ai/api/v1/activity?date=2026-12-19&group_by=workspace&workspace_id=ws-synth-or-0001"
        );
        assert!(!request.1.contains("limit="));
        assert!(!request.1.contains("offset="));
        assert_eq!(rows[0].date.as_deref(), Some("2026-12-18"));
        assert_eq!(rows[0].model.as_deref(), Some("example/model-beta"));
        assert_eq!(
            rows[0].provider_name.as_deref(),
            Some("Example Provider Alpha")
        );
        assert_eq!(rows[0].usage, Some(0.0123));
        assert_eq!(rows[0].byok_usage_inference, Some(0.0));
        assert_eq!(rows[0].requests, Some(4));
        assert_eq!(rows[0].cached_tokens, Some(400));
        assert_eq!(rows[0].workspace_id.as_deref(), Some("ws-synth-or-0001"));
        assert!(rows[0].row_is_aggregate());
        assert_eq!(rows[1].model.as_deref(), Some("example/model-gamma"));
        assert_eq!(
            rows[1].provider_name.as_deref(),
            Some("Example Provider Beta")
        );
        assert_eq!(rows[1].reasoning_tokens, Some(128));
        assert_eq!(rows[1].cached_tokens, None);
        assert_eq!(rows[1].usage, Some(0.0));
        assert_eq!(rows[1].byok_usage_inference, Some(0.0215));
        assert_eq!(rows[2].workspace_id.as_deref(), Some("ws-synth-or-0002"));
        assert_eq!(rows[3].workspace_id, None);
        assert_eq!(rows[3].byok_usage_inference, None);
        assert_eq!(rows[3].reasoning_tokens, None);
        assert!(rows.iter().all(|row| row.row_is_aggregate()));

        // Invalid date rejected client-side without a request.
        let http = Arc::new(FakeHttp::ok(FIX_ACTIVITY));
        let err = test_client(http.clone())
            .get_activity(
                &credential(),
                &OpenRouterActivityParams::new().with_date("19-12-2026"),
            )
            .expect_err("bad date");
        assert!(matches!(err, OpenRouterApiError::Config(_)));
        assert!(http.recorded().is_empty());
    }

    #[test]
    fn credits_fixture_with_and_without_grants() {
        let http = Arc::new(FakeHttp::ok(FIX_CREDITS_GRANTS));
        let credits = test_client(http)
            .get_credits(&credential())
            .expect("credits grants");
        assert_eq!(credits.total_credits, Some(100.0));
        assert_eq!(credits.total_usage, Some(42.5));
        assert_eq!(credits.grant_credits, Some(5.0));
        assert_eq!(credits.grant_usage, Some(1.25));
        assert!(credits.has_grants());
        assert_eq!(credits.remaining_credits(), Some(57.5));

        let http = Arc::new(FakeHttp::ok(FIX_CREDITS_NO_GRANTS));
        let credits = test_client(http)
            .get_credits(&credential())
            .expect("credits no grants");
        assert_eq!(credits.total_credits, Some(25.0));
        assert_eq!(credits.total_usage, Some(3.0));
        assert_eq!(credits.grant_credits, None);
        assert_eq!(credits.grant_usage, None);
        assert!(!credits.has_grants());
        assert_eq!(credits.remaining_credits(), Some(22.0));

        // Missing totals never fabricate a remaining balance.
        let empty = OpenRouterCredits::default();
        assert_eq!(empty.remaining_credits(), None);
    }

    #[test]
    fn key_fixture_parses_metadata_and_redacts_debug() {
        let http = Arc::new(FakeHttp::ok(FIX_KEY));
        let key = test_client(http).get_key(&credential()).expect("key");
        assert_eq!(key.label.as_deref(), Some("umr-synthetic-key-label"));
        assert_eq!(key.limit, Some(50.0));
        assert_eq!(key.limit_remaining, Some(17.25));
        assert_eq!(key.limit_reset.as_deref(), Some("monthly"));
        assert_eq!(key.usage, Some(32.75));
        assert_eq!(key.usage_daily, Some(1.25));
        assert_eq!(key.usage_weekly, Some(8.5));
        assert_eq!(key.usage_monthly, Some(32.75));
        assert_eq!(key.byok_usage, Some(4.0));
        assert_eq!(key.byok_usage_daily, Some(0.5));
        assert_eq!(key.byok_usage_weekly, Some(1.5));
        assert_eq!(key.byok_usage_monthly, Some(4.0));
        assert_eq!(key.is_free_tier, Some(false));
        assert_eq!(key.is_management_key, Some(false));
        assert_eq!(key.is_provisioning_key, Some(false));
        assert_eq!(key.include_byok_in_limit, Some(false));
        assert_eq!(key.budgets.len(), 1);
        assert_eq!(
            key.budgets[0].get().get("id").and_then(Value::as_str),
            Some("budget-synth-0001")
        );
        assert_eq!(key.workspace_id.as_deref(), Some("ws-synth-or-0001"));
        assert_eq!(key.allowed_data_regions, vec!["us".to_string()]);
        assert_eq!(key.free_model_daily_requests, Some(0));
        assert_eq!(key.organization_id, None);
        assert_eq!(key.creator_user_id, None);
        let debug = format!("{key:?}");
        assert!(!debug.contains("budget-synth-0001"));
        assert!(!debug.contains("retention_days"));
        // Serialized key metadata never matches the bearer key canary.
        let serialized = serde_json::to_string(&key).unwrap();
        assert!(!serialized.contains(CREDENTIAL_CANARY));
    }

    #[test]
    fn analytics_meta_and_query_fixtures_string_counts_and_truncation() {
        let http = Arc::new(FakeHttp::ok(FIX_ANALYTICS_META));
        let client = test_client(http);
        let meta = client.get_analytics_meta(&credential()).expect("meta");
        assert_eq!(meta.metrics.len(), 5);
        assert_eq!(meta.metric_names()[0], "total_usage");
        assert_eq!(meta.metrics[4].is_rate, Some(true));
        assert_eq!(meta.metrics[0].display_format.as_deref(), Some("currency"));
        assert_eq!(meta.dimensions.len(), 3);
        assert_eq!(meta.operators.len(), 3);
        assert_eq!(
            meta.operators[1].value_type.as_deref(),
            Some("string_array")
        );
        assert_eq!(meta.granularities.len(), 4);

        let http = Arc::new(FakeHttp::ok(FIX_ANALYTICS_QUERY));
        let client = test_client(http.clone());
        let request = OpenRouterAnalyticsQueryRequest {
            metrics: vec!["total_usage".into(), "request_count".into()],
            dimensions: vec!["model".into()],
            granularity: Some("day".into()),
            time_range: Some(OpenRouterAnalyticsTimeRange {
                start: Some("2026-12-18T00:00:00Z".into()),
                end: Some("2026-12-20T00:00:00Z".into()),
            }),
            limit: Some(2),
            ..OpenRouterAnalyticsQueryRequest::default()
        };
        let result = client
            .query_analytics(&credential(), &request)
            .expect("query");
        let recorded = http.recorded();
        assert_eq!(recorded[0].0, "POST");
        assert_eq!(
            recorded[0].1,
            "https://openrouter.ai/api/v1/analytics/query"
        );
        assert!(recorded[0].2.contains("Content-Type: application/json"));
        assert_eq!(recorded[0].3["metrics"][0], "total_usage");
        assert_eq!(recorded[0].3["limit"], 2);
        assert!(recorded[0].3.get("filters").is_none());

        assert_eq!(result.data.len(), 2);
        // String-encoded counts and numbers are both tolerated.
        assert_eq!(result.data[0].count("request_count"), Some(4));
        assert_eq!(result.data[0].number("total_usage"), Some(0.0123));
        assert_eq!(result.data[0].number("credits_usage"), Some(0.0123));
        assert_eq!(result.data[0].number("byok_usage"), Some(0.0));
        assert_eq!(
            result.data[0].text("date__day").as_deref(),
            Some("2026-12-18")
        );
        assert_eq!(result.data[1].count("request_count"), Some(2));
        assert_eq!(result.data[1].number("total_usage"), Some(0.0215));
        assert_eq!(result.metadata.query_time_ms, Some(12.4));
        assert_eq!(result.metadata.row_count, Some(2));
        assert_eq!(result.metadata.truncated, Some(true));
        assert_eq!(result.is_truncated(), Some(true));
        assert_eq!(result.warnings.len(), 1);
        assert_eq!(
            result.warnings[0].get().get("code").and_then(Value::as_str),
            Some("truncated")
        );
        assert_eq!(result.cached_at.as_deref(), Some("2026-12-20T00:00:00Z"));

        // Empty metrics rejected without calling the transport.
        let http = Arc::new(FakeHttp::ok(FIX_ANALYTICS_QUERY));
        let err = test_client(http.clone())
            .query_analytics(&credential(), &OpenRouterAnalyticsQueryRequest::default())
            .expect_err("metrics required");
        assert!(matches!(err, OpenRouterApiError::Config(_)));
        assert!(http.recorded().is_empty());
    }

    // -- HTTP error mapping ------------------------------------------------

    #[test]
    fn http_error_statuses_map_to_typed_errors_and_auth_health() {
        for (status, check) in [
            (401u16, 0u8),
            (403, 1),
            (402, 2),
            (404, 3),
            (429, 4),
            (500, 5),
            (503, 5),
            (400, 6),
        ] {
            let http = Arc::new(FakeHttp::status(
                status,
                r#"{"error":{"message":"SYNTHETIC_BODY_CANARY"}}"#,
            ));
            let err = test_client(http)
                .get_credits(&credential())
                .expect_err("error status");
            assert_eq!(err.status(), Some(status));
            let rendered = err.to_string();
            assert!(!rendered.contains("SYNTHETIC_BODY_CANARY"));
            assert!(!rendered.contains(CREDENTIAL_CANARY));
            match check {
                0 => {
                    assert!(matches!(err, OpenRouterApiError::Unauthorized { .. }));
                    assert_eq!(err.auth_status(), Some(OpenRouterAuthStatus::Unauthorized));
                }
                1 => {
                    assert!(matches!(err, OpenRouterApiError::InsufficientScope { .. }));
                    assert_eq!(
                        err.auth_status(),
                        Some(OpenRouterAuthStatus::InsufficientScope)
                    );
                    assert_eq!(err.auth_status().unwrap().as_str(), "insufficient_scope");
                }
                2 => assert!(matches!(err, OpenRouterApiError::PaymentRequired { .. })),
                3 => assert!(err.is_not_found()),
                4 => assert!(err.is_retryable()),
                5 => assert!(err.is_retryable()),
                _ => assert!(matches!(err, OpenRouterApiError::Client { .. })),
            }
        }

        // Inference key calling management-only activity -> 403 scope error.
        let http = Arc::new(FakeHttp::status(403, "{}"));
        let err = test_client(http)
            .get_activity(&credential(), &OpenRouterActivityParams::new())
            .expect_err("scope");
        assert_eq!(
            err.auth_status(),
            Some(OpenRouterAuthStatus::InsufficientScope)
        );
        let mut health = AdapterHealth::new("openrouter", "openrouter-billing-v1");
        record_auth_status(&mut health, err.auth_status().unwrap());
        assert_eq!(health.auth_status.as_deref(), Some("insufficient_scope"));
    }

    #[test]
    fn transport_error_scrubs_credential_and_malformed_json_is_safe() {
        let http = Arc::new(FakeHttp::failure(BillingError::Http(format!(
            "connection failed with Bearer {CREDENTIAL_CANARY} at https://openrouter.ai/api/v1/credits"
        ))));
        let err = test_client(http)
            .get_credits(&credential())
            .expect_err("transport");
        assert!(matches!(err, OpenRouterApiError::Http(_)));
        assert!(err.is_retryable());
        let rendered = format!("{err} {err:?}");
        assert!(!rendered.contains(CREDENTIAL_CANARY));
        assert!(rendered.contains("[redacted]"));

        // Malformed JSON / missing data / wrong shape -> safe Parse errors.
        for body in [
            "not json SYNTHETIC_BODY_CANARY",
            r#"{"unexpected":true}"#,
            r#"[]"#,
            r#"{"data":"wrong-shape"}"#,
            "",
        ] {
            let http = Arc::new(FakeHttp::ok(body));
            let err = test_client(http)
                .get_credits(&credential())
                .expect_err("parse failure");
            assert!(matches!(err, OpenRouterApiError::Parse(_)));
            let rendered = format!("{err} {err:?}");
            assert!(!rendered.contains("SYNTHETIC_BODY_CANARY"));
            assert!(!rendered.contains(CREDENTIAL_CANARY));
        }
    }

    #[test]
    fn get_only_transport_surfaces_unsupported_for_analytics_query() {
        let http = Arc::new(GetOnlyHttp::new(200, FIX_ANALYTICS_QUERY));
        let client = test_client(http);
        let request = OpenRouterAnalyticsQueryRequest {
            metrics: vec!["request_count".into()],
            ..OpenRouterAnalyticsQueryRequest::default()
        };
        let err = client
            .query_analytics(&credential(), &request)
            .expect_err("unsupported");
        assert!(matches!(err, OpenRouterApiError::Unsupported(_)));
        let rendered = format!("{err} {err:?}");
        assert!(!rendered.contains(CREDENTIAL_CANARY));
    }

    #[test]
    fn client_debug_never_contains_credentials_and_no_content_endpoint_is_used() {
        let http = Arc::new(FakeHttp::ok(FIX_GEN_CREDIT));
        let client = test_client(http.clone());
        let debug = format!("{client:?}");
        assert!(!debug.contains(CREDENTIAL_CANARY));
        let _ = client
            .get_generation(&credential(), "gen-synth-or-credit-0001")
            .expect("generation");
        let _ = client.get_credits(&credential());
        let recorded = http.recorded();
        let forbidden = concat!("generation", "/content");
        for (_, url, _, _) in &recorded {
            assert!(
                !url.contains(forbidden),
                "forbidden content endpoint called: {url}"
            );
            assert!(!url.contains(CREDENTIAL_CANARY));
        }
        // Source module defines no content-retrieval method.
        let source = include_str!("openrouter.rs");
        assert!(!source.contains(concat!("generation", "_content")));
        assert!(!source.contains(forbidden));
    }

    // -- response cost_details fixture (real-time metadata side) ------------

    #[test]
    fn response_cost_details_fixture_classifies_and_never_reads_content() {
        let value: Value = serde_json::from_str(FIX_RESPONSE_COST).expect("fixture json");
        let class =
            crate::billing::response_metadata::classify_response_metadata(&value, Some("USD"));
        assert_eq!(
            class.billing_source,
            crate::event::BillingSource::PayAsYouGo
        );
        assert_eq!(class.actual_cost_nanos, Some(650_400));
        assert_eq!(class.cost_confidence, crate::event::CostConfidence::High);
        let tokens = crate::billing::response_metadata::extract_response_tokens(&value);
        assert_eq!(tokens.input, Some(1500));
        assert_eq!(tokens.output, Some(420));
        // Nested detail objects are preserved in raw usage; OR-2 maps them
        // into canonical token fields (the Inc-2 extractor only reads the
        // flat aliases).
        assert_eq!(tokens.reasoning, None);
        assert_eq!(tokens.cache_write, None);
        let usage = &value["usage"];
        assert_eq!(usage["is_byok"], Value::Bool(true));
        assert_eq!(usage["cost_details"]["upstream_inference_cost"], 0.0123);
        assert_eq!(
            usage["cost_details"]["upstream_inference_input_cost"],
            0.0080
        );
        assert_eq!(
            usage["cost_details"]["upstream_inference_output_cost"],
            0.0035
        );
        assert_eq!(usage["prompt_tokens_details"]["cache_write_tokens"], 300);
        assert_eq!(usage["prompt_tokens_details"]["cached_tokens"], 200);
        assert_eq!(usage["deferred_tools_details"]["turns"], 3);
        // The synthetic prompt/completion canary is never surfaced by any
        // billing DTO or metadata classification we serialize.
        let serialized = serde_json::to_string(&class).unwrap();
        assert!(!serialized.contains(PROMPT_CANARY));
        assert!(value.to_string().contains(PROMPT_CANARY));
    }

    // -- adapter declaration ------------------------------------------------

    #[test]
    fn billing_adapter_declares_capabilities_honestly() {
        let backend = Arc::new(InMemorySecretStore::new());
        let adapter = OpenRouterBillingAdapter::new(OpenRouterCredentialResolver::new(backend))
            .with_base_url("https://openrouter.ai/api/v1")
            .with_poll_interval(Duration::from_secs(60));
        assert_eq!(
            <OpenRouterBillingAdapter as ProviderBillingAdapter>::provider_id(&adapter),
            "openrouter"
        );
        let caps = <OpenRouterBillingAdapter as ProviderBillingAdapter>::capabilities(&adapter);
        assert_eq!(caps.usage_endpoint, None);
        assert!(caps.windows.is_empty());
        assert_eq!(caps.models_endpoint, None);
        assert!(!caps.plan_metadata);
        assert_eq!(
            <OpenRouterBillingAdapter as ProviderBillingAdapter>::poll_interval(&adapter),
            Duration::from_secs(60)
        );
        let http = GetOnlyHttp::new(200, "{}");
        let allowance =
            <OpenRouterBillingAdapter as ProviderBillingAdapter>::fetch_allowance(&adapter, &http)
                .expect_err("unsupported");
        assert!(matches!(allowance, UsageError::Unsupported(_)));
        let plans = <OpenRouterBillingAdapter as ProviderBillingAdapter>::fetch_plan_metadata(
            &adapter, &http,
        )
        .expect_err("unsupported");
        assert!(matches!(plans, UsageError::Unsupported(_)));
        assert_eq!(adapter.resolver().key_kind(), OpenRouterKeyKind::Inference);
        let client = adapter.client(Arc::new(GetOnlyHttp::new(200, FIX_CREDITS_NO_GRANTS)));
        assert_eq!(client.base_url(), "https://openrouter.ai/api/v1");
    }
}
