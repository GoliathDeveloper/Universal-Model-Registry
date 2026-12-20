//! Adapter health tracking (last run, ok/error counts, schema version, auth
//! status, offline queue depth).

use serde::{Deserialize, Serialize};

/// Health snapshot of one adapter/emitter.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AdapterHealth {
    #[serde(default)]
    pub adapter_id: String,
    #[serde(default)]
    pub last_run: Option<String>,
    #[serde(default)]
    pub ok_count: u64,
    #[serde(default)]
    pub error_count: u64,
    #[serde(default)]
    pub schema_version: String,
    /// Auth status (`ok`, `missing`, `expired`, `unauthorized`) — never a secret.
    #[serde(default)]
    pub auth_status: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub offline_queue_depth: usize,
    #[serde(default)]
    pub last_error: Option<String>,
}

impl AdapterHealth {
    pub fn new(adapter_id: impl Into<String>, schema_version: impl Into<String>) -> Self {
        Self {
            adapter_id: adapter_id.into(),
            schema_version: schema_version.into(),
            ..Self::default()
        }
    }

    pub fn record_ok(&mut self, at: impl Into<String>) {
        self.last_run = Some(at.into());
        self.ok_count = self.ok_count.saturating_add(1);
        self.last_error = None;
    }

    pub fn record_error(&mut self, at: impl Into<String>, error: impl Into<String>) {
        self.last_run = Some(at.into());
        self.error_count = self.error_count.saturating_add(1);
        self.last_error = Some(error.into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_roundtrip_and_counters() {
        let mut health = AdapterHealth::new("pi", "pi-session-jsonl-v3");
        health.record_ok("2026-12-20T10:00:00Z");
        health.record_error("2026-12-20T10:05:00Z", "schema drift");
        health.auth_status = Some("ok".into());
        health.offline_queue_depth = 3;
        assert_eq!(health.ok_count, 1);
        assert_eq!(health.error_count, 1);
        assert_eq!(health.last_error.as_deref(), Some("schema drift"));
        let back: AdapterHealth =
            serde_json::from_value(serde_json::to_value(&health).unwrap()).unwrap();
        assert_eq!(back, health);
    }
}
