//! Stage 1 ArcadeDB schema bootstrap, migrations, and source catalog seeding.

use serde_json::{json, Value};
use umr_core::registry::ArcadedbSettings;
use umr_secrets::SecretStoreBackend;

use crate::catalog::{catalog_lookup, SOURCE_CATALOG};
use crate::client::ArcadedbClient;
use crate::error::MemoryError;
use crate::util::{format_rfc3339, result_rows, row_rid, unix_now_secs};

/// Current logical schema version recorded in `Meta.schema_version`.
pub const CURRENT_SCHEMA_VERSION: u32 = 1;

const M1_TYPES_PROPERTIES: &[&str] = &[
    "CREATE DOCUMENT TYPE Meta IF NOT EXISTS",
    "CREATE VERTEX TYPE Trajectory IF NOT EXISTS",
    "CREATE VERTEX TYPE Step IF NOT EXISTS",
    "CREATE VERTEX TYPE Source IF NOT EXISTS",
    "CREATE PROPERTY Meta.key IF NOT EXISTS STRING",
    "CREATE PROPERTY Meta.schema_version IF NOT EXISTS INTEGER",
    "CREATE PROPERTY Meta.applied_steps IF NOT EXISTS STRING",
    "CREATE PROPERTY Meta.updated_at IF NOT EXISTS STRING",
    "CREATE PROPERTY Trajectory.agent IF NOT EXISTS STRING",
    "CREATE PROPERTY Trajectory.project IF NOT EXISTS STRING",
    "CREATE PROPERTY Trajectory.session_id IF NOT EXISTS STRING",
    "CREATE PROPERTY Trajectory.task_id IF NOT EXISTS STRING",
    "CREATE PROPERTY Trajectory.source_id IF NOT EXISTS STRING",
    "CREATE PROPERTY Trajectory.outcome IF NOT EXISTS STRING",
    "CREATE PROPERTY Trajectory.teacher_or_model IF NOT EXISTS STRING",
    "CREATE PROPERTY Trajectory.harness IF NOT EXISTS STRING",
    "CREATE PROPERTY Trajectory.step_count IF NOT EXISTS INTEGER",
    "CREATE PROPERTY Trajectory.instruction_snippet IF NOT EXISTS STRING",
    "CREATE PROPERTY Trajectory.text_snippet IF NOT EXISTS STRING",
    "CREATE PROPERTY Trajectory.trust IF NOT EXISTS STRING",
    "CREATE PROPERTY Trajectory.recorded_at IF NOT EXISTS STRING",
    "CREATE PROPERTY Trajectory.content_hash IF NOT EXISTS STRING",
    "CREATE PROPERTY Step.trajectory_id IF NOT EXISTS STRING",
    "CREATE PROPERTY Step.idx IF NOT EXISTS INTEGER",
    "CREATE PROPERTY Step.role IF NOT EXISTS STRING",
    "CREATE PROPERTY Step.text_snippet IF NOT EXISTS STRING",
    "CREATE PROPERTY Source.name IF NOT EXISTS STRING",
    "CREATE PROPERTY Source.huggingface_id IF NOT EXISTS STRING",
    "CREATE PROPERTY Source.license IF NOT EXISTS STRING",
    "CREATE PROPERTY Source.allowed_use IF NOT EXISTS STRING",
    "CREATE PROPERTY Source.attribution_text IF NOT EXISTS STRING",
    "CREATE PROPERTY Source.trust IF NOT EXISTS STRING",
    "CREATE PROPERTY Source.ingested_at IF NOT EXISTS STRING",
    "CREATE PROPERTY Source.rows_total IF NOT EXISTS LONG",
];

const M2_EDGES: &[&str] = &[
    "CREATE EDGE TYPE ran IF NOT EXISTS UNIDIRECTIONAL",
    "CREATE EDGE TYPE next IF NOT EXISTS UNIDIRECTIONAL",
    "CREATE EDGE TYPE from_source IF NOT EXISTS UNIDIRECTIONAL",
    "CREATE EDGE TYPE same_task_family IF NOT EXISTS UNIDIRECTIONAL",
    "CREATE EDGE TYPE similar_failure IF NOT EXISTS UNIDIRECTIONAL",
];

const M3_INDEXES: &[&str] = &[
    "CREATE INDEX Trajectory_natural_key IF NOT EXISTS ON Trajectory (agent, project, session_id, task_id) UNIQUE",
    "CREATE INDEX Trajectory_content_hash_idx IF NOT EXISTS ON Trajectory (content_hash) NOTUNIQUE",
    "CREATE INDEX Step_unique_idx IF NOT EXISTS ON Step (trajectory_id, idx) UNIQUE",
    "CREATE INDEX Step_text_fts IF NOT EXISTS ON Step (text_snippet) FULL_TEXT",
    "CREATE INDEX Trajectory_instr_fts IF NOT EXISTS ON Trajectory (instruction_snippet) FULL_TEXT",
];

