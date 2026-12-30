//! Canonical usage ledger types and validation ([`UsageEvent`], allowance
//! snapshots, fixed charges, outcomes, integration envelope, enums, time and
//! metadata sanitisation helpers).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::{SystemTime, UNIX_EPOCH};

/// Maximum accepted length for a raw metadata string value.
const MAX_METADATA_STRING: usize = 256;
/// Maximum accepted nesting depth for raw metadata.
const MAX_METADATA_DEPTH: usize = 8;
/// Maximum accepted array length for raw metadata.
const MAX_METADATA_ARRAY: usize = 64;

/// Billing/accounting source of a usage event (spec §10.1). Never conflated
/// with the agent vendor or model provider.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum BillingSource {
    PayAsYouGo,
    SubscriptionAllowance,
    SubscriptionFixed,
    FreeTier,
    Byok,
    #[default]
    Unknown,
}

impl BillingSource {
    pub fn as_str(self) -> &'static str {
        match self {
            BillingSource::PayAsYouGo => "pay_as_you_go",
            BillingSource::SubscriptionAllowance => "subscription_allowance",
            BillingSource::SubscriptionFixed => "subscription_fixed",
            BillingSource::FreeTier => "free_tier",
            BillingSource::Byok => "byok",
            BillingSource::Unknown => "unknown",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "pay_as_you_go" | "payg" | "pay-as-you-go" => Some(BillingSource::PayAsYouGo),
            "subscription_allowance"
            | "allowance"
            | "subscription"
            | "go"
            | "opencode_go"
            | "opencode-go" => Some(BillingSource::SubscriptionAllowance),
            "subscription_fixed" | "fixed" => Some(BillingSource::SubscriptionFixed),
            "free_tier" | "free" => Some(BillingSource::FreeTier),
            "byok" => Some(BillingSource::Byok),
            "unknown" | "" => Some(BillingSource::Unknown),
            _ => None,
        }
    }
}

/// Where a cost figure came from.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum CostProvenance {
    ProviderReportedActual,
    ProviderBillingApi,
    CatalogEstimate,
    RegistryPricingEstimate,
    SubscriptionAllowance,
    FreeTier,
    Manual,
    #[default]
    Unknown,
}

impl CostProvenance {
    pub fn as_str(self) -> &'static str {
        match self {
            CostProvenance::ProviderReportedActual => "provider_reported_actual",
            CostProvenance::ProviderBillingApi => "provider_billing_api",
            CostProvenance::CatalogEstimate => "catalog_estimate",
            CostProvenance::RegistryPricingEstimate => "registry_pricing_estimate",
            CostProvenance::SubscriptionAllowance => "subscription_allowance",
            CostProvenance::FreeTier => "free_tier",
            CostProvenance::Manual => "manual",
            CostProvenance::Unknown => "unknown",
        }
    }

    /// Rank used by the cost-enrichment rule: a duplicate upsert may only
    /// enrich costs when the incoming provenance rank is strictly higher.
    pub fn rank(self) -> u8 {
        match self {
            CostProvenance::Unknown => 0,
            CostProvenance::Manual => 1,
            CostProvenance::FreeTier => 1,
            CostProvenance::CatalogEstimate => 2,
            CostProvenance::RegistryPricingEstimate => 2,
            CostProvenance::SubscriptionAllowance => 2,
            CostProvenance::ProviderReportedActual => 3,
            CostProvenance::ProviderBillingApi => 4,
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "provider_reported_actual" => Some(CostProvenance::ProviderReportedActual),
            "provider_billing_api" => Some(CostProvenance::ProviderBillingApi),
            "catalog_estimate" => Some(CostProvenance::CatalogEstimate),
            "registry_pricing_estimate" => Some(CostProvenance::RegistryPricingEstimate),
            "subscription_allowance" => Some(CostProvenance::SubscriptionAllowance),
            "free_tier" => Some(CostProvenance::FreeTier),
            "manual" => Some(CostProvenance::Manual),
            "unknown" | "" => Some(CostProvenance::Unknown),
            _ => None,
        }
    }
}

/// Confidence in a recorded cost figure.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum CostConfidence {
    High,
    Medium,
    Low,
    #[default]
    Unknown,
}

impl CostConfidence {
    pub fn as_str(self) -> &'static str {
        match self {
            CostConfidence::High => "high",
            CostConfidence::Medium => "medium",
            CostConfidence::Low => "low",
            CostConfidence::Unknown => "unknown",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "high" => Some(CostConfidence::High),
            "medium" => Some(CostConfidence::Medium),
            "low" => Some(CostConfidence::Low),
            "unknown" | "" => Some(CostConfidence::Unknown),
            _ => None,
        }
    }
}

/// Completeness of the observed request/response.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Completeness {
    Complete,
    Partial,
    Interrupted,
    #[default]
    Unknown,
}

