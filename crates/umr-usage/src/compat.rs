//! Compatibility registry rows (agent, vendor, methods, OS, versions, telemetry
//! fields, subagent/provider/local-model support, status, verification, docs).

use crate::capability::{CapabilityState, IntegrationMethod, IntegrationStatus};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// One agent integration's compatibility record (stored in
/// `adapter_compatibility`, surfaced by `/api/v1/usage/integrations`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompatibilityRecord {
    /// Stable agent id (primary key).
    pub agent_id: String,
    #[serde(default)]
    pub vendor: Option<String>,
    /// Integration methods A-F used by the adapter.
    #[serde(default)]
    pub integration_methods: Vec<IntegrationMethod>,
    #[serde(default)]
    pub operating_systems: Vec<String>,
    #[serde(default)]
    pub supported_versions: Vec<String>,
    #[serde(default)]
    pub telemetry_fields: Vec<String>,
    #[serde(default)]
    pub subagent_support: Option<CapabilityState>,
    #[serde(default)]
    pub provider_flexibility: Option<String>,
    #[serde(default)]
    pub local_model_support: Option<String>,
    pub integration_status: IntegrationStatus,
    #[serde(default)]
    pub last_verified: Option<String>,
    #[serde(default)]
    pub docs_links: Vec<String>,
    #[serde(default)]
    pub updated_at: String,
}

impl CompatibilityRecord {
    pub fn validate(&self) -> Result<(), String> {
        if self.agent_id.trim().is_empty() {
            return Err("agent_id must not be empty".to_string());
        }
        if self.integration_methods.is_empty() {
            return Err("integration_methods must declare at least one method".to_string());
        }
        if self.operating_systems.is_empty() {
            return Err("operating_systems must not be empty".to_string());
        }
        if self.supported_versions.is_empty() {
            return Err("supported_versions must not be empty".to_string());
        }
        if self.telemetry_fields.is_empty() {
            return Err("telemetry_fields must not be empty".to_string());
        }
        if self.docs_links.is_empty() {
            return Err("docs_links must not be empty".to_string());
        }
        Ok(())
    }
}

/// Compatibility registry keyed by `agent_id` (deterministic ordering).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompatibilityRegistry {
    #[serde(default)]
    pub records: BTreeMap<String, CompatibilityRecord>,
}

impl CompatibilityRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, record: CompatibilityRecord) {
        self.records.insert(record.agent_id.clone(), record);
    }

    pub fn get(&self, agent_id: &str) -> Option<&CompatibilityRecord> {
        self.records.get(agent_id)
    }

    pub fn list(&self) -> Vec<&CompatibilityRecord> {
        self.records.values().collect()
    }

    pub fn validate(&self) -> Vec<String> {
        let mut problems = Vec::new();
        for (id, record) in &self.records {
            if id != &record.agent_id {
                problems.push(format!(
                    "compatibility record key '{id}' != agent_id '{}'",
                    record.agent_id
                ));
            }
            if let Err(err) = record.validate() {
                problems.push(format!("compatibility.{id}: {err}"));
            }
        }
        problems
    }
}

