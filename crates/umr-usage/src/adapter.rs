//! Object-safe synchronous adapter contracts (companion capability model).
//!
//! Concrete agent adapters land in Inc-3a/4/5; this crate defines the shared
//! trait surface and registry so adapters are additive (no canonical schema
//! changes).

use crate::capability::{AdapterCapabilities, IntegrationMethod};
use crate::compat::CompatibilityRecord;
use crate::event::IntegrationEvent;
use crate::health::AdapterHealth;
use crate::store::IngestReport;
use crate::UsageError;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use crate::billing::{
    BillingCapabilities, BillingHttp, BillingHttpResponse, PlanMetadata, ProviderBillingAdapter,
};

/// Outcome of read-only agent data detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DetectionStatus {
    Available,
    NoData,
    Unsupported,
    Experimental,
}

use serde::{Deserialize, Serialize};

/// Detection result returned by [`IntegrationAdapter::detect`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterDetection {
    pub adapter_id: String,
    pub status: DetectionStatus,
    #[serde(default)]
    pub source_path: Option<String>,
    #[serde(default)]
    pub detail: Option<String>,
}

impl AdapterDetection {
    pub fn available(adapter_id: impl Into<String>, path: impl Into<String>) -> Self {
        Self {
            adapter_id: adapter_id.into(),
            status: DetectionStatus::Available,
            source_path: Some(path.into()),
            detail: None,
        }
    }

    pub fn no_data(adapter_id: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            adapter_id: adapter_id.into(),
            status: DetectionStatus::NoData,
            source_path: None,
            detail: Some(detail.into()),
        }
    }

    pub fn unsupported(adapter_id: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            adapter_id: adapter_id.into(),
            status: DetectionStatus::Unsupported,
            source_path: None,
            detail: Some(detail.into()),
        }
    }
}

/// Context handed to an agent usage adapter import.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ImportContext {
    pub home: PathBuf,
    pub since: Option<String>,
    pub dry_run: bool,
    pub limit: Option<usize>,
}

/// Result of an adapter import/parse batch.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ImportBatch {
    pub events: Vec<IntegrationEvent>,
    pub diagnostics: Vec<ParseDiagnostic>,
    pub skipped: usize,
}

/// Non-fatal parse/import diagnostic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParseDiagnostic {
    #[serde(default)]
    pub line: Option<usize>,
    pub message: String,
}

/// Pure session-log input (source text + optional name for diagnostics).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionLogInput {
    #[serde(default)]
    pub source_name: Option<String>,
    pub content: String,
}

impl SessionLogInput {
    pub fn new(content: impl Into<String>) -> Self {
        Self {
            source_name: None,
            content: content.into(),
        }
    }

    pub fn with_name(source_name: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            source_name: Some(source_name.into()),
            content: content.into(),
        }
    }
}

/// Pure parser output: events plus non-fatal diagnostics.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ParsedEvents {
    pub events: Vec<IntegrationEvent>,
    pub diagnostics: Vec<ParseDiagnostic>,
}

/// Base integration adapter capability/health contract.
pub trait IntegrationAdapter: Send + Sync {
    /// Stable id, e.g. `"pi"`.
    fn adapter_id(&self) -> &str;
    fn display_name(&self) -> &str;
    /// Versioned adapter event schema id.
    fn schema_version(&self) -> &str;
    /// Integration methods A-F used by this adapter.
    fn integration_methods(&self) -> &[IntegrationMethod];
    fn capabilities(&self) -> AdapterCapabilities;
    fn compatibility(&self) -> CompatibilityRecord;
    fn health(&self) -> AdapterHealth;
    /// Read-only detection over `home`; explicit `NoData`/`Unsupported`.
    fn detect(&self, home: &Path) -> AdapterDetection;
}

/// Agent usage adapter that can import historical session data.
pub trait AgentUsageAdapter: IntegrationAdapter {
    fn import(&self, ctx: &ImportContext) -> Result<ImportBatch, UsageError>;
    /// Supported source format ids, e.g. `"pi-session-jsonl-v3"`.
    fn supported_formats(&self) -> &[&'static str];
}

/// Pure session-log parser contract (no filesystem/env access).
pub trait SessionLogImporter {
    fn parse_session_log(&self, input: &SessionLogInput) -> Result<ParsedEvents, UsageError>;
    fn schema_version(&self) -> &str;
    fn capabilities(&self) -> AdapterCapabilities;
}

/// Live/batched event emitter contract (async delivery + offline spool are
/// emitter concerns; the trait itself is synchronous).
pub trait LiveUsageEmitter: Send + Sync {
    fn emitter_id(&self) -> &str;
    fn schema_version(&self) -> &str;
    fn emit_batch(&self, events: Vec<IntegrationEvent>) -> Result<IngestReport, UsageError>;
    fn queue_depth(&self) -> usize;
}

/// Registry of integration adapters keyed by adapter id.
#[derive(Clone, Default)]
pub struct AdapterRegistry {
    adapters: Vec<Arc<dyn IntegrationAdapter>>,
}

impl AdapterRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, adapter: Arc<dyn IntegrationAdapter>) {
        let id = adapter.adapter_id().to_string();
        self.adapters.retain(|a| a.adapter_id() != id);
        self.adapters.push(adapter);
    }

    pub fn get(&self, adapter_id: &str) -> Option<Arc<dyn IntegrationAdapter>> {
        self.adapters
            .iter()
            .find(|a| a.adapter_id() == adapter_id)
            .cloned()
    }

    pub fn list(&self) -> &[Arc<dyn IntegrationAdapter>] {
        &self.adapters
    }

    pub fn compatibility_records(&self) -> Vec<CompatibilityRecord> {
        let mut records: Vec<_> = self.adapters.iter().map(|a| a.compatibility()).collect();
        records.sort_by(|a, b| a.agent_id.cmp(&b.agent_id));
        records
    }
}

impl std::fmt::Debug for AdapterRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdapterRegistry")
            .field(
                "adapter_ids",
                &self
                    .adapters
                    .iter()
                    .map(|a| a.adapter_id())
                    .collect::<Vec<_>>(),
            )
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detection_and_input_helpers_roundtrip() {
        let det = AdapterDetection::no_data("aider", "no analytics file");
        assert_eq!(det.status, DetectionStatus::NoData);
        let json = serde_json::to_string(&det).unwrap();
        assert!(json.contains("no_data"));
        let back: AdapterDetection = serde_json::from_str(&json).unwrap();
        assert_eq!(back, det);

        let input = SessionLogInput::with_name("session.jsonl", "{}");
        assert_eq!(input.source_name.as_deref(), Some("session.jsonl"));
        let registry = AdapterRegistry::new();
        assert!(registry.list().is_empty());
    }
}