impl Completeness {
    pub fn as_str(self) -> &'static str {
        match self {
            Completeness::Complete => "complete",
            Completeness::Partial => "partial",
            Completeness::Interrupted => "interrupted",
            Completeness::Unknown => "unknown",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "complete" => Some(Completeness::Complete),
            "partial" => Some(Completeness::Partial),
            "interrupted" => Some(Completeness::Interrupted),
            "unknown" | "" => Some(Completeness::Unknown),
            _ => None,
        }
    }
}

/// Subscription allowance window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum AllowanceWindow {
    #[serde(rename = "rolling_5h")]
    Rolling5h,
    #[serde(rename = "weekly")]
    Weekly,
    #[serde(rename = "monthly")]
    Monthly,
}

impl AllowanceWindow {
    pub fn as_str(self) -> &'static str {
        match self {
            AllowanceWindow::Rolling5h => "rolling_5h",
            AllowanceWindow::Weekly => "weekly",
            AllowanceWindow::Monthly => "monthly",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "rolling_5h" | "rolling" | "rolling5h" => Some(AllowanceWindow::Rolling5h),
            "weekly" => Some(AllowanceWindow::Weekly),
            "monthly" => Some(AllowanceWindow::Monthly),
            _ => None,
        }
    }
}

/// Kind of fixed charge row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChargeKind {
    SubscriptionFixed,
    Credit,
    Refund,
}

impl ChargeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ChargeKind::SubscriptionFixed => "subscription_fixed",
            ChargeKind::Credit => "credit",
            ChargeKind::Refund => "refund",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "subscription_fixed" => Some(ChargeKind::SubscriptionFixed),
            "credit" => Some(ChargeKind::Credit),
            "refund" => Some(ChargeKind::Refund),
            _ => None,
        }
    }
}

/// Productivity outcome kind (Inc-6 facts table).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeKind {
    TaskCompleted,
    TestPassed,
    TestFailed,
    ChangeAccepted,
    Retry,
    HumanIntervention,
    ReviewOutcome,
}

impl OutcomeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            OutcomeKind::TaskCompleted => "task_completed",
            OutcomeKind::TestPassed => "test_passed",
            OutcomeKind::TestFailed => "test_failed",
            OutcomeKind::ChangeAccepted => "change_accepted",
            OutcomeKind::Retry => "retry",
            OutcomeKind::HumanIntervention => "human_intervention",
            OutcomeKind::ReviewOutcome => "review_outcome",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "task_completed" => Some(OutcomeKind::TaskCompleted),
            "test_passed" => Some(OutcomeKind::TestPassed),
            "test_failed" => Some(OutcomeKind::TestFailed),
            "change_accepted" => Some(OutcomeKind::ChangeAccepted),
            "retry" => Some(OutcomeKind::Retry),
            "human_intervention" => Some(OutcomeKind::HumanIntervention),
            "review_outcome" => Some(OutcomeKind::ReviewOutcome),
            _ => None,
        }
    }
}

/// Common envelope event kind.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum IntegrationEventKind {
    #[default]
    Inference,
    RequestStarted,
    RequestCompleted,
    ToolExecution,
    SessionStarted,
    SessionFinished,
    SubagentSpawned,
    SubagentCompleted,
    TaskCompleted,
    SessionError,
}

impl IntegrationEventKind {
    pub fn as_str(self) -> &'static str {
        match self {
            IntegrationEventKind::Inference => "inference",
            IntegrationEventKind::RequestStarted => "request_started",
            IntegrationEventKind::RequestCompleted => "request_completed",
            IntegrationEventKind::ToolExecution => "tool_execution",
            IntegrationEventKind::SessionStarted => "session_started",
            IntegrationEventKind::SessionFinished => "session_finished",
            IntegrationEventKind::SubagentSpawned => "subagent_spawned",
            IntegrationEventKind::SubagentCompleted => "subagent_completed",
            IntegrationEventKind::TaskCompleted => "task_completed",
            IntegrationEventKind::SessionError => "session_error",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "inference" => Some(IntegrationEventKind::Inference),
            "request_started" => Some(IntegrationEventKind::RequestStarted),
            "request_completed" => Some(IntegrationEventKind::RequestCompleted),
            "tool_execution" => Some(IntegrationEventKind::ToolExecution),
            "session_started" => Some(IntegrationEventKind::SessionStarted),
            "session_finished" => Some(IntegrationEventKind::SessionFinished),
            "subagent_spawned" => Some(IntegrationEventKind::SubagentSpawned),
            "subagent_completed" => Some(IntegrationEventKind::SubagentCompleted),
            "task_completed" => Some(IntegrationEventKind::TaskCompleted),
            "session_error" => Some(IntegrationEventKind::SessionError),
            _ => None,
        }
    }
}

fn default_request_count() -> u32 {
    1
}

fn default_source() -> String {
    "manual".to_string()
}

fn default_adapter_id() -> String {
    "manual".to_string()
}