/// Research-backed compatibility rows for the six existing agents. Statuses
/// are `Researching`/`Planned` until their usage adapters land (Inc-3a/4/5).
pub fn default_compatibility_registry() -> CompatibilityRegistry {
    let mut reg = CompatibilityRegistry::new();
    let verified = Some("2026-12-20".to_string());
    let updated = "2026-12-20T00:00:00Z".to_string();
    let all_desktop = || {
        vec![
            "macOS".to_string(),
            "Linux".to_string(),
            "Windows".to_string(),
        ]
    };
    let required_fields = || {
        vec![
            "agent_identification".to_string(),
            "agent_version".to_string(),
            "project_identification".to_string(),
            "session_identification".to_string(),
            "parent_session_identification".to_string(),
            "model_identification".to_string(),
            "provider_identification".to_string(),
            "request_lifecycle".to_string(),
            "token_usage".to_string(),
            "cost_metadata".to_string(),
            "tool_execution_events".to_string(),
            "subagent_relationships".to_string(),
            "task_outcome".to_string(),
        ]
    };

    reg.insert(CompatibilityRecord {
        agent_id: "pi".into(),
        vendor: Some("open-source (agent vendor neutral)".into()),
        integration_methods: vec![
            IntegrationMethod::NativeExtension,
            IntegrationMethod::LifecycleHooks,
            IntegrationMethod::StructuredSessionLog,
        ],
        operating_systems: all_desktop(),
        supported_versions: vec!["session-jsonl-v3".into()],
        telemetry_fields: required_fields(),
        subagent_support: Some(CapabilityState::Supported),
        provider_flexibility: Some("high".into()),
        local_model_support: Some("yes".into()),
        integration_status: IntegrationStatus::Researching,
        last_verified: verified.clone(),
        docs_links: vec![
            "https://github.com/badlogic/pi-mono".into(),
            "docs/extensions.md".into(),
        ],
        updated_at: updated.clone(),
    });

    reg.insert(CompatibilityRecord {
        agent_id: "opencode".into(),
        vendor: Some("open-source".into()),
        integration_methods: vec![
            IntegrationMethod::StructuredSessionLog,
            IntegrationMethod::ProtocolInstrumentation,
            IntegrationMethod::CloudApi,
        ],
        operating_systems: all_desktop(),
        supported_versions: vec!["opencode-db-v1.18.21".into()],
        telemetry_fields: required_fields(),
        subagent_support: Some(CapabilityState::Supported),
        provider_flexibility: Some("high".into()),
        local_model_support: Some("yes".into()),
        integration_status: IntegrationStatus::Researching,
        last_verified: verified.clone(),
        docs_links: vec!["https://opencode.ai/docs".into()],
        updated_at: updated.clone(),
    });

    reg.insert(CompatibilityRecord {
        agent_id: "claude-code".into(),
        vendor: Some("Anthropic".into()),
        integration_methods: vec![
            IntegrationMethod::LifecycleHooks,
            IntegrationMethod::StructuredSessionLog,
        ],
        operating_systems: all_desktop(),
        supported_versions: vec!["claude-code-jsonl".into()],
        telemetry_fields: required_fields(),
        subagent_support: Some(CapabilityState::PartiallySupported),
        provider_flexibility: Some("medium (Anthropic/Bedrock/Vertex)".into()),
        local_model_support: Some("limited".into()),
        integration_status: IntegrationStatus::Planned,
        last_verified: verified.clone(),
        docs_links: vec!["https://docs.anthropic.com/en/docs/claude-code".into()],
        updated_at: updated.clone(),
    });

    reg.insert(CompatibilityRecord {
        agent_id: "codex".into(),
        vendor: Some("OpenAI".into()),
        integration_methods: vec![IntegrationMethod::StructuredSessionLog],
        operating_systems: all_desktop(),
        supported_versions: vec!["codex-rollout-jsonl".into()],
        telemetry_fields: required_fields(),
        subagent_support: Some(CapabilityState::Unknown),
        provider_flexibility: Some("medium (OpenAI/custom providers)".into()),
        local_model_support: Some("limited".into()),
        integration_status: IntegrationStatus::Planned,
        last_verified: verified.clone(),
        docs_links: vec!["https://github.com/openai/codex".into()],
        updated_at: updated.clone(),
    });

    reg.insert(CompatibilityRecord {
        agent_id: "aider".into(),
        vendor: Some("open-source".into()),
        integration_methods: vec![IntegrationMethod::StructuredSessionLog],
        operating_systems: all_desktop(),
        supported_versions: vec!["aider-analytics-jsonl".into()],
        telemetry_fields: required_fields(),
        subagent_support: Some(CapabilityState::NotSupported),
        provider_flexibility: Some("high".into()),
        local_model_support: Some("yes".into()),
        integration_status: IntegrationStatus::Planned,
        last_verified: verified.clone(),
        docs_links: vec!["https://aider.chat/docs".into()],
        updated_at: updated.clone(),
    });

    reg.insert(CompatibilityRecord {
        agent_id: "gemini-cli".into(),
        vendor: Some("Google".into()),
        integration_methods: vec![IntegrationMethod::StructuredSessionLog],
        operating_systems: all_desktop(),
        supported_versions: vec!["gemini-cli-session-json".into()],
        telemetry_fields: required_fields(),
        subagent_support: Some(CapabilityState::Unknown),
        provider_flexibility: Some("medium (Google AI/Vertex)".into()),
        local_model_support: Some("limited".into()),
        integration_status: IntegrationStatus::Planned,
        last_verified: verified,
        docs_links: vec!["https://github.com/google-gemini/gemini-cli".into()],
        updated_at: updated,
    });

    reg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compatibility_record_roundtrip_and_validate() {
        let reg = default_compatibility_registry();
        assert_eq!(reg.records.len(), 6);
        assert!(reg.validate().is_empty(), "{:?}", reg.validate());
        let rec = reg.get("pi").unwrap();
        assert!(rec.validate().is_ok());
        assert!(!rec.integration_methods.is_empty());
        assert!(!rec.docs_links.is_empty());
        assert!(rec.last_verified.is_some());
        assert_eq!(rec.integration_status, IntegrationStatus::Researching);
        let json = serde_json::to_string(rec).unwrap();
        let back: CompatibilityRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(&back, rec);
        assert_eq!(
            serde_json::to_value(rec).unwrap()["integration_status"],
            "researching"
        );

        let reg_back: CompatibilityRegistry =
            serde_json::from_value(serde_json::to_value(&reg).unwrap()).unwrap();
        assert_eq!(reg_back, reg);
    }

    #[test]
    fn invalid_record_is_rejected() {
        let mut rec = default_compatibility_registry().get("pi").unwrap().clone();
        rec.docs_links.clear();
        assert!(rec.validate().is_err());
        rec.agent_id = String::new();
        assert!(rec.validate().is_err());
    }
}
