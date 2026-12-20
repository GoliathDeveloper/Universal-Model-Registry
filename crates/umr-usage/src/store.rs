//! `UsageStore` trait and query/report DTOs.

use crate::compat::CompatibilityRecord;
use crate::event::{
    AllowanceSnapshot, AllowanceWindow, FixedCharge, IntegrationEvent, OutcomeRecord, UsageEvent,
};
use crate::health::AdapterHealth;
use crate::retention::{PruneReport, RetentionPolicy};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

/// Errors returned by a [`UsageStore`] implementation.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum StoreError {
    #[error("store error: {0}")]
    Internal(String),
    #[error("invalid usage data: {0}")]
    Invalid(String),
    #[error("serialization error: {0}")]
    Serialization(String),
    #[error("store is not supported: {0}")]
    Unsupported(String),
}

/// Result alias for usage store operations.
pub type StoreResult<T> = std::result::Result<T, StoreError>;

/// Outcome counts returned by idempotent ingestion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct IngestReport {
    #[serde(default)]
    pub inserted: usize,
    #[serde(default)]
    pub updated: usize,
    #[serde(default)]
    pub duplicates: usize,
    #[serde(default)]
    pub rejected: usize,
    #[serde(default)]
    pub malformed: usize,
}

impl IngestReport {
    pub fn is_empty(&self) -> bool {
        self.inserted == 0 && self.updated == 0 && self.duplicates == 0 && self.rejected == 0
    }
}

/// Read-only event query (day bucket + filters + limit/offset).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct UsageQuery {
    /// UTC day bucket (`YYYY-MM-DD`), matched against `occurred_at`.
    #[serde(default)]
    pub day: Option<String>,
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub to: Option<String>,
    #[serde(default)]
    pub provider_id: Option<String>,
    #[serde(default)]
    pub model_id: Option<String>,
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub parent_session_id: Option<String>,
    #[serde(default)]
    pub task_id: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub billing_source: Option<String>,
    /// Maximum rows to return (defaults to 100, capped by the store).
    #[serde(default)]
    pub limit: usize,
    #[serde(default)]
    pub offset: usize,
}

impl UsageQuery {
    pub fn day(day: impl Into<String>) -> Self {
        Self {
            day: Some(day.into()),
            ..Self::default()
        }
    }
}

/// Non-inference adapter event row (`usage_adapter_events`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdapterEventRecord {
    #[serde(default)]
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    pub adapter_id: String,
    pub adapter_schema_version: String,
    pub event_kind: String,
    pub occurred_at: String,
    #[serde(default)]
    pub agent_application: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub parent_session_id: Option<String>,
    #[serde(default)]
    pub agent_instance_id: Option<String>,
    #[serde(default)]
    pub agent_role: Option<String>,
    #[serde(default)]
    pub task_id: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub payload_json: Option<Value>,
    #[serde(default)]
    pub raw_source_json: Option<Value>,
}

/// Persistence contract for the canonical usage ledger (synchronous).
pub trait UsageStore: Send + Sync {
    fn ingest(&self, events: Vec<IntegrationEvent>) -> StoreResult<IngestReport>;
    fn query_events(&self, q: &UsageQuery) -> StoreResult<Vec<UsageEvent>>;

    fn insert_allowance_snapshots(&self, snaps: Vec<AllowanceSnapshot>) -> StoreResult<usize>;
    fn list_allowance_snapshots(
        &self,
        provider_id: Option<&str>,
        window: Option<AllowanceWindow>,
        limit: usize,
    ) -> StoreResult<Vec<AllowanceSnapshot>>;
    fn latest_allowance_snapshots(&self, provider_id: &str) -> StoreResult<Vec<AllowanceSnapshot>>;

    fn insert_fixed_charge(&self, charge: FixedCharge) -> StoreResult<bool>;
    fn list_fixed_charges(
        &self,
        provider_id: Option<&str>,
        limit: usize,
    ) -> StoreResult<Vec<FixedCharge>>;

    fn record_outcome(&self, outcome: OutcomeRecord) -> StoreResult<bool>;
    fn list_outcomes(&self, limit: usize) -> StoreResult<Vec<OutcomeRecord>>;

    fn list_adapter_events(&self, limit: usize) -> StoreResult<Vec<AdapterEventRecord>>;

    fn upsert_compatibility(&self, rec: CompatibilityRecord) -> StoreResult<()>;
    fn list_compatibility(&self) -> StoreResult<Vec<CompatibilityRecord>>;
    fn get_compatibility(&self, agent_id: &str) -> StoreResult<Option<CompatibilityRecord>>;

    fn upsert_adapter_health(&self, health: AdapterHealth) -> StoreResult<()>;
    fn list_adapter_health(&self) -> StoreResult<Vec<AdapterHealth>>;
    fn get_adapter_health(&self, adapter_id: &str) -> StoreResult<Option<AdapterHealth>>;

    fn prune(&self, policy: &RetentionPolicy) -> StoreResult<PruneReport>;
}