/// Canonical, nullable-rich usage event (one observed request/response).
///
/// Every numeric/token/cost field is `Option` and missing values stay `None`
/// (serialised as JSON `null`); the ingest layer never fabricates zero.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageEvent {
    /// Stable event id (assigned deterministically on ingest when absent).
    #[serde(default)]
    pub id: String,
    /// Explicit idempotency key supplied by a client/envelope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    /// Event time (RFC3339 UTC), drives day buckets and retention.
    #[serde(default)]
    pub occurred_at: String,
    /// Ingest time (RFC3339 UTC), assigned on ingest when absent.
    #[serde(default)]
    pub ingested_at: String,
    /// Source class: `agent`, `gateway`, `billing`, `manual` (or adapter id).
    #[serde(default = "default_source")]
    pub source: String,
    /// Adapter id that produced the event.
    #[serde(default = "default_adapter_id")]
    pub adapter_id: String,
    /// Adapter implementation version.
    #[serde(default)]
    pub adapter_version: Option<String>,
    /// Versioned adapter event schema id.
    #[serde(default)]
    pub adapter_schema_version: Option<String>,
    /// Registry provider id.
    #[serde(default)]
    pub provider_id: Option<String>,
    /// Provider endpoint/base URL observed.
    #[serde(default)]
    pub provider_endpoint: Option<String>,
    /// Conceptual/registry model id.
    #[serde(default)]
    pub model_id: Option<String>,
    /// Model version when the source reports it.
    #[serde(default)]
    pub model_version: Option<String>,
    /// Coding agent id.
    #[serde(default)]
    pub agent_id: Option<String>,
    /// Coding agent version when reported.
    #[serde(default)]
    pub agent_version: Option<String>,
    /// Agent/subagent role.
    #[serde(default)]
    pub agent_role: Option<String>,
    /// Project identity.
    #[serde(default)]
    pub project_id: Option<String>,
    /// Working directory observed.
    #[serde(default)]
    pub cwd: Option<String>,
    /// Session id.
    #[serde(default)]
    pub session_id: Option<String>,
    /// Parent session id for subagents/branches.
    #[serde(default)]
    pub parent_session_id: Option<String>,
    /// Subagent/agent instance id.
    #[serde(default)]
    pub agent_instance_id: Option<String>,
    /// Task/work item id when supplied by source/metadata.
    #[serde(default)]
    pub task_id: Option<String>,
    // Provider/model independence fields (never conflated with the agent).
    #[serde(default)]
    pub agent_vendor: Option<String>,
    #[serde(default)]
    pub agent_application: Option<String>,
    #[serde(default)]
    pub model_provider: Option<String>,
    #[serde(default)]
    pub inference_endpoint: Option<String>,
    #[serde(default)]
    pub model_identifier: Option<String>,
    #[serde(default)]
    pub billing_provider: Option<String>,
    // Tokens — nullable by construction; never fabricated as 0.
    #[serde(default)]
    pub input_tokens: Option<u64>,
    #[serde(default)]
    pub output_tokens: Option<u64>,
    #[serde(default)]
    pub reasoning_tokens: Option<u64>,
    #[serde(default)]
    pub cache_read_tokens: Option<u64>,
    #[serde(default)]
    pub cache_write_tokens: Option<u64>,
    /// Number of requests represented by this row (defaults to 1).
    #[serde(default = "default_request_count")]
    pub request_count: u32,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub ttft_ms: Option<u64>,
    #[serde(default)]
    pub tokens_per_second: Option<f64>,
    // Money in integer nano-units, with a nullable currency (never defaulted).
    #[serde(default)]
    pub actual_cost_nanos: Option<i64>,
    #[serde(default)]
    pub estimated_cost_nanos: Option<i64>,
    #[serde(default)]
    pub currency: Option<String>,
    #[serde(default)]
    pub billing_source: BillingSource,
    #[serde(default)]
    pub cost_provenance: CostProvenance,
    #[serde(default)]
    pub cost_confidence: CostConfidence,
    /// Per-request allowance consumption JSON quantity, when supplied.
    #[serde(default)]
    pub allowance_consumption: Option<Value>,
    /// Sanitised structural usage metadata.
    #[serde(default)]
    pub usage_metadata_json: Option<Value>,
    /// Sanitised structural raw source metadata.
    #[serde(default)]
    pub raw_source_json: Option<Value>,
    #[serde(default)]
    pub completeness: Completeness,
}

impl Default for UsageEvent {
    fn default() -> Self {
        Self {
            id: String::new(),
            idempotency_key: None,
            occurred_at: String::new(),
            ingested_at: String::new(),
            source: default_source(),
            adapter_id: default_adapter_id(),
            adapter_version: None,
            adapter_schema_version: None,
            provider_id: None,
            provider_endpoint: None,
            model_id: None,
            model_version: None,
            agent_id: None,
            agent_version: None,
            agent_role: None,
            project_id: None,
            cwd: None,
            session_id: None,
            parent_session_id: None,
            agent_instance_id: None,
            task_id: None,
            agent_vendor: None,
            agent_application: None,
            model_provider: None,
            inference_endpoint: None,
            model_identifier: None,
            billing_provider: None,
            input_tokens: None,
            output_tokens: None,
            reasoning_tokens: None,
            cache_read_tokens: None,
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
            usage_metadata_json: None,
            raw_source_json: None,
            completeness: Completeness::Unknown,
        }
    }
}

