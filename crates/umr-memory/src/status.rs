//! Stage 1 ArcadeDB status probe (explicit states, no background polling).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use umr_core::registry::ArcadedbSettings;
use umr_secrets::SecretStoreBackend;

use crate::client::ArcadedbClient;
use crate::error::MemoryError;
use crate::schema::CURRENT_SCHEMA_VERSION;
use crate::util::result_rows;

/// Best-effort entity counts for status output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counts {
    pub trajectories: u64,
    pub steps: u64,
    pub sources: u64,
}

/// Status report returned by CLI/API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusReport {
    /// Explicit state: `disabled`, `config-error`, `secret-error`,
    /// `server-unreachable`, `auth-failed`, `db-missing`, `migration-pending`,
    /// `ok`, or `error`.
    pub state: String,
    /// Configured database name.
    pub database: String,
    /// Configured base URL.
    pub base_url: String,
    /// Server version (best effort).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_version: Option<String>,
    /// Recorded schema version (when database exists).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schema_version: Option<u32>,
    /// Additional human-readable detail (never secrets).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Entity counts (when reachable and migrated).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counts: Option<Counts>,
}

impl StatusReport {
    fn base(settings: &ArcadedbSettings, state: &str) -> Self {
        Self {
            state: state.to_string(),
            database: settings.database.clone(),
            base_url: settings.base_url.clone(),
            server_version: None,
            schema_version: None,
            message: None,
            counts: None,
        }
    }
}

/// Probe ArcadeDB and return an explicit status report. Never fails: state and
/// message encode errors (so `umr memory status` always returns a report).
pub fn check_status(settings: &ArcadedbSettings, secrets: &dyn SecretStoreBackend) -> StatusReport {
    if !settings.enabled {
        return StatusReport::base(settings, "disabled");
    }
    let problems = settings.validate();
    if !problems.is_empty() {
        let mut report = StatusReport::base(settings, "config-error");
        report.message = Some(problems.join("; "));
        return report;
    }
    let client = match ArcadedbClient::from_settings(settings, secrets) {
        Ok(client) => client,
        Err(MemoryError::Disabled) => return StatusReport::base(settings, "disabled"),
        Err(MemoryError::Config(message)) => {
            let mut report = StatusReport::base(settings, "config-error");
            report.message = Some(message);
            return report;
        }
        Err(MemoryError::Secret(message)) => {
            let mut report = StatusReport::base(settings, "secret-error");
            report.message = Some(message);
            return report;
        }
        Err(err) => {
            let mut report = StatusReport::base(settings, "error");
            report.message = Some(err.to_string());
            return report;
        }
    };
    match client.query("SELECT 1 AS ok", None, client.health_ms()) {
        Ok(_) => {}
        Err(MemoryError::DatabaseMissing(_)) => return StatusReport::base(settings, "db-missing"),
        Err(MemoryError::AuthFailed) => return StatusReport::base(settings, "auth-failed"),
        Err(MemoryError::Unreachable(message)) | Err(MemoryError::Timeout(message)) => {
            let mut report = StatusReport::base(settings, "server-unreachable");
            report.message = Some(message);
            return report;
        }
        Err(err) => {
            let mut report = StatusReport::base(settings, "error");
            report.message = Some(err.to_string());
            return report;
        }
    }
    let mut report = StatusReport::base(settings, "ok");
    report.server_version = client.server_version();
    let schema_version = match client.query(
        "SELECT schema_version FROM Meta WHERE key = 'schema' LIMIT 1",
        None,
        client.health_ms(),
    ) {
        Ok(value) => result_rows(&value)
            .into_iter()
            .next()
            .and_then(|row| row.get("schema_version").and_then(Value::as_u64))
            .map(|v| v as u32),
        Err(MemoryError::AuthFailed) => {
            let mut auth = StatusReport::base(settings, "auth-failed");
            auth.server_version = report.server_version;
            return auth;
        }
        Err(MemoryError::Unreachable(message)) | Err(MemoryError::Timeout(message)) => {
            let mut unreachable = StatusReport::base(settings, "server-unreachable");
            unreachable.message = Some(message);
            return unreachable;
        }
        Err(_) => None,
    };
    report.schema_version = schema_version;
    if schema_version != Some(CURRENT_SCHEMA_VERSION) {
        report.state = "migration-pending".to_string();
        report.message =
            Some("schema not initialised or outdated; run `umr memory migrate`".to_string());
        return report;
    }
    report.counts = fetch_counts(&client);
    report
}

fn fetch_counts(client: &ArcadedbClient) -> Option<Counts> {
    let trajectories = count_type(client, "Trajectory")?;
    let steps = count_type(client, "Step")?;
    let sources = count_type(client, "Source")?;
    Some(Counts {
        trajectories,
        steps,
        sources,
    })
}

fn count_type(client: &ArcadedbClient, type_name: &str) -> Option<u64> {
    let value = client
        .query(
            &format!("SELECT count(*) AS n FROM {type_name}"),
            None,
            client.health_ms(),
        )
        .ok()?;
    result_rows(&value)
        .into_iter()
        .next()
        .and_then(|row| row.get("n").and_then(Value::as_u64))
}