const M4_SOURCES: &str = "M4_sources";

/// Result of a migration/bootstrap run.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MigrateReport {
    /// Database migrated.
    pub database: String,
    /// Current schema version after the run.
    pub schema_version: u32,
    /// Applied migration step ids.
    pub applied_steps: Vec<String>,
    /// True when the schema was already current and nothing changed.
    pub already_current: bool,
    /// True when `--create-db` created the database.
    pub created_database: bool,
    /// Number of trusted catalog sources upserted during this run.
    pub sources_seeded: usize,
}

#[derive(Debug, Clone, Default)]
struct MetaState {
    schema_version: Option<u32>,
    applied_steps: Vec<String>,
}

/// Run (or resume) idempotent Stage 1 schema migrations.
pub fn migrate(
    settings: &ArcadedbSettings,
    secrets: &dyn SecretStoreBackend,
    create_db: bool,
) -> Result<MigrateReport, MemoryError> {
    let client = ArcadedbClient::from_settings(settings, secrets)?;
    let mut created_database = false;
    if create_db {
        if !database_reachable(&client)? {
            client.create_database()?;
            created_database = true;
        }
    } else if !database_reachable(&client)? {
        return Err(MemoryError::DatabaseMissing(client.database().to_string()));
    }

    let meta = read_meta(&client)?;
    let mut applied = meta.applied_steps.clone();
    let all_step_ids = ["M1_types_properties", "M2_edges", "M3_indexes", M4_SOURCES];
    if meta.schema_version == Some(CURRENT_SCHEMA_VERSION)
        && all_step_ids
            .iter()
            .all(|step| applied.iter().any(|s| s == step))
    {
        return Ok(MigrateReport {
            database: client.database().to_string(),
            schema_version: CURRENT_SCHEMA_VERSION,
            applied_steps: applied,
            already_current: true,
            created_database,
            sources_seeded: 0,
        });
    }

    let mut sources_seeded = 0usize;
    for (step_id, statements) in [
        ("M1_types_properties", M1_TYPES_PROPERTIES),
        ("M2_edges", M2_EDGES),
        ("M3_indexes", M3_INDEXES),
    ] {
        if applied.iter().any(|s| s == step_id) {
            continue;
        }
        for sql in statements {
            client.command_retry(sql, None, client.batch_ms())?;
        }
        applied.push(step_id.to_string());
        write_meta(&client, None, &applied)?;
    }
    if !applied.iter().any(|s| s == M4_SOURCES) {
        sources_seeded = seed_sources(&client)?;
        applied.push(M4_SOURCES.to_string());
    }
    write_meta(&client, Some(CURRENT_SCHEMA_VERSION), &applied)?;
    Ok(MigrateReport {
        database: client.database().to_string(),
        schema_version: CURRENT_SCHEMA_VERSION,
        applied_steps: applied,
        already_current: false,
        created_database,
        sources_seeded,
    })
}

fn database_reachable(client: &ArcadedbClient) -> Result<bool, MemoryError> {
    match client.query("SELECT 1 AS ok", None, client.health_ms()) {
        Ok(_) => Ok(true),
        Err(MemoryError::DatabaseMissing(_)) => Ok(false),
        Err(err) => Err(err),
    }
}

