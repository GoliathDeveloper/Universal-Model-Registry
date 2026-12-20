//! Companion capability vocabulary (extension spec §4) and declarations.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Capability support state. `Unknown` is used when support cannot be
/// determined without claiming equivalence; missing data stays null/Unknown.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityState {
    Supported,
    PartiallySupported,
    NotSupported,
    Experimental,
    #[default]
    Unknown,
}

impl CapabilityState {
    pub fn as_str(self) -> &'static str {
        match self {
            CapabilityState::Supported => "supported",
            CapabilityState::PartiallySupported => "partially_supported",
            CapabilityState::NotSupported => "not_supported",
            CapabilityState::Experimental => "experimental",
            CapabilityState::Unknown => "unknown",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "supported" => Some(CapabilityState::Supported),
            "partially_supported" | "partially supported" => {
                Some(CapabilityState::PartiallySupported)
            }
            "not_supported" | "not supported" => Some(CapabilityState::NotSupported),
            "experimental" => Some(CapabilityState::Experimental),
            "unknown" => Some(CapabilityState::Unknown),
            _ => None,
        }
    }
}

/// The 13 required companion capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequiredCapability {
    AgentIdentification,
    AgentVersion,
    ProjectIdentification,
    SessionIdentification,
    ParentSessionIdentification,
    ModelIdentification,
    ProviderIdentification,
    RequestLifecycle,
    TokenUsage,
    CostMetadata,
    ToolExecutionEvents,
    SubagentRelationships,
    TaskOutcome,
}

impl RequiredCapability {
    /// All 13 required capabilities in canonical order.
    pub const ALL: [RequiredCapability; 13] = [
        RequiredCapability::AgentIdentification,
        RequiredCapability::AgentVersion,
        RequiredCapability::ProjectIdentification,
        RequiredCapability::SessionIdentification,
        RequiredCapability::ParentSessionIdentification,
        RequiredCapability::ModelIdentification,
        RequiredCapability::ProviderIdentification,
        RequiredCapability::RequestLifecycle,
        RequiredCapability::TokenUsage,
        RequiredCapability::CostMetadata,
        RequiredCapability::ToolExecutionEvents,
        RequiredCapability::SubagentRelationships,
        RequiredCapability::TaskOutcome,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            RequiredCapability::AgentIdentification => "agent_identification",
            RequiredCapability::AgentVersion => "agent_version",
            RequiredCapability::ProjectIdentification => "project_identification",
            RequiredCapability::SessionIdentification => "session_identification",
            RequiredCapability::ParentSessionIdentification => "parent_session_identification",
            RequiredCapability::ModelIdentification => "model_identification",
            RequiredCapability::ProviderIdentification => "provider_identification",
            RequiredCapability::RequestLifecycle => "request_lifecycle",
            RequiredCapability::TokenUsage => "token_usage",
            RequiredCapability::CostMetadata => "cost_metadata",
            RequiredCapability::ToolExecutionEvents => "tool_execution_events",
            RequiredCapability::SubagentRelationships => "subagent_relationships",
            RequiredCapability::TaskOutcome => "task_outcome",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        let lower = s.trim().to_ascii_lowercase();
        RequiredCapability::ALL
            .iter()
            .copied()
            .find(|c| c.as_str() == lower)
    }
}

/// Integration method (spec methods A-F).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntegrationMethod {
    /// A: native extension
    NativeExtension,
    /// B: lifecycle hooks
    LifecycleHooks,
    /// C: structured session logs
    StructuredSessionLog,
    /// D: protocol-level instrumentation
    ProtocolInstrumentation,
    /// E: IDE integration
    IdeIntegration,
    /// F: cloud-agent APIs
    CloudApi,
}

impl IntegrationMethod {
    pub const ALL: [IntegrationMethod; 6] = [
        IntegrationMethod::NativeExtension,
        IntegrationMethod::LifecycleHooks,
        IntegrationMethod::StructuredSessionLog,
        IntegrationMethod::ProtocolInstrumentation,
        IntegrationMethod::IdeIntegration,
        IntegrationMethod::CloudApi,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            IntegrationMethod::NativeExtension => "native_extension",
            IntegrationMethod::LifecycleHooks => "lifecycle_hooks",
            IntegrationMethod::StructuredSessionLog => "structured_session_log",
            IntegrationMethod::ProtocolInstrumentation => "protocol_instrumentation",
            IntegrationMethod::IdeIntegration => "ide_integration",
            IntegrationMethod::CloudApi => "cloud_api",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        let lower = s.trim().to_ascii_lowercase();
        IntegrationMethod::ALL
            .iter()
            .copied()
            .find(|m| m.as_str() == lower)
    }
}

/// Compatibility/integration status of an agent adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntegrationStatus {
    Planned,
    Researching,
    Experimental,
    Supported,
    Deprecated,
}

impl IntegrationStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            IntegrationStatus::Planned => "planned",
            IntegrationStatus::Researching => "researching",
            IntegrationStatus::Experimental => "experimental",
            IntegrationStatus::Supported => "supported",
            IntegrationStatus::Deprecated => "deprecated",
        }
    }

    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "planned" => Some(IntegrationStatus::Planned),
            "researching" => Some(IntegrationStatus::Researching),
            "experimental" => Some(IntegrationStatus::Experimental),
            "supported" => Some(IntegrationStatus::Supported),
            "deprecated" => Some(IntegrationStatus::Deprecated),
            _ => None,
        }
    }
}

