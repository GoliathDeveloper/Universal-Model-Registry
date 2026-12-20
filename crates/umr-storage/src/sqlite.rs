//! SQLite-backed operational store.
//!
//! The JSONC registry is the source of truth in UMR. This store holds only
//! *derived* operational data — provider health probes, discovery runs, sync
//! history and import history. It never stores secret values (spec §18); none
//! of the records it persist contains secrets.
//!
//! The schema is created eagerly on construction via `CREATE TABLE IF NOT
//! EXISTS` DDL, so both [`SqliteOperationStore::memory`] and
//! [`SqliteOperationStore::open`] are ready to use immediately.

use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use rusqlite::{params, Connection};

use crate::{
    DiscoveryRun, ImportRecord, OperationStore, ProviderHealthRecord, StoreError, StoreResult,
    SyncRecord,
};

/// SQLite-backed implementation of [`OperationStore`].
///
/// Holds a single [`rusqlite::Connection`] behind a `Mutex`; the guard is
/// held only for the duration of a single operation.
pub struct SqliteOperationStore {
    conn: Mutex<Connection>,
}

impl From<rusqlite::Error> for StoreError {
    fn from(e: rusqlite::Error) -> Self {
        StoreError::Sqlite(e.to_string())
    }
}

impl SqliteOperationStore {
    /// Open an in-memory database and create the schema.
    pub fn memory() -> StoreResult<Self> {
        let conn = Connection::open_in_memory()?;
        Self::with_connection(conn)
    }

    /// Open a persistent database at `path` and create the schema.
    ///
    /// On Unix the database file is restricted to owner read/write (`0o600`,
    /// spec §13 / M10 MED-1) since operational history is not for other users.
    pub fn open(
        path: impl Into<PathBuf> + std::convert::AsRef<std::path::Path>,
    ) -> StoreResult<Self> {
        let path = path.into();
        let conn = Connection::open(&path)?;
        restrict_db_permissions(&path);
        Self::with_connection(conn)
    }

    /// Create a store around an already-open connection, running versioned
    /// migrations (baseline operational tables + usage tables).
    fn with_connection(mut conn: Connection) -> StoreResult<Self> {
        crate::usage_sqlite::run_migrations(&mut conn)?;
        Ok(SqliteOperationStore {
            conn: Mutex::new(conn),
        })
    }

    /// Lock the connection, treating a poisoned mutex as an internal error.
    fn conn(&self) -> StoreResult<MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| StoreError::Internal("sqlite connection poisoned".to_string()))
    }

    fn run<T>(&self, f: impl FnOnce(&Connection) -> StoreResult<T>) -> StoreResult<T> {
        let guard = self.conn()?;
        f(&guard)
    }
}

/// Best-effort restrict the SQLite database file to owner read/write (`0o600`)
/// on Unix (spec §13, M10 MED-1). No-op on non-Unix platforms.
#[cfg(unix)]
fn restrict_db_permissions(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = std::fs::metadata(path) {
        let mut perms = meta.permissions();
        perms.set_mode(0o600);
        let _ = std::fs::set_permissions(path, perms);
    }
}

#[cfg(not(unix))]
fn restrict_db_permissions(_path: &std::path::Path) {}

impl OperationStore for SqliteOperationStore {
    fn record_provider_health(&self, health: ProviderHealthRecord) -> StoreResult<()> {
        self.run(|conn| {
            conn.execute(
                r#"INSERT INTO provider_health
                       (provider_id, healthy, latency_ms, reason, probed_at)
                   VALUES (?1, ?2, ?3, ?4, ?5)
               ON CONFLICT(provider_id) DO UPDATE SET
                    healthy    = excluded.healthy,
                    latency_ms = excluded.latency_ms,
                    reason     = excluded.reason,
                    probed_at  = excluded.probed_at"#,
                params![
                    health.provider_id,
                    health.healthy as i64,
                    health.latency_ms.map(|v| v as i64),
                    health.reason,
                    health.probed_at,
                ],
            )?;
            Ok(())
        })
    }

    fn latest_health(&self, provider_id: &str) -> Option<ProviderHealthRecord> {
        self.run(|conn| {
            let row = conn.query_row(
                "SELECT provider_id, healthy, latency_ms, reason, probed_at
                   FROM provider_health
                  WHERE provider_id = ?1",
                params![provider_id],
                |row| {
                    Ok(ProviderHealthRecord {
                        provider_id: row.get(0)?,
                        healthy: row.get(1)?,
                        latency_ms: row.get::<_, Option<i64>>(2)?.map(|v| v as u64),
                        reason: row.get(3)?,
                        probed_at: row.get(4)?,
                    })
                },
            );
            match row {
                Ok(record) => Ok(Some(record)),
                // No row, or any read failure, yields no health rather than panicking.
                Err(_) => Ok(None),
            }
        })
        .unwrap_or_default()
    }

    fn record_discovery(&self, run: DiscoveryRun) -> StoreResult<()> {
        self.run(|conn| {
            conn.execute(
                "INSERT INTO discovery_runs (provider_id, discovered_at, models_found)
                 VALUES (?1, ?2, ?3)",
                params![run.provider_id, run.discovered_at, run.models_found as i64],
            )?;
            Ok(())
        })
    }

