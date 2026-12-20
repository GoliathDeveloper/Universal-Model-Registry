//! Provider billing adapter contract and mockable HTTP abstraction.
//!
//! Inc-1 defines the traits and error type only; the concrete OpenCode Go
//! adapter lives in [`opencode_go`] and is implemented in Inc-2.

use crate::event::AllowanceSnapshot;
use crate::UsageError;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use thiserror::Error;

pub mod credentials;
pub mod fixed_charges;
pub mod http_client;
pub mod opencode_go;
pub mod openrouter;
pub mod plan_metadata;
pub mod response_metadata;

pub use http_client::ReqwestBillingHttp;

/// Errors from billing HTTP/adapter operations. Never carries credential
/// values.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum BillingError {
    #[error("billing http error: {0}")]
    Http(String),
    #[error("billing endpoint returned status {0}")]
    Status(u16),
    #[error("billing authentication failed: {0}")]
    Auth(String),
    #[error("billing response parse error: {0}")]
    Parse(String),
    #[error("billing configuration error: {0}")]
    Config(String),
    #[error("billing operation unsupported: {0}")]
    Unsupported(String),
}

impl From<BillingError> for UsageError {
    fn from(err: BillingError) -> Self {
        match err {
            BillingError::Auth(msg) => UsageError::Auth(msg),
            BillingError::Parse(msg) => UsageError::Parse(msg),
            BillingError::Unsupported(msg) => UsageError::Unsupported(msg),
            other => UsageError::Store(other.to_string()),
        }
    }
}

/// Minimal response from an injected billing HTTP client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BillingHttpResponse {
    pub status: u16,
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    #[serde(default)]
    pub body: String,
}

/// Synchronous mockable HTTP contract for provider billing endpoints.
pub trait BillingHttp: Send + Sync {
    fn get(
        &self,
        url: &str,
        headers: &[(String, String)],
    ) -> Result<BillingHttpResponse, BillingError>;

    /// Optional POST-JSON extension. Default implementations report
    /// [`BillingError::Unsupported`] so existing GET-only adapters and test
    /// fakes keep compiling unchanged. Only the OpenRouter analytics query
    /// currently uses this method.
    fn post_json(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &serde_json::Value,
    ) -> Result<BillingHttpResponse, BillingError> {
        let _ = (url, headers, body);
        Err(BillingError::Unsupported(
            "billing http post_json unsupported".to_string(),
        ))
    }
}

/// What a provider billing adapter can fetch.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BillingCapabilities {
    #[serde(default)]
    pub usage_endpoint: Option<String>,
    #[serde(default)]
    pub windows: Vec<crate::event::AllowanceWindow>,
    #[serde(default)]
    pub models_endpoint: Option<String>,
    #[serde(default)]
    pub plan_metadata: bool,
}

/// Provider plan/model metadata (pricing multipliers, limits) for a model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanMetadata {
    pub provider_id: String,
    pub model_id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub limit_context: Option<u32>,
    #[serde(default)]
    pub limit_output: Option<u32>,
    #[serde(default)]
    pub cost: Option<serde_json::Value>,
    #[serde(default)]
    pub raw: Option<serde_json::Value>,
}

/// Contract implemented by provider subscription/usage billing adapters.
pub trait ProviderBillingAdapter: Send + Sync {
    fn provider_id(&self) -> &str;
    fn capabilities(&self) -> BillingCapabilities;
    fn fetch_allowance(&self, http: &dyn BillingHttp)
        -> Result<Vec<AllowanceSnapshot>, UsageError>;
    fn fetch_plan_metadata(&self, http: &dyn BillingHttp) -> Result<Vec<PlanMetadata>, UsageError>;
    fn poll_interval(&self) -> Duration;
}