/// Capability declaration of an adapter: one explicit state per required
/// capability (never omitted) plus fine-grained usage fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterCapabilities {
    /// One explicit state per required capability; never omitted/assumed.
    #[serde(default)]
    pub required: BTreeMap<RequiredCapability, CapabilityState>,
    #[serde(default)]
    pub tokens_input: CapabilityState,
    #[serde(default)]
    pub tokens_output: CapabilityState,
    #[serde(default)]
    pub tokens_reasoning: CapabilityState,
    #[serde(default)]
    pub cache_read: CapabilityState,
    #[serde(default)]
    pub cache_write: CapabilityState,
    #[serde(default)]
    pub cost_actual: CapabilityState,
    #[serde(default)]
    pub cost_estimated: CapabilityState,
    #[serde(default)]
    pub currency: CapabilityState,
    #[serde(default)]
    pub allowance_consumption: CapabilityState,
    #[serde(default)]
    pub ttft: CapabilityState,
    #[serde(default)]
    pub task_id: CapabilityState,
    #[serde(default)]
    pub historical_import: bool,
    #[serde(default)]
    pub live_events: bool,
}

impl Default for AdapterCapabilities {
    fn default() -> Self {
        let mut required = BTreeMap::new();
        for cap in RequiredCapability::ALL {
            required.insert(cap, CapabilityState::Unknown);
        }
        Self {
            required,
            tokens_input: CapabilityState::Unknown,
            tokens_output: CapabilityState::Unknown,
            tokens_reasoning: CapabilityState::Unknown,
            cache_read: CapabilityState::Unknown,
            cache_write: CapabilityState::Unknown,
            cost_actual: CapabilityState::Unknown,
            cost_estimated: CapabilityState::Unknown,
            currency: CapabilityState::Unknown,
            allowance_consumption: CapabilityState::Unknown,
            ttft: CapabilityState::Unknown,
            task_id: CapabilityState::Unknown,
            historical_import: false,
            live_events: false,
        }
    }
}

impl AdapterCapabilities {
    /// Ensure all 13 required capabilities have an explicit state (defaulting
    /// missing ones to `Unknown`).
    pub fn completed(mut self) -> Self {
        for cap in RequiredCapability::ALL {
            self.required.entry(cap).or_insert(CapabilityState::Unknown);
        }
        self
    }

    /// Validate that every required capability is explicitly declared.
    pub fn validate(&self) -> Result<(), String> {
        for cap in RequiredCapability::ALL {
            if !self.required.contains_key(&cap) {
                return Err(format!(
                    "required capability '{}' is missing from declaration",
                    cap.as_str()
                ));
            }
        }
        Ok(())
    }

    pub fn state(&self, cap: RequiredCapability) -> CapabilityState {
        self.required
            .get(&cap)
            .copied()
            .unwrap_or(CapabilityState::Unknown)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_13_required_capabilities_are_covered_by_default() {
        let caps = AdapterCapabilities::default();
        assert_eq!(caps.required.len(), 13);
        assert!(caps.validate().is_ok());
        for cap in RequiredCapability::ALL {
            assert_eq!(caps.state(cap), CapabilityState::Unknown);
        }
    }

    #[test]
    fn capability_states_and_methods_roundtrip() {
        for state in [
            CapabilityState::Supported,
            CapabilityState::PartiallySupported,
            CapabilityState::NotSupported,
            CapabilityState::Experimental,
            CapabilityState::Unknown,
        ] {
            let json = serde_json::to_string(&state).unwrap();
            let back: CapabilityState = serde_json::from_str(&json).unwrap();
            assert_eq!(back, state);
            assert_eq!(CapabilityState::parse_str(state.as_str()), Some(state));
        }
        assert_eq!(
            serde_json::to_string(&CapabilityState::PartiallySupported).unwrap(),
            "\"partially_supported\""
        );
        assert_eq!(IntegrationMethod::ALL.len(), 6);
        for method in IntegrationMethod::ALL {
            let json = serde_json::to_string(&method).unwrap();
            let back: IntegrationMethod = serde_json::from_str(&json).unwrap();
            assert_eq!(back, method);
        }
        for status in [
            IntegrationStatus::Planned,
            IntegrationStatus::Researching,
            IntegrationStatus::Experimental,
            IntegrationStatus::Supported,
            IntegrationStatus::Deprecated,
        ] {
            let json = serde_json::to_string(&status).unwrap();
            let back: IntegrationStatus = serde_json::from_str(&json).unwrap();
            assert_eq!(back, status);
        }
        for cap in RequiredCapability::ALL {
            let json = serde_json::to_string(&cap).unwrap();
            let back: RequiredCapability = serde_json::from_str(&json).unwrap();
            assert_eq!(back, cap);
        }
    }

    #[test]
    fn validate_flags_missing_required_capability() {
        let mut caps = AdapterCapabilities::default();
        caps.required.remove(&RequiredCapability::TaskOutcome);
        assert!(caps.validate().is_err());
        let completed = caps.completed();
        assert!(completed.validate().is_ok());
        assert_eq!(
            completed.state(RequiredCapability::TaskOutcome),
            CapabilityState::Unknown
        );
    }

    #[test]
    fn adapter_capabilities_serde_roundtrip() {
        let mut caps = AdapterCapabilities::default();
        caps.required
            .insert(RequiredCapability::TokenUsage, CapabilityState::Supported);
        caps.required.insert(
            RequiredCapability::CostMetadata,
            CapabilityState::PartiallySupported,
        );
        caps.tokens_input = CapabilityState::Supported;
        caps.tokens_output = CapabilityState::Supported;
        caps.historical_import = true;
        let back: AdapterCapabilities =
            serde_json::from_value(serde_json::to_value(&caps).unwrap()).unwrap();
        assert_eq!(back, caps);
    }
}