impl UsageEvent {
    /// Validate canonical invariants. Missing fields are always valid (stay
    /// null); malformed timestamps/currency/request-count/costs are rejected.
    pub fn validate(&self) -> Result<(), String> {
        if !is_valid_rfc3339_utc(&self.occurred_at) {
            return Err(format!(
                "occurred_at must be an RFC3339 UTC timestamp, got {:?}",
                self.occurred_at
            ));
        }
        if !self.ingested_at.is_empty() && !is_valid_rfc3339_utc(&self.ingested_at) {
            return Err(format!(
                "ingested_at must be an RFC3339 UTC timestamp, got {:?}",
                self.ingested_at
            ));
        }
        if self.request_count == 0 {
            return Err("request_count must be >= 1".to_string());
        }
        if self.adapter_id.trim().is_empty() {
            return Err("adapter_id must not be empty".to_string());
        }
        if self.source.trim().is_empty() {
            return Err("source must not be empty".to_string());
        }
        if let Some(currency) = &self.currency {
            if !is_valid_currency(currency) {
                return Err(format!(
                    "currency must be a 3-letter ISO-4217 code or null, got {currency:?}"
                ));
            }
        }
        if let Some(v) = self.actual_cost_nanos {
            if v < 0 {
                return Err("actual_cost_nanos must be non-negative".to_string());
            }
        }
        if let Some(v) = self.estimated_cost_nanos {
            if v < 0 {
                return Err("estimated_cost_nanos must be non-negative".to_string());
            }
        }
        if let Some(v) = self.tokens_per_second {
            if !v.is_finite() || v < 0.0 {
                return Err("tokens_per_second must be a finite non-negative number".to_string());
            }
        }
        Ok(())
    }

    /// Return a copy with raw metadata fields sanitised through the structural
    /// allow-list.
    pub fn sanitized(mut self) -> Self {
        self.usage_metadata_json = self
            .usage_metadata_json
            .as_ref()
            .map(sanitize_metadata_value);
        self.raw_source_json = self.raw_source_json.as_ref().map(sanitize_metadata_value);
        self.allowance_consumption = self
            .allowance_consumption
            .as_ref()
            .map(sanitize_metadata_value);
        self
    }
}

/// Subscription allowance snapshot (rolling/weekly/monthly windows).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AllowanceSnapshot {
    #[serde(default)]
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    pub provider_id: String,
    pub window: AllowanceWindow,
    pub percent_consumed: f64,
    #[serde(default)]
    pub resets_at: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub rate_limit_status: Option<String>,
    pub observed_at: String,
    pub adapter_id: String,
    #[serde(default)]
    pub raw_source_json: Option<Value>,
}

impl AllowanceSnapshot {
    pub fn validate(&self) -> Result<(), String> {
        if self.provider_id.trim().is_empty() {
            return Err("provider_id must not be empty".to_string());
        }
        if self.adapter_id.trim().is_empty() {
            return Err("adapter_id must not be empty".to_string());
        }
        if !self.percent_consumed.is_finite() || self.percent_consumed < 0.0 {
            return Err("percent_consumed must be a finite non-negative number".to_string());
        }
        if !is_valid_rfc3339_utc(&self.observed_at) {
            return Err(format!(
                "observed_at must be an RFC3339 UTC timestamp, got {:?}",
                self.observed_at
            ));
        }
        if let Some(r) = &self.resets_at {
            if !is_valid_rfc3339_utc(r) {
                return Err(format!(
                    "resets_at must be an RFC3339 UTC timestamp, got {:?}",
                    r
                ));
            }
        }
        Ok(())
    }

    pub fn sanitized(mut self) -> Self {
        self.raw_source_json = self.raw_source_json.as_ref().map(sanitize_metadata_value);
        self
    }
}

/// Fixed subscription charge row (kept separate from per-request events).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FixedCharge {
    #[serde(default)]
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    pub provider_id: String,
    #[serde(default)]
    pub period_start: Option<String>,
    #[serde(default)]
    pub period_end: Option<String>,
    pub amount_nanos: i64,
    pub currency: String,
    pub charge_kind: ChargeKind,
    #[serde(default)]
    pub source: Option<String>,
    pub recorded_at: String,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub raw_source_json: Option<Value>,
}

