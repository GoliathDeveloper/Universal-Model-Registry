//! Protocol driver descriptors and provider health.
//!
//! Drivers describe *what* each protocol can do (spec §6.2). Capabilities use
//! [`TriState`] so "unknown" is explicit. Actual request/response translation
//! is added in later milestones; this module locks the capability surface.

use serde::{Deserialize, Serialize};
use umr_core::protocol::ProtocolId;
use umr_core::tristate::TriState;

pub mod discovery;
pub mod health;
pub mod http;
pub mod local_http;
pub mod local_status;
pub mod local_sync;
pub mod registry_import;
pub mod status;

pub use health::{
    is_probeable_url, probe_provider, probe_url, probe_with_stats, stats_present, ProbeConnector,
    ProbeError, ProbeResponse, ProviderHealthReport, SLOW_THRESHOLD_MS,
};

pub use discovery::{
    detect_quantization, discover_local_servers, discover_servers, drift_summary, parse_v1_models,
    DiscoveryError, DiscoveryResult, LocalDrift, LocalModel, LocalServer, OpenAIModel,
    V1ModelsConnector, V1ModelsResponse,
};

pub use status::{fetch_all, fetch_stats, parse_status, ServerStats, StatusConnector, StatusError};

pub use local_http::{endpoint_url, LocalServerConnector, DEFAULT_TIMEOUT};

pub use local_sync::{ensure_v1, plan_local_sync, plan_local_sync_all, LocalSyncPlan};

pub use local_status::{
    build_local_server_status, discover_local_statuses, discover_with_status,
    LocalServerConnectors, LocalServerStatus, LocalStatusError,
};

pub use registry_import::{
    import_local_servers, local_server_to_registry_entry, local_servers_to_entries,
    LocalRegistryEntry,
};

/// Static capabilities a protocol driver supports (or doesn't / may not).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct DriverCapabilities {
    pub streaming: TriState,
    pub tool_calling: TriState,
    pub reasoning: TriState,
    pub images: TriState,
    pub structured_output: TriState,
}

impl Default for DriverCapabilities {
    fn default() -> Self {
        DriverCapabilities {
            streaming: TriState::Unknown,
            tool_calling: TriState::Unknown,
            reasoning: TriState::Unknown,
            images: TriState::Unknown,
            structured_output: TriState::Unknown,
        }
    }
}

/// A protocol driver descriptor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtocolDriver {
    /// The protocol this driver speaks.
    pub protocol: ProtocolId,
    /// Human-readable name.
    pub display_name: String,
    /// Capabilities, as declared by the driver.
    pub capabilities: DriverCapabilities,
}

impl ProtocolDriver {
    /// Build a driver with all capabilities reported unknown.
    pub fn new(protocol: ProtocolId, display_name: impl Into<String>) -> Self {
        ProtocolDriver {
            protocol,
            display_name: display_name.into(),
            capabilities: DriverCapabilities::default(),
        }
    }

    /// How many capabilities have been explicitly declared (not unknown).
    pub fn declared_capability_count(&self) -> usize {
        let c = &self.capabilities;
        [
            c.streaming,
            c.tool_calling,
            c.reasoning,
            c.images,
            c.structured_output,
        ]
        .iter()
        .filter(|cap| !cap.is_unknown())
        .count()
    }

    /// Serialise the capability matrix to JSON (useful for API/debug output).
    pub fn capabilities_json(&self) -> serde_json::Value {
        serde_json::to_value(self.capabilities).unwrap_or(serde_json::Value::Null)
    }
}

/// Health of a provider after a connection/echo probe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProviderHealth {
    Healthy { latency_ms: u64 },
    Slow { latency_ms: u64 },
    Unreachable { reason: String },
}

impl ProviderHealth {
    /// Whether the probe succeeded at all.
    pub fn is_healthy(&self) -> bool {
        matches!(self, ProviderHealth::Healthy { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_driver_reports_all_unknown() {
        let d = ProtocolDriver::new(ProtocolId::openai_chat(), "OpenAI Chat");
        assert_eq!(d.declared_capability_count(), 0);
        assert_eq!(d.capabilities.streaming, TriState::Unknown);
    }

    #[test]
    fn declaring_capabilities_counts() {
        let mut d = ProtocolDriver::new(ProtocolId::anthropic_messages(), "Anthropic");
        d.capabilities.streaming = TriState::Supported;
        d.capabilities.tool_calling = TriState::Supported;
        d.capabilities.reasoning = TriState::Unknown;
        assert_eq!(d.declared_capability_count(), 2);
    }

    #[test]
    fn health_healthy_flag() {
        assert!(ProviderHealth::Healthy { latency_ms: 5 }.is_healthy());
        assert!(!ProviderHealth::Unreachable { reason: "x".into() }.is_healthy());
    }
}