fn read_meta(client: &ArcadedbClient) -> Result<MetaState, MemoryError> {
    let value = match client.query(
        "SELECT schema_version, applied_steps FROM Meta WHERE key = 'schema' LIMIT 1",
        None,
        client.health_ms(),
    ) {
        Ok(value) => value,
        Err(
            err @ (MemoryError::AuthFailed
            | MemoryError::Unreachable(_)
            | MemoryError::Timeout(_)
            | MemoryError::DatabaseMissing(_)
            | MemoryError::Config(_)
            | MemoryError::Secret(_)
            | MemoryError::Disabled),
        ) => return Err(err),
        Err(_) => return Ok(MetaState::default()),
    };
    let Some(row) = result_rows(&value).into_iter().next() else {
        return Ok(MetaState::default());
    };
    let schema_version = row
        .get("schema_version")
        .and_then(Value::as_u64)
        .map(|v| v as u32);
    let applied_steps = match row.get("applied_steps") {
        Some(Value::String(text)) => serde_json::from_str::<Vec<String>>(text).unwrap_or_default(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    };
    Ok(MetaState {
        schema_version,
        applied_steps,
    })
}

fn write_meta(
    client: &ArcadedbClient,
    schema_version: Option<u32>,
    steps: &[String],
) -> Result<(), MemoryError> {
    let version = schema_version.unwrap_or(0);
    let steps_json = serde_json::to_string(steps).unwrap_or_else(|_| "[]".to_string());
    let updated_at = format_rfc3339(unix_now_secs());
    let existing = client.query(
        "SELECT @rid FROM Meta WHERE key = 'schema' LIMIT 1",
        None,
        client.health_ms(),
    )?;
    let params = json!({
        "schema_version": version,
        "applied_steps": steps_json,
        "updated_at": updated_at
    });
    if result_rows(&existing)
        .into_iter()
        .any(|row| row_rid(&row).is_some())
    {
        client.command_retry(
            "UPDATE Meta SET schema_version = :schema_version, applied_steps = :applied_steps, updated_at = :updated_at WHERE key = 'schema'",
            Some(params),
            client.batch_ms(),
        )?;
    } else {
        let mut params = params;
        if let Some(obj) = params.as_object_mut() {
            obj.insert("key".to_string(), Value::String("schema".to_string()));
        }
        client.command_retry(
            "INSERT INTO Meta SET key = :key, schema_version = :schema_version, applied_steps = :applied_steps, updated_at = :updated_at",
            Some(params),
            client.batch_ms(),
        )?;
    }
    Ok(())
}

fn seed_sources(client: &ArcadedbClient) -> Result<usize, MemoryError> {
    let ingested_at = format_rfc3339(unix_now_secs());
    let mut count = 0usize;
    for entry in SOURCE_CATALOG {
        let existing = client.query(
            "SELECT @rid FROM Source WHERE name = :name LIMIT 1",
            Some(json!({"name": entry.name})),
            client.health_ms(),
        )?;
        if result_rows(&existing)
            .into_iter()
            .any(|r| row_rid(&r).is_some())
        {
            client.command_retry(
                "UPDATE Source SET huggingface_id = :huggingface_id, license = :license, allowed_use = :allowed_use, attribution_text = :attribution_text, trust = :trust WHERE name = :name",
                Some(json!({
                    "name": entry.name,
                    "huggingface_id": entry.huggingface_id,
                    "license": entry.license,
                    "allowed_use": entry.allowed_use,
                    "attribution_text": entry.attribution_text,
                    "trust": entry.trust,
                })),
                client.batch_ms(),
            )?;
        } else {
            client.command_retry(
                "INSERT INTO Source SET name = :name, huggingface_id = :huggingface_id, license = :license, allowed_use = :allowed_use, attribution_text = :attribution_text, trust = :trust, ingested_at = :ingested_at, rows_total = 0",
                Some(json!({
                    "name": entry.name,
                    "huggingface_id": entry.huggingface_id,
                    "license": entry.license,
                    "allowed_use": entry.allowed_use,
                    "attribution_text": entry.attribution_text,
                    "trust": entry.trust,
                    "ingested_at": ingested_at,
                })),
                client.batch_ms(),
            )?;
        }
        count += 1;
    }
    Ok(count)
}

/// Ensure a Source vertex exists for `source_id`; returns `(rid, known_in_catalog)`.
pub(crate) fn ensure_source(
    client: &ArcadedbClient,
    source_id: &str,
) -> Result<(String, bool), MemoryError> {
    let existing = client.query(
        "SELECT @rid FROM Source WHERE name = :name LIMIT 1",
        Some(json!({"name": source_id})),
        client.health_ms(),
    )?;
    if let Some(rid) = result_rows(&existing).into_iter().find_map(|r| row_rid(&r)) {
        return Ok((rid, catalog_lookup(source_id).is_some()));
    }
    let known = catalog_lookup(source_id);
    let (license, allowed_use, attribution, trust) = match known {
        Some(entry) => (
            entry.license,
            entry.allowed_use,
            entry.attribution_text,
            entry.trust,
        ),
        None => ("unknown", "", "", "community"),
    };
    client.command_retry(
        "INSERT INTO Source SET name = :name, huggingface_id = :huggingface_id, license = :license, allowed_use = :allowed_use, attribution_text = :attribution_text, trust = :trust, ingested_at = :ingested_at, rows_total = 0",
        Some(json!({
            "name": source_id,
            "huggingface_id": known.map(|e| e.huggingface_id).unwrap_or(""),
            "license": license,
            "allowed_use": allowed_use,
            "attribution_text": attribution,
            "trust": trust,
            "ingested_at": format_rfc3339(unix_now_secs()),
        })),
        client.batch_ms(),
    )?;
    let fetched = client.query(
        "SELECT @rid FROM Source WHERE name = :name LIMIT 1",
        Some(json!({"name": source_id})),
        client.health_ms(),
    )?;
    let rid = result_rows(&fetched)
        .into_iter()
        .find_map(|r| row_rid(&r))
        .ok_or_else(|| MemoryError::Protocol(format!("source '{source_id}' was not created")))?;
    Ok((rid, known.is_some()))
}