impl FixedCharge {
    pub fn validate(&self) -> Result<(), String> {
        if self.provider_id.trim().is_empty() {
            return Err("provider_id must not be empty".to_string());
        }
        if !is_valid_currency(&self.currency) {
            return Err(format!(
                "currency must be a 3-letter ISO-4217 code, got {:?}",
                self.currency
            ));
        }
        if !is_valid_rfc3339_utc(&self.recorded_at) {
            return Err(format!(
                "recorded_at must be an RFC3339 UTC timestamp, got {:?}",
                self.recorded_at
            ));
        }
        for (name, value) in [
            ("period_start", &self.period_start),
            ("period_end", &self.period_end),
        ] {
            if let Some(v) = value {
                if !is_valid_rfc3339_utc(v) {
                    return Err(format!(
                        "{name} must be an RFC3339 UTC timestamp, got {v:?}"
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn sanitized(mut self) -> Self {
        self.raw_source_json = self.raw_source_json.as_ref().map(sanitize_metadata_value);
        self
    }
}

/// Measured/inferred productivity outcome fact (Inc-6 surface, persisted now).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutcomeRecord {
    #[serde(default)]
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub task_id: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    pub outcome_kind: OutcomeKind,
    pub observed_at: String,
    pub source: String,
    #[serde(default)]
    pub evidence_ref: Option<String>,
    #[serde(default)]
    pub is_inferred: bool,
    #[serde(default)]
    pub confidence: Option<CostConfidence>,
    #[serde(default)]
    pub metadata_json: Option<Value>,
}

impl OutcomeRecord {
    pub fn validate(&self) -> Result<(), String> {
        if self.source.trim().is_empty() {
            return Err("source must not be empty".to_string());
        }
        if !is_valid_rfc3339_utc(&self.observed_at) {
            return Err(format!(
                "observed_at must be an RFC3339 UTC timestamp, got {:?}",
                self.observed_at
            ));
        }
        Ok(())
    }

    pub fn sanitized(mut self) -> Self {
        self.metadata_json = self.metadata_json.as_ref().map(sanitize_metadata_value);
        self
    }
}

/// Common envelope for adapter events (inference plus lifecycle/tool events).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IntegrationEvent {
    pub adapter_id: String,
    #[serde(default = "default_schema_version")]
    pub adapter_schema_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurred_at: Option<String>,
    #[serde(default)]
    pub event_kind: IntegrationEventKind,
    #[serde(default)]
    pub usage: Option<UsageEvent>,
    #[serde(default)]
    pub payload: Option<Value>,
}

fn default_schema_version() -> String {
    "1".to_string()
}

impl IntegrationEvent {
    /// Build an inference envelope around a canonical event.
    pub fn from_usage(
        adapter_id: impl Into<String>,
        adapter_schema_version: impl Into<String>,
        usage: UsageEvent,
    ) -> Self {
        IntegrationEvent {
            adapter_id: adapter_id.into(),
            adapter_schema_version: adapter_schema_version.into(),
            idempotency_key: usage.idempotency_key.clone(),
            occurred_at: Some(usage.occurred_at.clone()),
            event_kind: IntegrationEventKind::Inference,
            usage: Some(usage),
            payload: None,
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.adapter_id.trim().is_empty() {
            return Err("adapter_id must not be empty".to_string());
        }
        if self.adapter_schema_version.trim().is_empty() {
            return Err("adapter_schema_version must not be empty".to_string());
        }
        if let Some(occurred) = &self.occurred_at {
            if !is_valid_rfc3339_utc(occurred) {
                return Err(format!(
                    "occurred_at must be an RFC3339 UTC timestamp, got {occurred:?}"
                ));
            }
        }
        if self.event_kind == IntegrationEventKind::Inference {
            let usage = self
                .usage
                .as_ref()
                .ok_or_else(|| "inference event requires a usage object".to_string())?;
            usage.validate()?;
        } else {
            let occurred = self.occurred_at.as_deref().unwrap_or("");
            if !is_valid_rfc3339_utc(occurred) {
                return Err(format!(
                    "non-inference event requires occurred_at RFC3339 UTC timestamp, got {occurred:?}"
                ));
            }
        }
        Ok(())
    }
}

/// Validate a 3-letter ISO-4217 currency code (uppercase ASCII letters).
pub fn is_valid_currency(currency: &str) -> bool {
    currency.len() == 3 && currency.bytes().all(|b| b.is_ascii_uppercase())
}

/// `true` when `seconds` is a valid UTC epoch.
pub fn parse_rfc3339_utc_epoch_secs(s: &str) -> Option<i64> {
    let bytes = s.as_bytes();
    if bytes.len() < 20 {
        return None;
    }
    if bytes[4] != b'-' || bytes[7] != b'-' || (bytes[10] != b'T' && bytes[10] != b't') {
        return None;
    }
    if bytes[13] != b':' || bytes[16] != b':' {
        return None;
    }
    let year: i64 = s[0..4].parse().ok()?;
    let month: i64 = s[5..7].parse().ok()?;
    let day: i64 = s[8..10].parse().ok()?;
    let hour: i64 = s[11..13].parse().ok()?;
    let minute: i64 = s[14..16].parse().ok()?;
    let second: i64 = s[17..19].parse().ok()?;
    if !(1..=12).contains(&month)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=59).contains(&second)
    {
        return None;
    }
    if day < 1 || day > days_in_month(year, month) {
        return None;
    }
    let mut rest = &s[19..];
    if let Some(stripped) = rest.strip_prefix('.') {
        let frac_len = stripped.bytes().take_while(|b| b.is_ascii_digit()).count();
        if frac_len == 0 {
            return None;
        }
        rest = &stripped[frac_len..];
    }
    let offset_secs: i64 = if rest.eq_ignore_ascii_case("z") {
        0
    } else if rest.len() == 6 && (rest.starts_with('+') || rest.starts_with('-')) {
        let sign = if rest.starts_with('-') { -1 } else { 1 };
        if rest.as_bytes()[3] != b':' {
            return None;
        }
        let oh: i64 = rest[1..3].parse().ok()?;
        let om: i64 = rest[4..6].parse().ok()?;
        if !(0..=23).contains(&oh) || !(0..=59).contains(&om) {
            return None;
        }
        sign * (oh * 3600 + om * 60)
    } else {
        return None;
    };
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3600 + minute * 60 + second - offset_secs)
}

/// Validate an RFC3339 timestamp that is explicitly UTC (`Z` or `±00:00`).
pub fn is_valid_rfc3339_utc(s: &str) -> bool {
    let Some(secs) = parse_rfc3339_utc_epoch_secs(s) else {
        return false;
    };
    let _ = secs;
    s.ends_with('Z') || s.ends_with('z') || s.ends_with("+00:00") || s.ends_with("-00:00")
}

/// Format UTC epoch seconds as canonical RFC3339 (`YYYY-MM-DDTHH:MM:SSZ`).
pub fn format_rfc3339_utc(epoch_secs: i64) -> String {
    let days = epoch_secs.div_euclid(86_400);
    let rem = epoch_secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Current UTC time as canonical RFC3339.
pub fn now_rfc3339_utc() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    format_rfc3339_utc(secs)
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Days since 1970-01-01 (Howard Hinnant's civil-date algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Lowercase structural metadata allow-list. Unknown keys are dropped so
/// prompts, completions, message content and credentials can never enter the
/// ledger through raw metadata.
const ALLOWED_METADATA_KEYS: &[&str] = &[
    "usage",
    "cost",
    "input",
    "output",
    "reasoning",
    "cache",
    "cache_read",
    "cache_write",
    "total",
    "total_tokens",
    "total_cost_usd",
    "total_cost",
    "totalcost",
    "cost_total",
    "input_tokens",
    "output_tokens",
    "prompt_tokens",
    "completion_tokens",
    "reasoning_tokens",
    "cache_read_input_tokens",
    "cache_creation_input_tokens",
    "cached_input_tokens",
    "reasoning_output_tokens",
    "cacheread",
    "cachewrite",
    "input_cost",
    "output_cost",
    "cache_read_cost",
    "cache_write_cost",
    "totalfromprovider",
    "total_from_provider",
    "model",
    "model_id",
    "modelid",
    "provider",
    "provider_id",
    "providerid",
    "responsemodel",
    "responseid",
    "api",
    "request_id",
    "response_id",
    "id",
    "ids",
    "session_id",
    "parent_session_id",
    "message_id",
    "agent",
    "agent_id",
    "agent_role",
    "agent_instance_id",
    "project_id",
    "task_id",
    "cwd",
    "timestamp",
    "time",
    "created",
    "completed",
    "duration_ms",
    "durationms",
    "ttft_ms",
    "tokens_per_second",
    "status",
    "stopreason",
    "stop_reason",
    "finish",
    "finish_reason",
    "billing_source",
    "list_cost",
    "estimated",
    "allowance",
    "opencode",
    "window",
    "percent",
    "resetsat",
    "resets_at",
    "rate_limit_status",
    "compatibility",
    "request",
    "response",
    "time_created",
    "time_updated",
    "time_createdms",
    "time_completedms",
    "type",
    "kind",
    "version",
    "schema_version",
    "source",
    "labels",
    "metadata",
    "details",
    "currency",
    "nanos",
    "amount",
    "session",
    "sessions",
    "subagent",
    "workflowid",
    "thinkinglevel",
    "model_provider",
    "inference_endpoint",
    "billing_provider",
    "agent_vendor",
    "agent_application",
    "model_identifier",
    "template_id",
    "unified",
    "raw",
    "provider_metadata",
    "extra",
    "price",
    "pricing",
    "tier",
    "limits",
    "context",
    "output_limit",
    "multipliers",
    "multiplier",
    "family",
    "name",
    "canonical_id",
    "release_date",
    "last_updated",
    "modalities",
    "capabilities",
    "go",
    "monthly_usage",
    "training",
    "zdr",
    "limited_regions",
    "featured",
    "recommended_api",
    "object",
    "data",
    "role",
    "mode",
    "path",
    "root",
    "tokens",
    "error",
    "error_type",
    "code",
    "retry_after",
    "item",
    "items",
    "events",
    "event",
    "subagent_type",
    "workflow_id",
    "requests",
    "quantity",
    "quota",
];

/// Recursively sanitise a JSON value against the structural allow-list.
pub fn sanitize_metadata_value(value: &Value) -> Value {
    sanitize_inner(value, 0)
}

fn sanitize_inner(value: &Value, depth: usize) -> Value {
    if depth > MAX_METADATA_DEPTH {
        return Value::Null;
    }
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (key, val) in map {
                if !is_allowed_metadata_key(key) {
                    continue;
                }
                let sanitized = sanitize_inner(val, depth + 1);
                if !sanitized.is_null() {
                    out.insert(key.clone(), sanitized);
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .take(MAX_METADATA_ARRAY)
                .map(|v| sanitize_inner(v, depth + 1))
                .collect(),
        ),
        Value::String(s) => {
            if s.len() > MAX_METADATA_STRING {
                Value::String(s.chars().take(MAX_METADATA_STRING).collect())
            } else {
                Value::String(s.clone())
            }
        }
        other => other.clone(),
    }
}

fn is_allowed_metadata_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    ALLOWED_METADATA_KEYS.contains(&lower.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn minimal_event() -> UsageEvent {
        UsageEvent {
            occurred_at: "2026-12-20T10:00:00Z".into(),
            adapter_id: "pi".into(),
            source: "agent".into(),
            ..UsageEvent::default()
        }
    }

    #[test]
    fn usage_event_serde_roundtrip_and_null_invariants() {
        let ev = minimal_event();
        let value = serde_json::to_value(&ev).unwrap();
        assert!(value["input_tokens"].is_null());
        assert!(value["output_tokens"].is_null());
        assert!(value["currency"].is_null());
        assert!(value["actual_cost_nanos"].is_null());
        assert_eq!(value["request_count"], 1);
        assert_eq!(value["billing_source"], "unknown");
        assert_eq!(value["completeness"], "unknown");
        assert_eq!(value["cost_provenance"], "unknown");
        assert_eq!(value["cost_confidence"], "unknown");
        let back: UsageEvent = serde_json::from_value(value).unwrap();
        assert_eq!(back, ev);
        assert!(back.validate().is_ok());
    }

    #[test]
    fn usage_event_defaults_from_minimal_json() {
        let ev: UsageEvent = serde_json::from_value(json!({
            "occurred_at": "2026-12-20T10:00:00Z",
            "adapter_id": "gateway",
            "source": "gateway"
        }))
        .unwrap();
        assert_eq!(ev.request_count, 1);
        assert_eq!(ev.billing_source, BillingSource::Unknown);
        assert!(ev.input_tokens.is_none());
        assert!(ev.currency.is_none());
    }

    #[test]
    fn validation_rejects_bad_inputs() {
        let mut ev = minimal_event();
        ev.occurred_at = "yesterday".into();
        assert!(ev.validate().is_err());

        let mut ev = minimal_event();
        ev.request_count = 0;
        assert!(ev.validate().is_err());

        let mut ev = minimal_event();
        ev.currency = Some("usd".into());
        assert!(ev.validate().is_err());

        let mut ev = minimal_event();
        ev.actual_cost_nanos = Some(-1);
        assert!(ev.validate().is_err());

        let mut ev = minimal_event();
        ev.occurred_at = "2026-02-30T10:00:00Z".into();
        assert!(ev.validate().is_err());
    }

    #[test]
    fn timestamp_helpers_roundtrip_and_validate() {
        let epoch = parse_rfc3339_utc_epoch_secs("2026-12-20T10:00:00Z").unwrap();
        assert_eq!(format_rfc3339_utc(epoch), "2026-12-20T10:00:00Z");
        assert!(is_valid_rfc3339_utc("2024-02-29T23:59:59Z"));
        assert!(!is_valid_rfc3339_utc("2025-02-29T00:00:00Z"));
        assert!(!is_valid_rfc3339_utc("2026-12-20 10:00:00Z"));
        assert!(is_valid_rfc3339_utc("2026-12-20T10:00:00.123Z"));
        assert!(!is_valid_rfc3339_utc("2026-12-20T10:00:00+02:00"));
    }

    #[test]
    fn metadata_sanitiser_strips_prompt_and_secret_keys() {
        let raw = json!({
            "usage": {"input_tokens": 10, "prompt": "PROMPT_CANARY", "nested": {"content": "CANARY"}},
            "cost": 0.01,
            "api_key": "sk-SECRET_CANARY",
            "content": "CANARY",
            "messages": [{"role": "user", "content": "CANARY"}],
            "unknown_thing": "CANARY"
        });
        let clean = sanitize_metadata_value(&raw);
        let text = clean.to_string();
        assert!(!text.contains("CANARY"));
        assert!(!text.contains("SECRET"));
        assert_eq!(clean["usage"]["input_tokens"], 10);
        assert_eq!(clean["cost"], 0.01);
        assert!(clean["usage"].get("prompt").is_none());
        assert!(clean.get("messages").is_none());
    }

    #[test]
    fn enums_serde_and_parse() {
        for (bs, s) in [
            (BillingSource::PayAsYouGo, "pay_as_you_go"),
            (
                BillingSource::SubscriptionAllowance,
                "subscription_allowance",
            ),
            (BillingSource::SubscriptionFixed, "subscription_fixed"),
            (BillingSource::FreeTier, "free_tier"),
            (BillingSource::Byok, "byok"),
            (BillingSource::Unknown, "unknown"),
        ] {
            assert_eq!(serde_json::to_string(&bs).unwrap(), format!("\"{s}\""));
            assert_eq!(BillingSource::parse_str(s), Some(bs));
        }
        for (w, s) in [
            (AllowanceWindow::Rolling5h, "rolling_5h"),
            (AllowanceWindow::Weekly, "weekly"),
            (AllowanceWindow::Monthly, "monthly"),
        ] {
            assert_eq!(serde_json::to_string(&w).unwrap(), format!("\"{s}\""));
            assert_eq!(AllowanceWindow::parse_str(s), Some(w));
        }
        for (c, s) in [
            (
                CostProvenance::ProviderReportedActual,
                "provider_reported_actual",
            ),
            (
                CostProvenance::RegistryPricingEstimate,
                "registry_pricing_estimate",
            ),
            (CostProvenance::Unknown, "unknown"),
        ] {
            assert_eq!(CostProvenance::parse_str(s), Some(c));
        }
        for (c, s) in [
            (CostConfidence::High, "high"),
            (CostConfidence::Medium, "medium"),
            (CostConfidence::Low, "low"),
            (CostConfidence::Unknown, "unknown"),
        ] {
            assert_eq!(CostConfidence::parse_str(s), Some(c));
        }
        for (c, s) in [
            (Completeness::Complete, "complete"),
            (Completeness::Partial, "partial"),
            (Completeness::Interrupted, "interrupted"),
            (Completeness::Unknown, "unknown"),
        ] {
            assert_eq!(Completeness::parse_str(s), Some(c));
        }
    }

    #[test]
    fn allowance_fixed_outcome_roundtrip() {
        let snap = AllowanceSnapshot {
            id: String::new(),
            idempotency_key: None,
            provider_id: "opencode-go".into(),
            window: AllowanceWindow::Rolling5h,
            percent_consumed: 16.0,
            resets_at: Some("2026-12-20T15:00:00Z".into()),
            status: Some("ok".into()),
            rate_limit_status: None,
            observed_at: "2026-12-20T10:00:00Z".into(),
            adapter_id: "opencode-go".into(),
            raw_source_json: Some(json!({"percent": 16, "prompt": "CANARY"})),
        };
        assert!(snap.clone().validate().is_ok());
        let clean = snap.clone().sanitized();
        assert!(!clean
            .raw_source_json
            .unwrap()
            .to_string()
            .contains("CANARY"));
        let back: AllowanceSnapshot =
            serde_json::from_value(serde_json::to_value(&snap).unwrap()).unwrap();
        assert_eq!(back, snap);

        let fixed = FixedCharge {
            id: String::new(),
            idempotency_key: None,
            provider_id: "opencode-go".into(),
            period_start: Some("2026-12-01T00:00:00Z".into()),
            period_end: Some("2027-01-01T00:00:00Z".into()),
            amount_nanos: 10_000_000_000,
            currency: "USD".into(),
            charge_kind: ChargeKind::SubscriptionFixed,
            source: Some("manual".into()),
            recorded_at: "2026-12-20T10:00:00Z".into(),
            notes: None,
            raw_source_json: None,
        };
        assert!(fixed.clone().validate().is_ok());
        let back: FixedCharge =
            serde_json::from_value(serde_json::to_value(&fixed).unwrap()).unwrap();
        assert_eq!(back, fixed);

        let outcome = OutcomeRecord {
            id: String::new(),
            idempotency_key: None,
            task_id: Some("T-1".into()),
            session_id: None,
            project_id: None,
            outcome_kind: OutcomeKind::TaskCompleted,
            observed_at: "2026-12-20T10:00:00Z".into(),
            source: "manual".into(),
            evidence_ref: None,
            is_inferred: false,
            confidence: Some(CostConfidence::High),
            metadata_json: None,
        };
        assert!(outcome.clone().validate().is_ok());
        let back: OutcomeRecord =
            serde_json::from_value(serde_json::to_value(&outcome).unwrap()).unwrap();
        assert_eq!(back, outcome);
    }
}