    fn record_sync(&self, sync: SyncRecord) -> StoreResult<()> {
        self.run(|conn| {
            conn.execute(
                "INSERT INTO syncs (agent_id, applied, changes, applied_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    sync.agent_id,
                    sync.applied as i64,
                    sync.changes as i64,
                    sync.applied_at,
                ],
            )?;
            Ok(())
        })
    }

    fn sync_history(&self, limit: usize) -> Vec<SyncRecord> {
        self.run(|conn| {
            let mut stmt = conn.prepare(
                "SELECT agent_id, applied, changes, applied_at
                   FROM syncs
                  ORDER BY rowid DESC
                  LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit], |row| {
                Ok(SyncRecord {
                    agent_id: row.get(0)?,
                    applied: row.get(1)?,
                    changes: row.get::<_, i64>(2)? as usize,
                    applied_at: row.get(3)?,
                })
            })?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
        .unwrap_or_default()
    }

    fn record_import(&self, import: ImportRecord) -> StoreResult<()> {
        self.run(|conn| {
            conn.execute(
                "INSERT INTO imports (agent_id, providers_imported, imported_at)
                 VALUES (?1, ?2, ?3)",
                params![
                    import.agent_id,
                    import.providers_imported as i64,
                    import.imported_at,
                ],
            )?;
            Ok(())
        })
    }

    fn import_history(&self, limit: usize) -> Vec<ImportRecord> {
        self.run(|conn| {
            let mut stmt = conn.prepare(
                "SELECT agent_id, providers_imported, imported_at
                   FROM imports
                  ORDER BY rowid DESC
                  LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![limit], |row| {
                Ok(ImportRecord {
                    agent_id: row.get(0)?,
                    providers_imported: row.get::<_, i64>(1)? as usize,
                    imported_at: row.get(2)?,
                })
            })?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
        .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn health(
        provider_id: &str,
        healthy: bool,
        latency: Option<u64>,
        at: &str,
    ) -> ProviderHealthRecord {
        ProviderHealthRecord {
            provider_id: provider_id.into(),
            healthy,
            latency_ms: latency,
            reason: if healthy {
                None
            } else {
                Some("transient".into())
            },
            probed_at: at.into(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn open_restricts_database_file_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("umr-sqlite-perms-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("operations.sqlite");

        let store = SqliteOperationStore::open(&path).expect("open");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "SQLite db file must be owner-only");

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn health_round_trips_and_upserts() {
        let store = SqliteOperationStore::memory().unwrap();

        // Unknown provider returns no health.
        assert!(store.latest_health("openrouter").is_none());

        // First probe for the provider.
        store
            .record_provider_health(health("openrouter", false, None, "t1"))
            .unwrap();

        // Upsert: same provider, newer probe replaces the row.
        store
            .record_provider_health(health("openrouter", true, Some(12), "t2"))
            .unwrap();

        let latest = store
            .latest_health("openrouter")
            .expect("provider should exist");
        assert_eq!(latest.provider_id, "openrouter");
        assert!(latest.healthy);
        assert_eq!(latest.latency_ms, Some(12));

        // A second provider is stored independently.
        store
            .record_provider_health(health("gemini", true, Some(3), "t3"))
            .unwrap();
        assert_eq!(store.latest_health("openrouter").unwrap().probed_at, "t2");
        assert_eq!(store.latest_health("gemini").unwrap().probed_at, "t3");

        // Only two rows exist overall — the upsert did not append.
        let count: i64 = store
            .run(|conn| {
                let n = conn.query_row("SELECT COUNT(*) FROM provider_health", [], |r| r.get(0))?;
                Ok::<i64, StoreError>(n)
            })
            .unwrap();
        assert_eq!(count, 2);
    }

    #[test]
    fn sync_history_is_latest_first_and_honors_limit() {
        let store = SqliteOperationStore::memory().unwrap();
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
        assert_eq!(history[1].applied_at, "t3");
        assert_eq!(history[2].applied_at, "t2");

        // A limit above the row count returns every row in reverse order.
        let all = store.sync_history(10);
        assert_eq!(all.len(), 5);
        assert_eq!(all[0].applied_at, "t4");
        assert_eq!(all[4].applied_at, "t0");
    }

    #[test]
    fn import_history_is_latest_first_and_honors_limit() {
        let store = SqliteOperationStore::memory().unwrap();
        for i in 0..4 {
            store
                .record_import(ImportRecord {
                    agent_id: "cline".into(),
                    providers_imported: i as usize + 1,
                    imported_at: format!("t{i}"),
                })
                .unwrap();
        }

        let history = store.import_history(2);
        assert_eq!(history.len(), 2);
        assert_eq!(history[0].imported_at, "t3");
        assert_eq!(history[0].providers_imported, 4);
        assert_eq!(history[1].imported_at, "t2");
    }

    #[test]
    fn discovery_runs_append_history() {
        let store = SqliteOperationStore::memory().unwrap();
        for i in 0..3 {
            store
                .record_discovery(DiscoveryRun {
                    provider_id: "openrouter".into(),
                    discovered_at: format!("t{i}"),
                    models_found: i * 10,
                })
                .unwrap();
        }

        let count: i64 = store
            .run(|conn| {
                let n = conn.query_row("SELECT COUNT(*) FROM discovery_runs", [], |r| r.get(0))?;
                Ok::<i64, StoreError>(n)
            })
            .unwrap();
        assert_eq!(count, 3);
    }
}
