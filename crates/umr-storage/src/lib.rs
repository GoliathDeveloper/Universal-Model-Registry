//! Operational (derived-state) store.
//!
//! The JSONC registry is the source of truth. This crate stores only *derived*
//! operational data — sync history, health probes, discovery runs — never
//! secrets (spec §18). The production backend is SQLite; an in-memory
//! implementation is provided for tests and the CLI.

use std::collections::VecDeque;
use thiserror::Error;

mod sqlite;
pub mod usage_sink_bridge;
pub mod usage_sqlite;
pub use sqlite::SqliteOperationStore;
pub use usage_sqlite::SqliteUsageStore;

/// Environment variable overriding the operational SQLite database path.
pub const OPERATIONS_DB_ENV: &str = "UMR_OPERATIONS_DB";

/// Default operational DB path under the given home directory
/// (`~/.local/share/umr/operations.sqlite` per design §5.5).
pub fn default_operations_db_path(home: &std::path::Path) -> std::path::PathBuf {
    home.join(".local")
        .join("share")
        .join("umr")
        .join("operations.sqlite")
}

/// Resolve the operational DB path: `$UMR_OPERATIONS_DB` override, else the
/// default under `home`.
pub fn resolve_operations_db_path(home: &std::path::Path) -> std::path::PathBuf {
    if let Ok(env) = std::env::var(OPERATIONS_DB_ENV) {
        if !env.is_empty() {
            return std::path::PathBuf::from(env);
        }
    }
    default_operations_db_path(home)
}

/// Errors from the operational store.
#[derive(Debug, Error)]
pub enum StoreError {
    #[error("store error: {0}")]
    Internal(String),
    #[error("sqlite error: {0}")]
    Sqlite(String),
    #[error("invalid data: {0}")]
    Invalid(String),
}

/// Result alias.
pub type StoreResult<T> = std::result::Result<T, StoreError>;

/// Latest health probe result for a provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderHealthRecord {
    pub provider_id: String,
    pub healthy: bool,
    pub latency_ms: Option<u64>,
    pub reason: Option<String>,
    pub probed_at: String,
}

/// A discovery run over a provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveryRun {
    pub provider_id: String,
    pub discovered_at: String,
    pub models_found: usize,
}

/// A synchronisation event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncRecord {
    pub agent_id: String,
    pub applied: bool,
    pub changes: usize,
    pub applied_at: String,
}

/// A synchronisation event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportRecord {
    pub agent_id: String,
    pub providers_imported: usize,
    pub imported_at: String,
}

/// The operational store interface.
pub trait OperationStore: Send + Sync {
    fn record_provider_health(&self, health: ProviderHealthRecord) -> StoreResult<()>;
    fn latest_health(&self, provider_id: &str) -> Option<ProviderHealthRecord>;
    fn record_discovery(&self, run: DiscoveryRun) -> StoreResult<()>;
    fn record_sync(&self, sync: SyncRecord) -> StoreResult<()>;
    fn sync_history(&self, limit: usize) -> Vec<SyncRecord>;
    fn record_import(&self, import: ImportRecord) -> StoreResult<()>;
    fn import_history(&self, limit: usize) -> Vec<ImportRecord>;
}

/// In-memory operational store. Not persistent.
#[derive(Debug, Default)]
pub struct InMemoryOperationStore {
    health: std::sync::Mutex<std::collections::BTreeMap<String, ProviderHealthRecord>>,
    syncs: std::sync::Mutex<VecDeque<SyncRecord>>,
    imports: std::sync::Mutex<VecDeque<ImportRecord>>,
}

impl InMemoryOperationStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl OperationStore for InMemoryOperationStore {
    fn record_provider_health(&self, health: ProviderHealthRecord) -> StoreResult<()> {
        self.health
            .lock()
            .unwrap()
            .insert(health.provider_id.clone(), health);
        Ok(())
    }

    fn latest_health(&self, provider_id: &str) -> Option<ProviderHealthRecord> {
        self.health.lock().unwrap().get(provider_id).cloned()
    }

    fn record_discovery(&self, _run: DiscoveryRun) -> StoreResult<()> {
        // Kept as part of the interface; retained for future reporting.
        Ok(())
    }

    fn record_sync(&self, sync: SyncRecord) -> StoreResult<()> {
        self.syncs.lock().unwrap().push_back(sync);
        Ok(())
    }

    fn sync_history(&self, limit: usize) -> Vec<SyncRecord> {
        self.syncs
            .lock()
            .unwrap()
            .iter()
            .rev()
            .take(limit)
            .cloned()
            .collect()
    }

    fn record_import(&self, import: ImportRecord) -> StoreResult<()> {
        self.imports.lock().unwrap().push_back(import);
        Ok(())
    }

    fn import_history(&self, limit: usize) -> Vec<ImportRecord> {
        self.imports
            .lock()
            .unwrap()
            .iter()
            .rev()
            .take(limit)
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_is_latest_per_provider() {
        let store = InMemoryOperationStore::new();
        store
            .record_provider_health(ProviderHealthRecord {
                provider_id: "openrouter".into(),
                healthy: false,
                latency_ms: None,
                reason: Some("down".into()),
                probed_at: "t1".into(),
            })
            .unwrap();
        store
            .record_provider_health(ProviderHealthRecord {
                provider_id: "openrouter".into(),
                healthy: true,
                latency_ms: Some(10),
                reason: None,
                probed_at: "t2".into(),
            })
            .unwrap();
        let latest = store.latest_health("openrouter").unwrap();
        assert!(latest.healthy);
        assert_eq!(latest.latency_ms, Some(10));
    }

    #[test]
    fn sync_history_is_latest_first_and_capped() {
        let store = InMemoryOperationStore::new();
        for i in 0..5 {
            store
                .record_sync(SyncRecord {
                    agent_id: "opencode".into(),
                    applied: true,
                    changes: i,
                    applied_at: format!("t{i}"),
                })
                .unwrap();
        }
        let history = store.sync_history(3);
        assert_eq!(history.len(), 3);
        assert_eq!(history[0].applied_at, "t4");
    }
}
