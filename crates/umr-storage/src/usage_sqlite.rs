//! SQLite usage ledger store, versioned migration runner and usage tables.
//!
//! One connection is held behind a `Mutex`; every ingest/prune batch is one
//! transaction. Raw metadata is sanitised before it reaches SQL (no secret or
//! prompt content is stored).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use rusqlite::types::Value as SqlValue;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension};
use umr_usage::compat::CompatibilityRecord;
use umr_usage::event::{
    now_rfc3339_utc, AllowanceSnapshot, AllowanceWindow, BillingSource, ChargeKind, Completeness,
    CostConfidence, CostProvenance, FixedCharge, IntegrationEvent, OutcomeKind, OutcomeRecord,
    UsageEvent,
};
use umr_usage::health::AdapterHealth;
use umr_usage::ingest::{
    prepare_allowance_snapshot, prepare_fixed_charge, prepare_integration_event,
    prepare_outcome_record, validate_batch_len, PreparedItem,
};
use umr_usage::openrouter::{
    OpenRouterActivityAggregate, OpenRouterAggregateQuery, OpenRouterConnection,
    OpenRouterCreditPurchase, OpenRouterCreditsSnapshot, OpenRouterGenerationLink,
    OpenRouterKeySnapshot, OpenRouterStore,
};
use umr_usage::retention::{PruneReport, RetentionPolicy};
use umr_usage::store::{
    AdapterEventRecord, IngestReport, StoreError as UsageStoreError,
    StoreResult as UsageStoreResult, UsageQuery, UsageStore,
};
use umr_usage::UsageError;

use crate::{StoreError, StoreResult};

// ---------------------------------------------------------------------------
// Migrations
// ---------------------------------------------------------------------------

const MIGRATIONS: &[(i64, &str)] = &[
    (1, BASELINE_SCHEMA),
    (2, USAGE_SCHEMA),
    (3, OPENROUTER_SCHEMA),
];

const BASELINE_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS provider_health (
    provider_id TEXT PRIMARY KEY,
    healthy INTEGER NOT NULL,
    latency_ms INTEGER,
    reason TEXT,
    probed_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS discovery_runs (
    provider_id TEXT NOT NULL,
    discovered_at TEXT NOT NULL,
    models_found INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS syncs (
    agent_id TEXT NOT NULL,
    applied INTEGER NOT NULL,
    changes INTEGER NOT NULL,
    applied_at TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS imports (
    agent_id TEXT NOT NULL,
    providers_imported INTEGER NOT NULL,
    imported_at TEXT NOT NULL
);
"#;

const USAGE_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS usage_events (
    id TEXT PRIMARY KEY,
    idempotency_key TEXT NOT NULL UNIQUE,
    occurred_at TEXT NOT NULL,
    ingested_at TEXT NOT NULL,
    source TEXT NOT NULL,
    adapter_id TEXT NOT NULL,
    adapter_version TEXT,
    adapter_schema_version TEXT,
    provider_id TEXT,
    provider_endpoint TEXT,
    model_id TEXT,
    model_version TEXT,
    agent_id TEXT,
    agent_version TEXT,
    agent_role TEXT,
    project_id TEXT,
    cwd TEXT,
    session_id TEXT,
    parent_session_id TEXT,
    agent_instance_id TEXT,
    task_id TEXT,
    agent_vendor TEXT,
    agent_application TEXT,
    model_provider TEXT,
    inference_endpoint TEXT,
    model_identifier TEXT,
    billing_provider TEXT,
    input_tokens INTEGER,
    output_tokens INTEGER,
    reasoning_tokens INTEGER,
    cache_read_tokens INTEGER,
    cache_write_tokens INTEGER,
    request_count INTEGER NOT NULL DEFAULT 1,
    duration_ms INTEGER,
    ttft_ms INTEGER,
    tokens_per_second REAL,
    actual_cost_nanos INTEGER,
    estimated_cost_nanos INTEGER,
    currency TEXT,
    billing_source TEXT NOT NULL DEFAULT 'unknown',
    cost_provenance TEXT NOT NULL DEFAULT 'unknown',
    cost_confidence TEXT NOT NULL DEFAULT 'unknown',
    allowance_consumption_json TEXT,
    usage_metadata_json TEXT,
    raw_source_json TEXT,
    completeness TEXT NOT NULL DEFAULT 'unknown'
);
CREATE INDEX IF NOT EXISTS idx_usage_events_time ON usage_events(occurred_at);
CREATE INDEX IF NOT EXISTS idx_usage_events_dims
    ON usage_events(provider_id, model_id, agent_id, project_id, session_id);

CREATE TABLE IF NOT EXISTS usage_allowance_snapshots (
    id TEXT PRIMARY KEY,
    idempotency_key TEXT NOT NULL UNIQUE,
    provider_id TEXT NOT NULL,
    window TEXT NOT NULL,
    percent_consumed REAL NOT NULL,
    resets_at TEXT,
    status TEXT,
    rate_limit_status TEXT,
    observed_at TEXT NOT NULL,
    adapter_id TEXT NOT NULL,
    raw_source_json TEXT
);
CREATE INDEX IF NOT EXISTS idx_usage_allowance_observed
    ON usage_allowance_snapshots(provider_id, observed_at);

CREATE TABLE IF NOT EXISTS usage_fixed_charges (
    id TEXT PRIMARY KEY,
    idempotency_key TEXT NOT NULL UNIQUE,
    provider_id TEXT NOT NULL,
    period_start TEXT,
    period_end TEXT,
    amount_nanos INTEGER NOT NULL,
    currency TEXT NOT NULL,
    charge_kind TEXT NOT NULL,
    source TEXT,
    recorded_at TEXT NOT NULL,
    notes TEXT,
    raw_source_json TEXT
);

CREATE TABLE IF NOT EXISTS usage_outcomes (
    id TEXT PRIMARY KEY,
    idempotency_key TEXT NOT NULL UNIQUE,
    task_id TEXT,
    session_id TEXT,
    project_id TEXT,
    outcome_kind TEXT NOT NULL,
    observed_at TEXT NOT NULL,
    source TEXT NOT NULL,
    evidence_ref TEXT,
    is_inferred INTEGER NOT NULL DEFAULT 0,
    confidence TEXT,
    metadata_json TEXT
);

CREATE TABLE IF NOT EXISTS usage_adapter_events (
    id TEXT PRIMARY KEY,
    idempotency_key TEXT NOT NULL UNIQUE,
    adapter_id TEXT NOT NULL,
    adapter_schema_version TEXT NOT NULL,
    event_kind TEXT NOT NULL,
    occurred_at TEXT NOT NULL,
    agent_application TEXT,
    session_id TEXT,
    parent_session_id TEXT,
    agent_instance_id TEXT,
    agent_role TEXT,
    task_id TEXT,
    project_id TEXT,
    payload_json TEXT,
    raw_source_json TEXT
);
CREATE INDEX IF NOT EXISTS idx_usage_adapter_events_time
    ON usage_adapter_events(occurred_at);

CREATE TABLE IF NOT EXISTS adapter_compatibility (
    agent_id TEXT PRIMARY KEY,
    vendor TEXT,
    integration_method TEXT,
    operating_systems_json TEXT,
    supported_versions_json TEXT,
    telemetry_fields_json TEXT,
    subagent_support TEXT,
    provider_flexibility TEXT,
    local_model_support TEXT,
    integration_status TEXT NOT NULL,
    last_verified TEXT,
    docs_links_json TEXT,
    updated_at TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS usage_adapter_health (
    adapter_id TEXT PRIMARY KEY,
    last_run TEXT,
    ok_count INTEGER NOT NULL DEFAULT 0,
    error_count INTEGER NOT NULL DEFAULT 0,
    schema_version TEXT NOT NULL,
    auth_status TEXT,
    status TEXT,
    offline_queue_depth INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    updated_at TEXT NOT NULL
);
"#;

const OPENROUTER_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS openrouter_connections (
    id TEXT PRIMARY KEY,
    provider_id TEXT NOT NULL DEFAULT 'openrouter',
    label TEXT,
    secret_ref TEXT NOT NULL,
    auth_kind TEXT NOT NULL DEFAULT 'inference',
    capabilities_json TEXT,
    scopes_json TEXT,
    status TEXT NOT NULL DEFAULT 'active',
    created_at TEXT NOT NULL,
    last_verified_at TEXT,
    rotated_at TEXT,
    revoked_at TEXT,
    last_error TEXT
);

CREATE TABLE IF NOT EXISTS openrouter_generation_links (
    generation_id TEXT PRIMARY KEY,
    request_id TEXT,
    parent_generation_id TEXT,
    event_id TEXT,
    event_idempotency_key TEXT,
    provider_id TEXT NOT NULL DEFAULT 'openrouter',
    requested_model TEXT,
    resolved_model TEXT,
    model_variant TEXT,
    upstream_provider TEXT,
    upstream_endpoint_id TEXT,
    is_byok INTEGER,
    byok_status TEXT,
    actual_cost_nanos INTEGER,
    upstream_inference_cost_nanos INTEGER,
    upstream_inference_input_cost_nanos INTEGER,
    upstream_inference_output_cost_nanos INTEGER,
    upstream_inference_request_cost_nanos INTEGER,
    cache_discount_nanos INTEGER,
    estimated_upstream_cost_nanos INTEGER,
    currency TEXT,
    cost_source TEXT NOT NULL DEFAULT 'unknown',
    finish_reason TEXT,
    native_finish_reason TEXT,
    status TEXT,
    latency_ms INTEGER,
    generation_time_ms INTEGER,
    moderation_latency_ms INTEGER,
    ttft_ms INTEGER,
    tokens_per_second REAL,
    streamed INTEGER,
    cancelled INTEGER,
    session_id TEXT,
    external_user TEXT,
    api_key_id TEXT,
    workspace_id TEXT,
    trace_id TEXT,
    app_id TEXT,
    router TEXT,
    service_tier TEXT,
    data_region TEXT,
    service_tier_billed TEXT,
    provider_responses_json TEXT,
    raw_generation_json TEXT,
    first_seen_at TEXT NOT NULL,
    last_synced_at TEXT NOT NULL,
    lookup_status TEXT NOT NULL DEFAULT 'linked'
);
CREATE INDEX IF NOT EXISTS idx_or_gen_links_event
    ON openrouter_generation_links(event_id);
CREATE INDEX IF NOT EXISTS idx_or_gen_links_request
    ON openrouter_generation_links(request_id);
CREATE INDEX IF NOT EXISTS idx_or_gen_links_status
    ON openrouter_generation_links(lookup_status);

CREATE TABLE IF NOT EXISTS openrouter_activity_aggregates (
    id TEXT PRIMARY KEY,
    idempotency_key TEXT NOT NULL UNIQUE,
    activity_date TEXT NOT NULL,
    model TEXT NOT NULL,
    model_permaslug TEXT,
    endpoint_id TEXT,
    provider_name TEXT,
    workspace_id TEXT,
    requests INTEGER,
    prompt_tokens INTEGER,
    completion_tokens INTEGER,
    reasoning_tokens INTEGER,
    cached_tokens INTEGER,
    usage_nanos INTEGER,
    byok_usage_inference_nanos INTEGER,
    currency TEXT,
    is_aggregate INTEGER NOT NULL DEFAULT 1 CHECK (is_aggregate = 1),
    source TEXT NOT NULL DEFAULT 'openrouter_activity',
    imported_at TEXT NOT NULL,
    raw_source_json TEXT
);
CREATE INDEX IF NOT EXISTS idx_or_activity_date
    ON openrouter_activity_aggregates(activity_date);

CREATE TABLE IF NOT EXISTS openrouter_credits_snapshots (
    id TEXT PRIMARY KEY,
    idempotency_key TEXT NOT NULL UNIQUE,
    observed_at TEXT NOT NULL,
    total_credits_nanos INTEGER,
    total_usage_nanos INTEGER,
    grant_credits_nanos INTEGER,
    grant_usage_nanos INTEGER,
    remaining_credit_nanos INTEGER,
    currency TEXT,
    raw_source_json TEXT
);
CREATE INDEX IF NOT EXISTS idx_or_credits_observed
    ON openrouter_credits_snapshots(observed_at);

CREATE TABLE IF NOT EXISTS openrouter_credit_purchases (
    id TEXT PRIMARY KEY,
    idempotency_key TEXT NOT NULL UNIQUE,
    external_id TEXT,
    purchased_at TEXT NOT NULL,
    credit_amount_nanos INTEGER NOT NULL,
    platform_fee_nanos INTEGER,
    total_charged_nanos INTEGER,
    currency TEXT NOT NULL DEFAULT 'USD',
    source TEXT NOT NULL DEFAULT 'manual',
    notes TEXT,
    raw_source_json TEXT,
    recorded_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_or_purchases_purchased_at
    ON openrouter_credit_purchases(purchased_at);

CREATE TABLE IF NOT EXISTS openrouter_key_snapshots (
    id TEXT PRIMARY KEY,
    idempotency_key TEXT NOT NULL UNIQUE,
    key_hash TEXT,
    observed_at TEXT NOT NULL,
    usage_nanos INTEGER,
    byok_usage_nanos INTEGER,
    usage_daily_nanos INTEGER,
    usage_weekly_nanos INTEGER,
    usage_monthly_nanos INTEGER,
    byok_usage_daily_nanos INTEGER,
    byok_usage_weekly_nanos INTEGER,
    byok_usage_monthly_nanos INTEGER,
    limit_nanos INTEGER,
    limit_remaining_nanos INTEGER,
    is_free_tier INTEGER,
    currency TEXT,
    raw_source_json TEXT
);
CREATE INDEX IF NOT EXISTS idx_or_key_snapshots_observed
    ON openrouter_key_snapshots(observed_at);
"#;

/// Run numbered, transactional, idempotent migrations on a connection.
///
/// Creates `schema_migrations` and applies any migration version not already
/// recorded. Safe on empty DBs and on old 4-table operational DBs (baseline
/// uses `CREATE TABLE IF NOT EXISTS`).
pub(crate) fn run_migrations(conn: &mut Connection) -> StoreResult<()> {
    configure_connection(conn)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
            version INTEGER PRIMARY KEY,
            applied_at TEXT NOT NULL
        );",
    )?;
    let mut applied: BTreeSet<i64> = BTreeSet::new();
    {
        let mut stmt = conn.prepare("SELECT version FROM schema_migrations")?;
        let rows = stmt.query_map([], |row| row.get::<_, i64>(0))?;
        for r in rows {
            applied.insert(r?);
        }
    }
    for (version, sql) in MIGRATIONS {
        if applied.contains(version) {
            continue;
        }
        // Each migration DDL batch + its `schema_migrations` row commit in a
        // single transaction; a crash mid-migration rolls back both.
        let tx = conn.transaction()?;
        tx.execute_batch(sql)?;
        tx.execute(
            "INSERT INTO schema_migrations (version, applied_at) VALUES (?1, ?2)",
            params![*version, now_rfc3339_utc()],
        )?;
        tx.commit()?;
    }
    Ok(())
}

/// Apply connection-level hardening pragmas.
///
/// Persistent databases use WAL journaling plus a 5 s busy timeout so a
/// concurrent reader/writer does not fail immediately; in-memory databases
/// silently report `memory` for `journal_mode` and ignore WAL. Foreign-key
/// enforcement is on (current schema has no FK constraints, so this is
/// forward-looking and does not change existing data behaviour).
fn configure_connection(conn: &Connection) -> StoreResult<()> {
    conn.busy_timeout(std::time::Duration::from_millis(5000))?;
    conn.pragma_update(None, "foreign_keys", "ON")?;
    let _: String = conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Store
// ---------------------------------------------------------------------------

/// SQLite-backed [`UsageStore`].
pub struct SqliteUsageStore {
    conn: Mutex<Connection>,
}

impl std::fmt::Debug for SqliteUsageStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteUsageStore").finish()
    }
}

impl SqliteUsageStore {
    /// Open an in-memory database, run migrations.
    pub fn memory() -> StoreResult<Self> {
        let mut conn = Connection::open_in_memory()?;
        run_migrations(&mut conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Open a persistent database at `path` (creating parent dirs), restrict
    /// permissions to owner-only `0o600` on Unix, and run migrations.
    pub fn open(path: impl Into<PathBuf> + AsRef<Path>) -> StoreResult<Self> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| {
                    StoreError::Internal(format!("could not create db directory: {e}"))
                })?;
            }
        }
        let mut conn = Connection::open(&path)?;
        restrict_db_permissions(&path);
        run_migrations(&mut conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Run extra SQL against the connection (test/diagnostic helper).
    pub fn execute_batch_for_test(&self, sql: &str) -> StoreResult<()> {
        let guard = self.conn()?;
        guard.execute_batch(sql)?;
        Ok(())
    }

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

#[cfg(unix)]
fn restrict_db_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = std::fs::metadata(path) {
        let mut perms = meta.permissions();
        perms.set_mode(0o600);
        let _ = std::fs::set_permissions(path, perms);
    }
}

#[cfg(not(unix))]
fn restrict_db_permissions(_path: &Path) {}

fn to_usage_err(err: StoreError) -> UsageStoreError {
    match err {
        StoreError::Internal(m) | StoreError::Sqlite(m) => UsageStoreError::Internal(m),
        StoreError::Invalid(m) => UsageStoreError::Invalid(m),
    }
}

fn map_usage_err(err: UsageError) -> StoreError {
    match err {
        UsageError::Validation(m) | UsageError::Parse(m) => StoreError::Invalid(m),
        other => StoreError::Internal(other.to_string()),
    }
}

fn from_sql<T>(res: StoreResult<T>) -> UsageStoreResult<T> {
    res.map_err(to_usage_err)
}

// ---------------------------------------------------------------------------
// Row helpers
// ---------------------------------------------------------------------------

const EVENT_COLUMNS: &str = "id, idempotency_key, occurred_at, ingested_at, source, adapter_id, adapter_version, adapter_schema_version, provider_id, provider_endpoint, model_id, model_version, agent_id, agent_version, agent_role, project_id, cwd, session_id, parent_session_id, agent_instance_id, task_id, agent_vendor, agent_application, model_provider, inference_endpoint, model_identifier, billing_provider, input_tokens, output_tokens, reasoning_tokens, cache_read_tokens, cache_write_tokens, request_count, duration_ms, ttft_ms, tokens_per_second, actual_cost_nanos, estimated_cost_nanos, currency, billing_source, cost_provenance, cost_confidence, allowance_consumption_json, usage_metadata_json, raw_source_json, completeness";

fn opt_text(v: &Option<String>) -> SqlValue {
    match v {
        Some(s) => SqlValue::Text(s.clone()),
        None => SqlValue::Null,
    }
}

fn opt_u64(v: Option<u64>) -> SqlValue {
    match v {
        Some(n) => SqlValue::Integer(n as i64),
        None => SqlValue::Null,
    }
}

fn opt_i64(v: Option<i64>) -> SqlValue {
    match v {
        Some(n) => SqlValue::Integer(n),
        None => SqlValue::Null,
    }
}

fn opt_json(v: &Option<serde_json::Value>) -> SqlValue {
    match v {
        Some(val) => SqlValue::Text(serde_json::to_string(val).unwrap_or_else(|_| "null".into())),
        None => SqlValue::Null,
    }
}

fn event_values(ev: &UsageEvent) -> Vec<SqlValue> {
    vec![
        SqlValue::Text(ev.id.clone()),
        SqlValue::Text(ev.idempotency_key.clone().unwrap_or_default()),
        SqlValue::Text(ev.occurred_at.clone()),
        SqlValue::Text(ev.ingested_at.clone()),
        SqlValue::Text(ev.source.clone()),
        SqlValue::Text(ev.adapter_id.clone()),
        opt_text(&ev.adapter_version),
        opt_text(&ev.adapter_schema_version),
        opt_text(&ev.provider_id),
        opt_text(&ev.provider_endpoint),
        opt_text(&ev.model_id),
        opt_text(&ev.model_version),
        opt_text(&ev.agent_id),
        opt_text(&ev.agent_version),
        opt_text(&ev.agent_role),
        opt_text(&ev.project_id),
        opt_text(&ev.cwd),
        opt_text(&ev.session_id),
        opt_text(&ev.parent_session_id),
        opt_text(&ev.agent_instance_id),
        opt_text(&ev.task_id),
        opt_text(&ev.agent_vendor),
        opt_text(&ev.agent_application),
        opt_text(&ev.model_provider),
        opt_text(&ev.inference_endpoint),
        opt_text(&ev.model_identifier),
        opt_text(&ev.billing_provider),
        opt_u64(ev.input_tokens),
        opt_u64(ev.output_tokens),
        opt_u64(ev.reasoning_tokens),
        opt_u64(ev.cache_read_tokens),
        opt_u64(ev.cache_write_tokens),
        SqlValue::Integer(i64::from(ev.request_count)),
        opt_u64(ev.duration_ms),
        opt_u64(ev.ttft_ms),
        match ev.tokens_per_second {
            Some(v) => SqlValue::Real(v),
            None => SqlValue::Null,
        },
        opt_i64(ev.actual_cost_nanos),
        opt_i64(ev.estimated_cost_nanos),
        opt_text(&ev.currency),
        SqlValue::Text(ev.billing_source.as_str().to_string()),
        SqlValue::Text(ev.cost_provenance.as_str().to_string()),
        SqlValue::Text(ev.cost_confidence.as_str().to_string()),
        opt_json(&ev.allowance_consumption),
        opt_json(&ev.usage_metadata_json),
        opt_json(&ev.raw_source_json),
        SqlValue::Text(ev.completeness.as_str().to_string()),
    ]
}

fn json_from_opt_text(text: Option<String>) -> Option<serde_json::Value> {
    text.and_then(|s| serde_json::from_str(&s).ok())
}

fn row_to_event(row: &rusqlite::Row<'_>) -> rusqlite::Result<UsageEvent> {
    let opt_u64_col = |idx: usize| -> rusqlite::Result<Option<u64>> {
        Ok(row.get::<_, Option<i64>>(idx)?.map(|v| v.max(0) as u64))
    };
    let billing_text: String = row.get(39)?;
    let prov_text: String = row.get(40)?;
    let conf_text: String = row.get(41)?;
    let completeness_text: String = row.get(45)?;
    Ok(UsageEvent {
        id: row.get(0)?,
        idempotency_key: row.get(1)?,
        occurred_at: row.get(2)?,
        ingested_at: row.get(3)?,
        source: row.get(4)?,
        adapter_id: row.get(5)?,
        adapter_version: row.get(6)?,
        adapter_schema_version: row.get(7)?,
        provider_id: row.get(8)?,
        provider_endpoint: row.get(9)?,
        model_id: row.get(10)?,
        model_version: row.get(11)?,
        agent_id: row.get(12)?,
        agent_version: row.get(13)?,
        agent_role: row.get(14)?,
        project_id: row.get(15)?,
        cwd: row.get(16)?,
        session_id: row.get(17)?,
        parent_session_id: row.get(18)?,
        agent_instance_id: row.get(19)?,
        task_id: row.get(20)?,
        agent_vendor: row.get(21)?,
        agent_application: row.get(22)?,
        model_provider: row.get(23)?,
        inference_endpoint: row.get(24)?,
        model_identifier: row.get(25)?,
        billing_provider: row.get(26)?,
        input_tokens: opt_u64_col(27)?,
        output_tokens: opt_u64_col(28)?,
        reasoning_tokens: opt_u64_col(29)?,
        cache_read_tokens: opt_u64_col(30)?,
        cache_write_tokens: opt_u64_col(31)?,
        request_count: row.get::<_, i64>(32)?.max(1) as u32,
        duration_ms: opt_u64_col(33)?,
        ttft_ms: opt_u64_col(34)?,
        tokens_per_second: row.get(35)?,
        actual_cost_nanos: row.get(36)?,
        estimated_cost_nanos: row.get(37)?,
        currency: row.get(38)?,
        billing_source: BillingSource::parse_str(&billing_text).unwrap_or_default(),
        cost_provenance: CostProvenance::parse_str(&prov_text).unwrap_or_default(),
        cost_confidence: CostConfidence::parse_str(&conf_text).unwrap_or_default(),
        allowance_consumption: json_from_opt_text(row.get(42)?),
        usage_metadata_json: json_from_opt_text(row.get(43)?),
        raw_source_json: json_from_opt_text(row.get(44)?),
        completeness: Completeness::parse_str(&completeness_text).unwrap_or_default(),
    })
}

// ---------------------------------------------------------------------------
// UsageStore implementation
// ---------------------------------------------------------------------------

impl UsageStore for SqliteUsageStore {
    fn ingest(&self, events: Vec<IntegrationEvent>) -> UsageStoreResult<IngestReport> {
        from_sql(self.ingest_inner(events))
    }

    fn query_events(&self, q: &UsageQuery) -> UsageStoreResult<Vec<UsageEvent>> {
        from_sql(self.query_events_inner(q))
    }

    fn insert_allowance_snapshots(&self, snaps: Vec<AllowanceSnapshot>) -> UsageStoreResult<usize> {
        from_sql(self.insert_snapshots_inner(snaps))
    }

    fn list_allowance_snapshots(
        &self,
        provider_id: Option<&str>,
        window: Option<AllowanceWindow>,
        limit: usize,
    ) -> UsageStoreResult<Vec<AllowanceSnapshot>> {
        from_sql(self.list_snapshots_inner(provider_id, window, limit, false))
    }

    fn latest_allowance_snapshots(
        &self,
        provider_id: &str,
    ) -> UsageStoreResult<Vec<AllowanceSnapshot>> {
        from_sql(self.latest_snapshots_inner(provider_id))
    }

    fn insert_fixed_charge(&self, charge: FixedCharge) -> UsageStoreResult<bool> {
        from_sql(self.insert_fixed_inner(charge))
    }

    fn list_fixed_charges(
        &self,
        provider_id: Option<&str>,
        limit: usize,
    ) -> UsageStoreResult<Vec<FixedCharge>> {
        from_sql(self.list_fixed_inner(provider_id, limit))
    }

    fn record_outcome(&self, outcome: OutcomeRecord) -> UsageStoreResult<bool> {
        from_sql(self.record_outcome_inner(outcome))
    }

    fn list_outcomes(&self, limit: usize) -> UsageStoreResult<Vec<OutcomeRecord>> {
        from_sql(self.list_outcomes_inner(limit))
    }

    fn list_adapter_events(&self, limit: usize) -> UsageStoreResult<Vec<AdapterEventRecord>> {
        from_sql(self.list_adapter_events_inner(limit))
    }

    fn upsert_compatibility(&self, rec: CompatibilityRecord) -> UsageStoreResult<()> {
        from_sql(self.upsert_compatibility_inner(rec))
    }

    fn list_compatibility(&self) -> UsageStoreResult<Vec<CompatibilityRecord>> {
        from_sql(self.list_compatibility_inner())
    }

    fn get_compatibility(&self, agent_id: &str) -> UsageStoreResult<Option<CompatibilityRecord>> {
        from_sql(self.get_compatibility_inner(agent_id))
    }

    fn upsert_adapter_health(&self, health: AdapterHealth) -> UsageStoreResult<()> {
        from_sql(self.upsert_health_inner(health))
    }

    fn list_adapter_health(&self) -> UsageStoreResult<Vec<AdapterHealth>> {
        from_sql(self.list_health_inner())
    }

    fn get_adapter_health(&self, adapter_id: &str) -> UsageStoreResult<Option<AdapterHealth>> {
        from_sql(self.get_health_inner(adapter_id))
    }

    fn prune(&self, policy: &RetentionPolicy) -> UsageStoreResult<PruneReport> {
        from_sql(self.prune_inner(policy))
    }
}

impl SqliteUsageStore {
    fn ingest_inner(&self, events: Vec<IntegrationEvent>) -> StoreResult<IngestReport> {
        validate_batch_len(events.len()).map_err(map_usage_err)?;
        // Prepare/validate the whole batch before touching the DB so malformed
        // input leaves no partial writes.
        let mut prepared = Vec::with_capacity(events.len());
        for event in events {
            prepared.push(prepare_integration_event(event).map_err(map_usage_err)?);
        }
        let mut guard = self.conn()?;
        let tx = guard.transaction()?;
        let mut report = IngestReport::default();
        let insert_sql = format!(
            "INSERT INTO usage_events ({EVENT_COLUMNS}) VALUES ({})",
            (1..=46)
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        for item in prepared {
            match item {
                PreparedItem::Usage { key, event } => {
                    let existing: Option<String> = match tx.query_row(
                        "SELECT cost_provenance FROM usage_events WHERE idempotency_key = ?1",
                        params![key],
                        |row| row.get(0),
                    ) {
                        Ok(v) => Some(v),
                        Err(rusqlite::Error::QueryReturnedNoRows) => None,
                        Err(e) => return Err(e.into()),
                    };
                    match existing {
                        None => {
                            let values = event_values(&event);
                            tx.execute(&insert_sql, params_from_iter(values.iter()))?;
                            report.inserted += 1;
                        }
                        Some(existing_prov_text) => {
                            let existing_rank = CostProvenance::parse_str(&existing_prov_text)
                                .unwrap_or_default()
                                .rank();
                            if event.cost_provenance.rank() > existing_rank {
                                tx.execute(
                                    "UPDATE usage_events SET
                                        actual_cost_nanos = COALESCE(?1, actual_cost_nanos),
                                        estimated_cost_nanos = COALESCE(?2, estimated_cost_nanos),
                                        currency = COALESCE(?3, currency),
                                        billing_source = CASE WHEN ?4 <> 'unknown' THEN ?4 ELSE billing_source END,
                                        cost_provenance = ?5,
                                        cost_confidence = CASE WHEN ?6 <> 'unknown' THEN ?6 ELSE cost_confidence END,
                                        allowance_consumption_json = COALESCE(?7, allowance_consumption_json)
                                     WHERE idempotency_key = ?8",
                                    params![
                                        event.actual_cost_nanos,
                                        event.estimated_cost_nanos,
                                        event.currency,
                                        event.billing_source.as_str(),
                                        event.cost_provenance.as_str(),
                                        event.cost_confidence.as_str(),
                                        opt_json(&event.allowance_consumption),
                                        key,
                                    ],
                                )?;
                                report.updated += 1;
                            } else {
                                report.duplicates += 1;
                            }
                        }
                    }
                }
                PreparedItem::AdapterEvent { key, record } => {
                    let changed = tx.execute(
                        "INSERT OR IGNORE INTO usage_adapter_events
                            (id, idempotency_key, adapter_id, adapter_schema_version, event_kind,
                             occurred_at, agent_application, session_id, parent_session_id,
                             agent_instance_id, agent_role, task_id, project_id, payload_json,
                             raw_source_json)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
                        params![
                            record.id,
                            key,
                            record.adapter_id,
                            record.adapter_schema_version,
                            record.event_kind,
                            record.occurred_at,
                            record.agent_application,
                            record.session_id,
                            record.parent_session_id,
                            record.agent_instance_id,
                            record.agent_role,
                            record.task_id,
                            record.project_id,
                            opt_json(&record.payload_json),
                            opt_json(&record.raw_source_json),
                        ],
                    )?;
                    if changed > 0 {
                        report.inserted += 1;
                    } else {
                        report.duplicates += 1;
                    }
                }
            }
        }
        tx.commit()?;
        Ok(report)
    }

    fn query_events_inner(&self, q: &UsageQuery) -> StoreResult<Vec<UsageEvent>> {
        let mut sql = format!("SELECT {EVENT_COLUMNS} FROM usage_events WHERE 1=1");
        let mut args: Vec<SqlValue> = Vec::new();
        if let Some(day) = &q.day {
            sql.push_str(" AND substr(occurred_at, 1, 10) = ?");
            args.push(SqlValue::Text(day.clone()));
        }
        if let Some(from) = &q.from {
            sql.push_str(" AND occurred_at >= ?");
            args.push(SqlValue::Text(from.clone()));
        }
        if let Some(to) = &q.to {
            sql.push_str(" AND occurred_at <= ?");
            args.push(SqlValue::Text(to.clone()));
        }
        for (col, val) in [
            ("provider_id", &q.provider_id),
            ("model_id", &q.model_id),
            ("agent_id", &q.agent_id),
            ("project_id", &q.project_id),
            ("session_id", &q.session_id),
            ("parent_session_id", &q.parent_session_id),
            ("task_id", &q.task_id),
            ("source", &q.source),
            ("billing_source", &q.billing_source),
        ] {
            if let Some(val) = val {
                sql.push_str(&format!(" AND {col} = ?"));
                args.push(SqlValue::Text(val.clone()));
            }
        }
        sql.push_str(" ORDER BY occurred_at ASC, id ASC LIMIT ? OFFSET ?");
        let limit = if q.limit == 0 {
            100
        } else {
            q.limit.min(10_000)
        } as i64;
        args.push(SqlValue::Integer(limit));
        args.push(SqlValue::Integer(q.offset as i64));
        self.run(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(args.iter()), row_to_event)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
    }

    fn insert_snapshots_inner(&self, snaps: Vec<AllowanceSnapshot>) -> StoreResult<usize> {
        let mut prepared = Vec::with_capacity(snaps.len());
        for snap in snaps {
            prepared.push(prepare_allowance_snapshot(snap).map_err(map_usage_err)?);
        }
        let mut guard = self.conn()?;
        let tx = guard.transaction()?;
        let mut inserted = 0usize;
        for (_key, snap) in prepared {
            let changed = tx.execute(
                "INSERT OR IGNORE INTO usage_allowance_snapshots
                    (id, idempotency_key, provider_id, window, percent_consumed, resets_at,
                     status, rate_limit_status, observed_at, adapter_id, raw_source_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    snap.id,
                    snap.idempotency_key,
                    snap.provider_id,
                    snap.window.as_str(),
                    snap.percent_consumed,
                    snap.resets_at,
                    snap.status,
                    snap.rate_limit_status,
                    snap.observed_at,
                    snap.adapter_id,
                    opt_json(&snap.raw_source_json),
                ],
            )?;
            inserted += changed;
        }
        tx.commit()?;
        Ok(inserted)
    }

    fn list_snapshots_inner(
        &self,
        provider_id: Option<&str>,
        window: Option<AllowanceWindow>,
        limit: usize,
        _ascending: bool,
    ) -> StoreResult<Vec<AllowanceSnapshot>> {
        let mut sql = String::from(
            "SELECT id, idempotency_key, provider_id, window, percent_consumed, resets_at,
                    status, rate_limit_status, observed_at, adapter_id, raw_source_json
               FROM usage_allowance_snapshots WHERE 1=1",
        );
        let mut args: Vec<SqlValue> = Vec::new();
        if let Some(provider) = provider_id {
            sql.push_str(" AND provider_id = ?");
            args.push(SqlValue::Text(provider.to_string()));
        }
        if let Some(win) = window {
            sql.push_str(" AND window = ?");
            args.push(SqlValue::Text(win.as_str().to_string()));
        }
        sql.push_str(" ORDER BY observed_at DESC, id DESC LIMIT ?");
        let limit = normalize_limit(limit);
        args.push(SqlValue::Integer(limit as i64));
        self.run(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(args.iter()), |row| {
                let window_text: String = row.get(3)?;
                Ok(AllowanceSnapshot {
                    id: row.get(0)?,
                    idempotency_key: row.get(1)?,
                    provider_id: row.get(2)?,
                    window: AllowanceWindow::parse_str(&window_text)
                        .unwrap_or(AllowanceWindow::Rolling5h),
                    percent_consumed: row.get(4)?,
                    resets_at: row.get(5)?,
                    status: row.get(6)?,
                    rate_limit_status: row.get(7)?,
                    observed_at: row.get(8)?,
                    adapter_id: row.get(9)?,
                    raw_source_json: json_from_opt_text(row.get(10)?),
                })
            })?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
    }

    fn latest_snapshots_inner(&self, provider_id: &str) -> StoreResult<Vec<AllowanceSnapshot>> {
        let all = self.list_snapshots_inner(Some(provider_id), None, 1000, false)?;
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for snap in all {
            if seen.insert(snap.window) {
                out.push(snap);
            }
        }
        Ok(out)
    }

    fn insert_fixed_inner(&self, charge: FixedCharge) -> StoreResult<bool> {
        let (_key, charge) = prepare_fixed_charge(charge).map_err(map_usage_err)?;
        self.run(|conn| {
            let changed = conn.execute(
                "INSERT OR IGNORE INTO usage_fixed_charges
                    (id, idempotency_key, provider_id, period_start, period_end, amount_nanos,
                     currency, charge_kind, source, recorded_at, notes, raw_source_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    charge.id,
                    charge.idempotency_key,
                    charge.provider_id,
                    charge.period_start,
                    charge.period_end,
                    charge.amount_nanos,
                    charge.currency,
                    charge.charge_kind.as_str(),
                    charge.source,
                    charge.recorded_at,
                    charge.notes,
                    opt_json(&charge.raw_source_json),
                ],
            )?;
            Ok(changed > 0)
        })
    }

    fn list_fixed_inner(
        &self,
        provider_id: Option<&str>,
        limit: usize,
    ) -> StoreResult<Vec<FixedCharge>> {
        let mut sql = String::from(
            "SELECT id, idempotency_key, provider_id, period_start, period_end, amount_nanos,
                    currency, charge_kind, source, recorded_at, notes, raw_source_json
               FROM usage_fixed_charges WHERE 1=1",
        );
        let mut args: Vec<SqlValue> = Vec::new();
        if let Some(provider) = provider_id {
            sql.push_str(" AND provider_id = ?");
            args.push(SqlValue::Text(provider.to_string()));
        }
        sql.push_str(" ORDER BY recorded_at DESC, id DESC LIMIT ?");
        args.push(SqlValue::Integer(normalize_limit(limit) as i64));
        self.run(|conn| {
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(args.iter()), |row| {
                let kind_text: String = row.get(7)?;
                Ok(FixedCharge {
                    id: row.get(0)?,
                    idempotency_key: row.get(1)?,
                    provider_id: row.get(2)?,
                    period_start: row.get(3)?,
                    period_end: row.get(4)?,
                    amount_nanos: row.get(5)?,
                    currency: row.get(6)?,
                    charge_kind: ChargeKind::parse_str(&kind_text)
                        .unwrap_or(ChargeKind::SubscriptionFixed),
                    source: row.get(8)?,
                    recorded_at: row.get(9)?,
                    notes: row.get(10)?,
                    raw_source_json: json_from_opt_text(row.get(11)?),
                })
            })?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
    }

    fn record_outcome_inner(&self, outcome: OutcomeRecord) -> StoreResult<bool> {
        let (_key, outcome) = prepare_outcome_record(outcome).map_err(map_usage_err)?;
        self.run(|conn| {
            let changed = conn.execute(
                "INSERT OR IGNORE INTO usage_outcomes
                    (id, idempotency_key, task_id, session_id, project_id, outcome_kind,
                     observed_at, source, evidence_ref, is_inferred, confidence, metadata_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    outcome.id,
                    outcome.idempotency_key,
                    outcome.task_id,
                    outcome.session_id,
                    outcome.project_id,
                    outcome.outcome_kind.as_str(),
                    outcome.observed_at,
                    outcome.source,
                    outcome.evidence_ref,
                    outcome.is_inferred as i64,
                    outcome.confidence.map(|c| c.as_str().to_string()),
                    opt_json(&outcome.metadata_json),
                ],
            )?;
            Ok(changed > 0)
        })
    }

    fn list_outcomes_inner(&self, limit: usize) -> StoreResult<Vec<OutcomeRecord>> {
        self.run(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, idempotency_key, task_id, session_id, project_id, outcome_kind,
                        observed_at, source, evidence_ref, is_inferred, confidence, metadata_json
                   FROM usage_outcomes ORDER BY observed_at DESC, id DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![normalize_limit(limit) as i64], |row| {
                let kind_text: String = row.get(5)?;
                let conf_text: Option<String> = row.get(10)?;
                Ok(OutcomeRecord {
                    id: row.get(0)?,
                    idempotency_key: row.get(1)?,
                    task_id: row.get(2)?,
                    session_id: row.get(3)?,
                    project_id: row.get(4)?,
                    outcome_kind: OutcomeKind::parse_str(&kind_text)
                        .unwrap_or(OutcomeKind::TaskCompleted),
                    observed_at: row.get(6)?,
                    source: row.get(7)?,
                    evidence_ref: row.get(8)?,
                    is_inferred: row.get::<_, i64>(9)? != 0,
                    confidence: conf_text.and_then(|c| CostConfidence::parse_str(&c)),
                    metadata_json: json_from_opt_text(row.get(11)?),
                })
            })?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
    }

    fn list_adapter_events_inner(&self, limit: usize) -> StoreResult<Vec<AdapterEventRecord>> {
        self.run(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, idempotency_key, adapter_id, adapter_schema_version, event_kind,
                        occurred_at, agent_application, session_id, parent_session_id,
                        agent_instance_id, agent_role, task_id, project_id, payload_json,
                        raw_source_json
                   FROM usage_adapter_events ORDER BY occurred_at DESC, id DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map(params![normalize_limit(limit) as i64], |row| {
                Ok(AdapterEventRecord {
                    id: row.get(0)?,
                    idempotency_key: row.get(1)?,
                    adapter_id: row.get(2)?,
                    adapter_schema_version: row.get(3)?,
                    event_kind: row.get(4)?,
                    occurred_at: row.get(5)?,
                    agent_application: row.get(6)?,
                    session_id: row.get(7)?,
                    parent_session_id: row.get(8)?,
                    agent_instance_id: row.get(9)?,
                    agent_role: row.get(10)?,
                    task_id: row.get(11)?,
                    project_id: row.get(12)?,
                    payload_json: json_from_opt_text(row.get(13)?),
                    raw_source_json: json_from_opt_text(row.get(14)?),
                })
            })?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
    }

    fn upsert_compatibility_inner(&self, rec: CompatibilityRecord) -> StoreResult<()> {
        rec.validate().map_err(StoreError::Invalid)?;
        let mut rec = rec;
        if rec.updated_at.trim().is_empty() {
            rec.updated_at = now_rfc3339_utc();
        }
        let methods_json = serde_json::to_string(
            &rec.integration_methods
                .iter()
                .map(|m| m.as_str())
                .collect::<Vec<_>>(),
        )
        .map_err(|e| StoreError::Invalid(e.to_string()))?;
        let os_json = serde_json::to_string(&rec.operating_systems)
            .map_err(|e| StoreError::Invalid(e.to_string()))?;
        let versions_json = serde_json::to_string(&rec.supported_versions)
            .map_err(|e| StoreError::Invalid(e.to_string()))?;
        let fields_json = serde_json::to_string(&rec.telemetry_fields)
            .map_err(|e| StoreError::Invalid(e.to_string()))?;
        let docs_json = serde_json::to_string(&rec.docs_links)
            .map_err(|e| StoreError::Invalid(e.to_string()))?;
        self.run(|conn| {
            conn.execute(
                "INSERT INTO adapter_compatibility
                    (agent_id, vendor, integration_method, operating_systems_json,
                     supported_versions_json, telemetry_fields_json, subagent_support,
                     provider_flexibility, local_model_support, integration_status,
                     last_verified, docs_links_json, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                 ON CONFLICT(agent_id) DO UPDATE SET
                    vendor = excluded.vendor,
                    integration_method = excluded.integration_method,
                    operating_systems_json = excluded.operating_systems_json,
                    supported_versions_json = excluded.supported_versions_json,
                    telemetry_fields_json = excluded.telemetry_fields_json,
                    subagent_support = excluded.subagent_support,
                    provider_flexibility = excluded.provider_flexibility,
                    local_model_support = excluded.local_model_support,
                    integration_status = excluded.integration_status,
                    last_verified = excluded.last_verified,
                    docs_links_json = excluded.docs_links_json,
                    updated_at = excluded.updated_at",
                params![
                    rec.agent_id,
                    rec.vendor,
                    methods_json,
                    os_json,
                    versions_json,
                    fields_json,
                    rec.subagent_support.map(|s| s.as_str().to_string()),
                    rec.provider_flexibility,
                    rec.local_model_support,
                    rec.integration_status.as_str(),
                    rec.last_verified,
                    docs_json,
                    rec.updated_at,
                ],
            )?;
            Ok(())
        })
    }

    fn list_compatibility_inner(&self) -> StoreResult<Vec<CompatibilityRecord>> {
        self.run(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {} FROM adapter_compatibility ORDER BY agent_id ASC",
                COMPAT_COLUMNS
            ))?;
            let rows = stmt.query_map([], row_to_compat)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
    }

    fn get_compatibility_inner(&self, agent_id: &str) -> StoreResult<Option<CompatibilityRecord>> {
        self.run(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {} FROM adapter_compatibility WHERE agent_id = ?1",
                COMPAT_COLUMNS
            ))?;
            let mut rows = stmt.query_map(params![agent_id], row_to_compat)?;
            match rows.next() {
                Some(r) => Ok(Some(r?)),
                None => Ok(None),
            }
        })
    }

    fn upsert_health_inner(&self, health: AdapterHealth) -> StoreResult<()> {
        self.run(|conn| {
            conn.execute(
                "INSERT INTO usage_adapter_health
                    (adapter_id, last_run, ok_count, error_count, schema_version,
                     auth_status, status, offline_queue_depth, last_error, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(adapter_id) DO UPDATE SET
                    last_run = excluded.last_run,
                    ok_count = excluded.ok_count,
                    error_count = excluded.error_count,
                    schema_version = excluded.schema_version,
                    auth_status = excluded.auth_status,
                    status = excluded.status,
                    offline_queue_depth = excluded.offline_queue_depth,
                    last_error = excluded.last_error,
                    updated_at = excluded.updated_at",
                params![
                    health.adapter_id,
                    health.last_run,
                    health.ok_count as i64,
                    health.error_count as i64,
                    health.schema_version,
                    health.auth_status,
                    health.status,
                    health.offline_queue_depth as i64,
                    health.last_error,
                    now_rfc3339_utc(),
                ],
            )?;
            Ok(())
        })
    }

    fn list_health_inner(&self) -> StoreResult<Vec<AdapterHealth>> {
        self.run(|conn| {
            let mut stmt = conn.prepare(
                "SELECT adapter_id, last_run, ok_count, error_count, schema_version,
                        auth_status, status, offline_queue_depth, last_error
                   FROM usage_adapter_health ORDER BY adapter_id ASC",
            )?;
            let rows = stmt.query_map([], row_to_health)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
    }

    fn get_health_inner(&self, adapter_id: &str) -> StoreResult<Option<AdapterHealth>> {
        self.run(|conn| {
            let mut stmt = conn.prepare(
                "SELECT adapter_id, last_run, ok_count, error_count, schema_version,
                        auth_status, status, offline_queue_depth, last_error
                   FROM usage_adapter_health WHERE adapter_id = ?1",
            )?;
            let mut rows = stmt.query_map(params![adapter_id], row_to_health)?;
            match rows.next() {
                Some(r) => Ok(Some(r?)),
                None => Ok(None),
            }
        })
    }

    fn prune_inner(&self, policy: &RetentionPolicy) -> StoreResult<PruneReport> {
        policy.validate().map_err(StoreError::Invalid)?;
        let event_cutoff = policy.event_cutoff();
        let snapshot_cutoff = policy.snapshot_cutoff();
        let adapter_cutoff = policy.adapter_event_cutoff();
        let generation_link_cutoff = policy.openrouter_generation_link_cutoff();
        let activity_cutoff_date = policy.openrouter_activity_cutoff_date();
        let credits_cutoff = policy.openrouter_credits_cutoff();
        let key_snapshot_cutoff = policy.openrouter_key_snapshot_cutoff();
        let mut guard = self.conn()?;
        let tx = guard.transaction()?;
        let mut report = PruneReport::default();
        if let Some(cutoff) = event_cutoff {
            report.events_pruned = tx.execute(
                "DELETE FROM usage_events WHERE occurred_at < ?1",
                params![cutoff],
            )?;
        }
        if let Some(cutoff) = adapter_cutoff {
            report.adapter_events_pruned = tx.execute(
                "DELETE FROM usage_adapter_events WHERE occurred_at < ?1",
                params![cutoff],
            )?;
        }
        if let Some(cutoff) = snapshot_cutoff {
            report.snapshots_pruned = tx.execute(
                "DELETE FROM usage_allowance_snapshots WHERE observed_at < ?1",
                params![cutoff],
            )?;
        }
        // OpenRouter tables (OR-7): connections are never pruned; purchases
        // are financial records retained by default; links/aggregates follow
        // event retention and credits/key snapshots follow snapshot retention.
        if let Some(cutoff) = generation_link_cutoff {
            report.openrouter_generation_links_pruned = tx.execute(
                "DELETE FROM openrouter_generation_links WHERE last_synced_at < ?1",
                params![cutoff],
            )?;
        }
        if let Some(cutoff_date) = activity_cutoff_date {
            report.openrouter_activity_aggregates_pruned = tx.execute(
                "DELETE FROM openrouter_activity_aggregates WHERE activity_date < ?1",
                params![cutoff_date],
            )?;
        }
        if let Some(cutoff) = credits_cutoff {
            report.openrouter_credits_snapshots_pruned = tx.execute(
                "DELETE FROM openrouter_credits_snapshots WHERE observed_at < ?1",
                params![cutoff],
            )?;
        }
        if let Some(cutoff) = key_snapshot_cutoff {
            report.openrouter_key_snapshots_pruned = tx.execute(
                "DELETE FROM openrouter_key_snapshots WHERE observed_at < ?1",
                params![cutoff],
            )?;
        }
        tx.commit()?;
        Ok(report)
    }
}

// ---------------------------------------------------------------------------
// OpenRouterStore implementation (migration 3)
// ---------------------------------------------------------------------------

const CONNECTION_COLUMNS: &str = "id, provider_id, label, secret_ref, auth_kind, capabilities_json, scopes_json, status, created_at, last_verified_at, rotated_at, revoked_at, last_error";

const GENERATION_LINK_COLUMNS: &str = "generation_id, request_id, parent_generation_id, event_id, event_idempotency_key, provider_id, requested_model, resolved_model, model_variant, upstream_provider, upstream_endpoint_id, is_byok, byok_status, actual_cost_nanos, upstream_inference_cost_nanos, upstream_inference_input_cost_nanos, upstream_inference_output_cost_nanos, upstream_inference_request_cost_nanos, cache_discount_nanos, estimated_upstream_cost_nanos, currency, cost_source, finish_reason, native_finish_reason, status, latency_ms, generation_time_ms, moderation_latency_ms, ttft_ms, tokens_per_second, streamed, cancelled, session_id, external_user, api_key_id, workspace_id, trace_id, app_id, router, service_tier, data_region, service_tier_billed, provider_responses_json, raw_generation_json, first_seen_at, last_synced_at, lookup_status";

const ACTIVITY_COLUMNS: &str = "id, idempotency_key, activity_date, model, model_permaslug, endpoint_id, provider_name, workspace_id, requests, prompt_tokens, completion_tokens, reasoning_tokens, cached_tokens, usage_nanos, byok_usage_inference_nanos, currency, is_aggregate, source, imported_at, raw_source_json";

const CREDITS_COLUMNS: &str = "id, idempotency_key, observed_at, total_credits_nanos, total_usage_nanos, grant_credits_nanos, grant_usage_nanos, remaining_credit_nanos, currency, raw_source_json";

const PURCHASE_COLUMNS: &str = "id, idempotency_key, external_id, purchased_at, credit_amount_nanos, platform_fee_nanos, total_charged_nanos, currency, source, notes, raw_source_json, recorded_at";

const KEY_SNAPSHOT_COLUMNS: &str = "id, idempotency_key, key_hash, observed_at, usage_nanos, byok_usage_nanos, usage_daily_nanos, usage_weekly_nanos, usage_monthly_nanos, byok_usage_daily_nanos, byok_usage_weekly_nanos, byok_usage_monthly_nanos, limit_nanos, limit_remaining_nanos, is_free_tier, currency, raw_source_json";

fn opt_bool(v: Option<bool>) -> SqlValue {
    match v {
        Some(b) => SqlValue::Integer(i64::from(b)),
        None => SqlValue::Null,
    }
}

fn row_opt_bool(row: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<Option<bool>> {
    Ok(row.get::<_, Option<i64>>(idx)?.map(|v| v != 0))
}

fn row_opt_u64(row: &rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<Option<u64>> {
    Ok(row.get::<_, Option<i64>>(idx)?.map(|v| v.max(0) as u64))
}

fn row_opt_json(
    row: &rusqlite::Row<'_>,
    idx: usize,
) -> rusqlite::Result<Option<serde_json::Value>> {
    Ok(json_from_opt_text(row.get::<_, Option<String>>(idx)?))
}

fn row_to_connection(row: &rusqlite::Row<'_>) -> rusqlite::Result<OpenRouterConnection> {
    Ok(OpenRouterConnection {
        id: row.get(0)?,
        provider_id: row.get(1)?,
        label: row.get(2)?,
        secret_ref: row.get(3)?,
        auth_kind: row.get(4)?,
        capabilities_json: row_opt_json(row, 5)?,
        scopes_json: row_opt_json(row, 6)?,
        status: row.get(7)?,
        created_at: row.get(8)?,
        last_verified_at: row.get(9)?,
        rotated_at: row.get(10)?,
        revoked_at: row.get(11)?,
        last_error: row.get(12)?,
    })
}

fn link_values(link: &OpenRouterGenerationLink) -> Vec<SqlValue> {
    vec![
        SqlValue::Text(link.generation_id.clone()),
        opt_text(&link.request_id),
        opt_text(&link.parent_generation_id),
        opt_text(&link.event_id),
        opt_text(&link.event_idempotency_key),
        SqlValue::Text(link.provider_id.clone()),
        opt_text(&link.requested_model),
        opt_text(&link.resolved_model),
        opt_text(&link.model_variant),
        opt_text(&link.upstream_provider),
        opt_text(&link.upstream_endpoint_id),
        opt_bool(link.is_byok),
        opt_text(&link.byok_status),
        opt_i64(link.actual_cost_nanos),
        opt_i64(link.upstream_inference_cost_nanos),
        opt_i64(link.upstream_inference_input_cost_nanos),
        opt_i64(link.upstream_inference_output_cost_nanos),
        opt_i64(link.upstream_inference_request_cost_nanos),
        opt_i64(link.cache_discount_nanos),
        opt_i64(link.estimated_upstream_cost_nanos),
        opt_text(&link.currency),
        SqlValue::Text(link.cost_source.clone()),
        opt_text(&link.finish_reason),
        opt_text(&link.native_finish_reason),
        opt_text(&link.status),
        opt_u64(link.latency_ms),
        opt_u64(link.generation_time_ms),
        opt_u64(link.moderation_latency_ms),
        opt_u64(link.ttft_ms),
        match link.tokens_per_second {
            Some(v) => SqlValue::Real(v),
            None => SqlValue::Null,
        },
        opt_bool(link.streamed),
        opt_bool(link.cancelled),
        opt_text(&link.session_id),
        opt_text(&link.external_user),
        opt_text(&link.api_key_id),
        opt_text(&link.workspace_id),
        opt_text(&link.trace_id),
        opt_text(&link.app_id),
        opt_text(&link.router),
        opt_text(&link.service_tier),
        opt_text(&link.data_region),
        opt_text(&link.service_tier_billed),
        opt_json(&link.provider_responses_json),
        opt_json(&link.raw_generation_json),
        SqlValue::Text(link.first_seen_at.clone()),
        SqlValue::Text(link.last_synced_at.clone()),
        SqlValue::Text(link.lookup_status.clone()),
    ]
}

fn row_to_generation_link(row: &rusqlite::Row<'_>) -> rusqlite::Result<OpenRouterGenerationLink> {
    Ok(OpenRouterGenerationLink {
        generation_id: row.get(0)?,
        request_id: row.get(1)?,
        parent_generation_id: row.get(2)?,
        event_id: row.get(3)?,
        event_idempotency_key: row.get(4)?,
        provider_id: row.get(5)?,
        requested_model: row.get(6)?,
        resolved_model: row.get(7)?,
        model_variant: row.get(8)?,
        upstream_provider: row.get(9)?,
        upstream_endpoint_id: row.get(10)?,
        is_byok: row_opt_bool(row, 11)?,
        byok_status: row.get(12)?,
        actual_cost_nanos: row.get(13)?,
        upstream_inference_cost_nanos: row.get(14)?,
        upstream_inference_input_cost_nanos: row.get(15)?,
        upstream_inference_output_cost_nanos: row.get(16)?,
        upstream_inference_request_cost_nanos: row.get(17)?,
        cache_discount_nanos: row.get(18)?,
        estimated_upstream_cost_nanos: row.get(19)?,
        currency: row.get(20)?,
        cost_source: row.get(21)?,
        finish_reason: row.get(22)?,
        native_finish_reason: row.get(23)?,
        status: row.get(24)?,
        latency_ms: row_opt_u64(row, 25)?,
        generation_time_ms: row_opt_u64(row, 26)?,
        moderation_latency_ms: row_opt_u64(row, 27)?,
        ttft_ms: row_opt_u64(row, 28)?,
        tokens_per_second: row.get(29)?,
        streamed: row_opt_bool(row, 30)?,
        cancelled: row_opt_bool(row, 31)?,
        session_id: row.get(32)?,
        external_user: row.get(33)?,
        api_key_id: row.get(34)?,
        workspace_id: row.get(35)?,
        trace_id: row.get(36)?,
        app_id: row.get(37)?,
        router: row.get(38)?,
        service_tier: row.get(39)?,
        data_region: row.get(40)?,
        service_tier_billed: row.get(41)?,
        provider_responses_json: row_opt_json(row, 42)?,
        raw_generation_json: row_opt_json(row, 43)?,
        first_seen_at: row.get(44)?,
        last_synced_at: row.get(45)?,
        lookup_status: row.get(46)?,
    })
}

fn activity_values(row: &OpenRouterActivityAggregate) -> Vec<SqlValue> {
    vec![
        SqlValue::Text(row.id.clone()),
        SqlValue::Text(row.idempotency_key.clone().unwrap_or_default()),
        SqlValue::Text(row.activity_date.clone()),
        SqlValue::Text(row.model.clone()),
        opt_text(&row.model_permaslug),
        opt_text(&row.endpoint_id),
        opt_text(&row.provider_name),
        opt_text(&row.workspace_id),
        opt_u64(row.requests),
        opt_u64(row.prompt_tokens),
        opt_u64(row.completion_tokens),
        opt_u64(row.reasoning_tokens),
        opt_u64(row.cached_tokens),
        opt_i64(row.usage_nanos),
        opt_i64(row.byok_usage_inference_nanos),
        opt_text(&row.currency),
        SqlValue::Integer(i64::from(row.is_aggregate)),
        SqlValue::Text(row.source.clone()),
        SqlValue::Text(row.imported_at.clone()),
        opt_json(&row.raw_source_json),
    ]
}

fn row_to_activity(row: &rusqlite::Row<'_>) -> rusqlite::Result<OpenRouterActivityAggregate> {
    Ok(OpenRouterActivityAggregate {
        id: row.get(0)?,
        idempotency_key: row.get(1)?,
        activity_date: row.get(2)?,
        model: row.get(3)?,
        model_permaslug: row.get(4)?,
        endpoint_id: row.get(5)?,
        provider_name: row.get(6)?,
        workspace_id: row.get(7)?,
        requests: row_opt_u64(row, 8)?,
        prompt_tokens: row_opt_u64(row, 9)?,
        completion_tokens: row_opt_u64(row, 10)?,
        reasoning_tokens: row_opt_u64(row, 11)?,
        cached_tokens: row_opt_u64(row, 12)?,
        usage_nanos: row.get(13)?,
        byok_usage_inference_nanos: row.get(14)?,
        currency: row.get(15)?,
        is_aggregate: row.get::<_, i64>(16)? != 0,
        source: row.get(17)?,
        imported_at: row.get(18)?,
        raw_source_json: row_opt_json(row, 19)?,
    })
}

fn activity_equivalent(a: &OpenRouterActivityAggregate, b: &OpenRouterActivityAggregate) -> bool {
    let mut a = a.clone();
    let mut b = b.clone();
    a.imported_at.clear();
    b.imported_at.clear();
    a == b
}

fn row_to_credits(row: &rusqlite::Row<'_>) -> rusqlite::Result<OpenRouterCreditsSnapshot> {
    Ok(OpenRouterCreditsSnapshot {
        id: row.get(0)?,
        idempotency_key: row.get(1)?,
        observed_at: row.get(2)?,
        total_credits_nanos: row.get(3)?,
        total_usage_nanos: row.get(4)?,
        grant_credits_nanos: row.get(5)?,
        grant_usage_nanos: row.get(6)?,
        remaining_credit_nanos: row.get(7)?,
        currency: row.get(8)?,
        raw_source_json: row_opt_json(row, 9)?,
    })
}

fn row_to_purchase(row: &rusqlite::Row<'_>) -> rusqlite::Result<OpenRouterCreditPurchase> {
    Ok(OpenRouterCreditPurchase {
        id: row.get(0)?,
        idempotency_key: row.get(1)?,
        external_id: row.get(2)?,
        purchased_at: row.get(3)?,
        credit_amount_nanos: row.get(4)?,
        platform_fee_nanos: row.get(5)?,
        total_charged_nanos: row.get(6)?,
        currency: row.get(7)?,
        source: row.get(8)?,
        notes: row.get(9)?,
        raw_source_json: row_opt_json(row, 10)?,
        recorded_at: row.get(11)?,
    })
}

fn row_to_key_snapshot(row: &rusqlite::Row<'_>) -> rusqlite::Result<OpenRouterKeySnapshot> {
    Ok(OpenRouterKeySnapshot {
        id: row.get(0)?,
        idempotency_key: row.get(1)?,
        key_hash: row.get(2)?,
        observed_at: row.get(3)?,
        usage_nanos: row.get(4)?,
        byok_usage_nanos: row.get(5)?,
        usage_daily_nanos: row.get(6)?,
        usage_weekly_nanos: row.get(7)?,
        usage_monthly_nanos: row.get(8)?,
        byok_usage_daily_nanos: row.get(9)?,
        byok_usage_weekly_nanos: row.get(10)?,
        byok_usage_monthly_nanos: row.get(11)?,
        limit_nanos: row.get(12)?,
        limit_remaining_nanos: row.get(13)?,
        is_free_tier: row_opt_bool(row, 14)?,
        currency: row.get(15)?,
        raw_source_json: row_opt_json(row, 16)?,
    })
}

impl OpenRouterStore for SqliteUsageStore {
    fn upsert_openrouter_connection(&self, conn: OpenRouterConnection) -> UsageStoreResult<bool> {
        let conn = conn.normalize().map_err(UsageStoreError::Invalid)?;
        from_sql(self.run(|c| {
            let changed = c.execute(
                "INSERT INTO openrouter_connections
                    (id, provider_id, label, secret_ref, auth_kind, capabilities_json,
                     scopes_json, status, created_at, last_verified_at, rotated_at,
                     revoked_at, last_error)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                 ON CONFLICT(id) DO UPDATE SET
                    provider_id = excluded.provider_id,
                    label = excluded.label,
                    secret_ref = excluded.secret_ref,
                    auth_kind = excluded.auth_kind,
                    capabilities_json = excluded.capabilities_json,
                    scopes_json = excluded.scopes_json,
                    status = excluded.status,
                    last_verified_at = excluded.last_verified_at,
                    rotated_at = excluded.rotated_at,
                    revoked_at = excluded.revoked_at,
                    last_error = excluded.last_error",
                params![
                    conn.id,
                    conn.provider_id,
                    conn.label,
                    conn.secret_ref,
                    conn.auth_kind,
                    opt_json(&conn.capabilities_json),
                    opt_json(&conn.scopes_json),
                    conn.status,
                    conn.created_at,
                    conn.last_verified_at,
                    conn.rotated_at,
                    conn.revoked_at,
                    conn.last_error,
                ],
            )?;
            Ok(changed > 0)
        }))
    }

    fn get_openrouter_connection(
        &self,
        id: &str,
    ) -> UsageStoreResult<Option<OpenRouterConnection>> {
        from_sql(self.run(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {} FROM openrouter_connections WHERE id = ?1",
                CONNECTION_COLUMNS
            ))?;
            let mut rows = stmt.query_map(params![id], row_to_connection)?;
            match rows.next() {
                Some(r) => Ok(Some(r?)),
                None => Ok(None),
            }
        }))
    }

    fn list_openrouter_connections(&self) -> UsageStoreResult<Vec<OpenRouterConnection>> {
        from_sql(self.run(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {} FROM openrouter_connections ORDER BY created_at ASC, id ASC",
                CONNECTION_COLUMNS
            ))?;
            let rows = stmt.query_map([], row_to_connection)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        }))
    }

    fn upsert_generation_link(&self, link: OpenRouterGenerationLink) -> UsageStoreResult<bool> {
        let link = link.normalize().map_err(UsageStoreError::Invalid)?;
        from_sql(self.run(|c| {
            let sql = format!(
                "INSERT INTO openrouter_generation_links ({GENERATION_LINK_COLUMNS}) VALUES ({}) ON CONFLICT(generation_id) DO UPDATE SET
                    request_id = COALESCE(excluded.request_id, openrouter_generation_links.request_id),
                    parent_generation_id = COALESCE(excluded.parent_generation_id, openrouter_generation_links.parent_generation_id),
                    event_id = COALESCE(excluded.event_id, openrouter_generation_links.event_id),
                    event_idempotency_key = COALESCE(excluded.event_idempotency_key, openrouter_generation_links.event_idempotency_key),
                    provider_id = excluded.provider_id,
                    requested_model = COALESCE(excluded.requested_model, openrouter_generation_links.requested_model),
                    resolved_model = COALESCE(excluded.resolved_model, openrouter_generation_links.resolved_model),
                    model_variant = COALESCE(excluded.model_variant, openrouter_generation_links.model_variant),
                    upstream_provider = COALESCE(excluded.upstream_provider, openrouter_generation_links.upstream_provider),
                    upstream_endpoint_id = COALESCE(excluded.upstream_endpoint_id, openrouter_generation_links.upstream_endpoint_id),
                    is_byok = COALESCE(excluded.is_byok, openrouter_generation_links.is_byok),
                    byok_status = COALESCE(excluded.byok_status, openrouter_generation_links.byok_status),
                    actual_cost_nanos = COALESCE(excluded.actual_cost_nanos, openrouter_generation_links.actual_cost_nanos),
                    upstream_inference_cost_nanos = COALESCE(excluded.upstream_inference_cost_nanos, openrouter_generation_links.upstream_inference_cost_nanos),
                    upstream_inference_input_cost_nanos = COALESCE(excluded.upstream_inference_input_cost_nanos, openrouter_generation_links.upstream_inference_input_cost_nanos),
                    upstream_inference_output_cost_nanos = COALESCE(excluded.upstream_inference_output_cost_nanos, openrouter_generation_links.upstream_inference_output_cost_nanos),
                    upstream_inference_request_cost_nanos = COALESCE(excluded.upstream_inference_request_cost_nanos, openrouter_generation_links.upstream_inference_request_cost_nanos),
                    cache_discount_nanos = COALESCE(excluded.cache_discount_nanos, openrouter_generation_links.cache_discount_nanos),
                    estimated_upstream_cost_nanos = COALESCE(excluded.estimated_upstream_cost_nanos, openrouter_generation_links.estimated_upstream_cost_nanos),
                    currency = COALESCE(excluded.currency, openrouter_generation_links.currency),
                    cost_source = CASE WHEN excluded.cost_source <> 'unknown' THEN excluded.cost_source ELSE openrouter_generation_links.cost_source END,
                    finish_reason = COALESCE(excluded.finish_reason, openrouter_generation_links.finish_reason),
                    native_finish_reason = COALESCE(excluded.native_finish_reason, openrouter_generation_links.native_finish_reason),
                    status = COALESCE(excluded.status, openrouter_generation_links.status),
                    latency_ms = COALESCE(excluded.latency_ms, openrouter_generation_links.latency_ms),
                    generation_time_ms = COALESCE(excluded.generation_time_ms, openrouter_generation_links.generation_time_ms),
                    moderation_latency_ms = COALESCE(excluded.moderation_latency_ms, openrouter_generation_links.moderation_latency_ms),
                    ttft_ms = COALESCE(excluded.ttft_ms, openrouter_generation_links.ttft_ms),
                    tokens_per_second = COALESCE(excluded.tokens_per_second, openrouter_generation_links.tokens_per_second),
                    streamed = COALESCE(excluded.streamed, openrouter_generation_links.streamed),
                    cancelled = COALESCE(excluded.cancelled, openrouter_generation_links.cancelled),
                    session_id = COALESCE(excluded.session_id, openrouter_generation_links.session_id),
                    external_user = COALESCE(excluded.external_user, openrouter_generation_links.external_user),
                    api_key_id = COALESCE(excluded.api_key_id, openrouter_generation_links.api_key_id),
                    workspace_id = COALESCE(excluded.workspace_id, openrouter_generation_links.workspace_id),
                    trace_id = COALESCE(excluded.trace_id, openrouter_generation_links.trace_id),
                    app_id = COALESCE(excluded.app_id, openrouter_generation_links.app_id),
                    router = COALESCE(excluded.router, openrouter_generation_links.router),
                    service_tier = COALESCE(excluded.service_tier, openrouter_generation_links.service_tier),
                    data_region = COALESCE(excluded.data_region, openrouter_generation_links.data_region),
                    service_tier_billed = COALESCE(excluded.service_tier_billed, openrouter_generation_links.service_tier_billed),
                    provider_responses_json = COALESCE(excluded.provider_responses_json, openrouter_generation_links.provider_responses_json),
                    raw_generation_json = COALESCE(excluded.raw_generation_json, openrouter_generation_links.raw_generation_json),
                    last_synced_at = excluded.last_synced_at,
                    lookup_status = excluded.lookup_status",
                (1..=47)
                    .map(|i| format!("?{i}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            let values = link_values(&link);
            let changed = c.execute(&sql, params_from_iter(values.iter()))?;
            Ok(changed > 0)
        }))
    }

    fn get_generation_link(
        &self,
        generation_id: &str,
    ) -> UsageStoreResult<Option<OpenRouterGenerationLink>> {
        from_sql(self.run(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {} FROM openrouter_generation_links WHERE generation_id = ?1",
                GENERATION_LINK_COLUMNS
            ))?;
            let mut rows = stmt.query_map(params![generation_id], row_to_generation_link)?;
            match rows.next() {
                Some(r) => Ok(Some(r?)),
                None => Ok(None),
            }
        }))
    }

    fn list_generation_links(
        &self,
        lookup_status: Option<&str>,
        limit: usize,
    ) -> UsageStoreResult<Vec<OpenRouterGenerationLink>> {
        from_sql(self.run(|c| {
            let mut sql = format!(
                "SELECT {} FROM openrouter_generation_links WHERE 1=1",
                GENERATION_LINK_COLUMNS
            );
            let mut args: Vec<SqlValue> = Vec::new();
            if let Some(status) = lookup_status {
                sql.push_str(" AND lookup_status = ?");
                args.push(SqlValue::Text(status.to_string()));
            }
            sql.push_str(" ORDER BY last_synced_at DESC, generation_id ASC LIMIT ?");
            args.push(SqlValue::Integer(normalize_limit(limit) as i64));
            let mut stmt = c.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(args.iter()), row_to_generation_link)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        }))
    }

    fn update_generation_link_status(
        &self,
        generation_id: &str,
        lookup_status: &str,
        last_synced_at: &str,
    ) -> UsageStoreResult<bool> {
        let status = lookup_status.trim().to_ascii_lowercase();
        if !matches!(
            status.as_str(),
            "linked" | "pending" | "enriched" | "missing" | "error"
        ) {
            return Err(UsageStoreError::Invalid(
                "lookup_status must be one of: linked, pending, enriched, missing, error".into(),
            ));
        }
        let synced = if last_synced_at.trim().is_empty() {
            now_rfc3339_utc()
        } else {
            last_synced_at.to_string()
        };
        from_sql(self.run(|c| {
            let changed = c.execute(
                "UPDATE openrouter_generation_links
                    SET lookup_status = ?1, last_synced_at = ?2
                  WHERE generation_id = ?3",
                params![status, synced, generation_id],
            )?;
            Ok(changed > 0)
        }))
    }

    fn upsert_activity_aggregates(
        &self,
        rows: Vec<OpenRouterActivityAggregate>,
    ) -> UsageStoreResult<IngestReport> {
        let mut prepared = Vec::with_capacity(rows.len());
        for row in rows {
            prepared.push(row.normalize().map_err(UsageStoreError::Invalid)?);
        }
        if prepared.is_empty() {
            return Ok(IngestReport::default());
        }
        let result: StoreResult<IngestReport> = (|| {
            let mut guard = self.conn()?;
            let tx = guard.transaction()?;
            let mut report = IngestReport::default();
            let insert_sql = format!(
                "INSERT INTO openrouter_activity_aggregates ({ACTIVITY_COLUMNS}) VALUES ({})",
                (1..=20)
                    .map(|i| format!("?{i}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            for row in prepared {
                let key = row.idempotency_key.clone().unwrap_or_default();
                let existing = tx
                    .query_row(
                        &format!(
                            "SELECT {ACTIVITY_COLUMNS} FROM openrouter_activity_aggregates WHERE idempotency_key = ?1"
                        ),
                        params![key],
                        row_to_activity,
                    )
                    .optional()?;
                match existing {
                    None => {
                        let values = activity_values(&row);
                        tx.execute(&insert_sql, params_from_iter(values.iter()))?;
                        report.inserted += 1;
                    }
                    Some(existing) if activity_equivalent(&existing, &row) => {
                        report.duplicates += 1;
                    }
                    Some(_) => {
                        tx.execute(
                            "UPDATE openrouter_activity_aggregates SET
                                activity_date = ?1, model = ?2, model_permaslug = ?3,
                                endpoint_id = ?4, provider_name = ?5, workspace_id = ?6,
                                requests = ?7, prompt_tokens = ?8, completion_tokens = ?9,
                                reasoning_tokens = ?10, cached_tokens = ?11,
                                usage_nanos = ?12, byok_usage_inference_nanos = ?13,
                                currency = ?14, is_aggregate = ?15, source = ?16,
                                imported_at = ?17, raw_source_json = ?18
                              WHERE idempotency_key = ?19",
                            params![
                                row.activity_date,
                                row.model,
                                row.model_permaslug,
                                row.endpoint_id,
                                row.provider_name,
                                row.workspace_id,
                                opt_u64(row.requests),
                                opt_u64(row.prompt_tokens),
                                opt_u64(row.completion_tokens),
                                opt_u64(row.reasoning_tokens),
                                opt_u64(row.cached_tokens),
                                row.usage_nanos,
                                row.byok_usage_inference_nanos,
                                row.currency,
                                i64::from(row.is_aggregate),
                                row.source,
                                row.imported_at,
                                opt_json(&row.raw_source_json),
                                key,
                            ],
                        )?;
                        report.updated += 1;
                    }
                }
            }
            tx.commit()?;
            Ok(report)
        })();
        from_sql(result)
    }

    fn query_activity_aggregates(
        &self,
        q: &OpenRouterAggregateQuery,
    ) -> UsageStoreResult<Vec<OpenRouterActivityAggregate>> {
        from_sql(self.run(|c| {
            let mut sql = format!(
                "SELECT {} FROM openrouter_activity_aggregates WHERE 1=1",
                ACTIVITY_COLUMNS
            );
            let mut args: Vec<SqlValue> = Vec::new();
            if let Some(date) = &q.activity_date {
                sql.push_str(" AND activity_date = ?");
                args.push(SqlValue::Text(date.clone()));
            }
            if let Some(from) = &q.date_from {
                sql.push_str(" AND activity_date >= ?");
                args.push(SqlValue::Text(from.clone()));
            }
            if let Some(to) = &q.date_to {
                sql.push_str(" AND activity_date <= ?");
                args.push(SqlValue::Text(to.clone()));
            }
            for (col, val) in [
                ("model", &q.model),
                ("model_permaslug", &q.model_permaslug),
                ("endpoint_id", &q.endpoint_id),
                ("provider_name", &q.provider_name),
                ("workspace_id", &q.workspace_id),
            ] {
                if let Some(val) = val {
                    sql.push_str(&format!(" AND {col} = ?"));
                    args.push(SqlValue::Text(val.clone()));
                }
            }
            sql.push_str(" ORDER BY activity_date ASC, id ASC LIMIT ? OFFSET ?");
            let limit = normalize_limit(q.limit) as i64;
            args.push(SqlValue::Integer(limit));
            args.push(SqlValue::Integer(q.offset as i64));
            let mut stmt = c.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(args.iter()), row_to_activity)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        }))
    }

    fn insert_credits_snapshot(&self, snap: OpenRouterCreditsSnapshot) -> UsageStoreResult<bool> {
        let snap = snap.normalize().map_err(UsageStoreError::Invalid)?;
        from_sql(self.run(|c| {
            let changed = c.execute(
                "INSERT OR IGNORE INTO openrouter_credits_snapshots
                    (id, idempotency_key, observed_at, total_credits_nanos, total_usage_nanos,
                     grant_credits_nanos, grant_usage_nanos, remaining_credit_nanos, currency,
                     raw_source_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    snap.id,
                    snap.idempotency_key,
                    snap.observed_at,
                    snap.total_credits_nanos,
                    snap.total_usage_nanos,
                    snap.grant_credits_nanos,
                    snap.grant_usage_nanos,
                    snap.remaining_credit_nanos,
                    snap.currency,
                    opt_json(&snap.raw_source_json),
                ],
            )?;
            Ok(changed > 0)
        }))
    }

    fn latest_credits_snapshot(&self) -> UsageStoreResult<Option<OpenRouterCreditsSnapshot>> {
        from_sql(self.run(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {} FROM openrouter_credits_snapshots
                  ORDER BY observed_at DESC, id DESC LIMIT 1",
                CREDITS_COLUMNS
            ))?;
            let mut rows = stmt.query_map([], row_to_credits)?;
            match rows.next() {
                Some(r) => Ok(Some(r?)),
                None => Ok(None),
            }
        }))
    }

    fn list_credits_snapshots(
        &self,
        limit: usize,
    ) -> UsageStoreResult<Vec<OpenRouterCreditsSnapshot>> {
        from_sql(self.run(|c| {
            let mut stmt = c.prepare(&format!(
                "SELECT {} FROM openrouter_credits_snapshots
                  ORDER BY observed_at DESC, id DESC LIMIT ?1",
                CREDITS_COLUMNS
            ))?;
            let rows = stmt.query_map(params![normalize_limit(limit) as i64], row_to_credits)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        }))
    }

    fn insert_key_snapshot(&self, snap: OpenRouterKeySnapshot) -> UsageStoreResult<bool> {
        let snap = snap.normalize().map_err(UsageStoreError::Invalid)?;
        from_sql(self.run(|c| {
            let changed = c.execute(
                "INSERT OR IGNORE INTO openrouter_key_snapshots
                    (id, idempotency_key, key_hash, observed_at, usage_nanos, byok_usage_nanos,
                     usage_daily_nanos, usage_weekly_nanos, usage_monthly_nanos,
                     byok_usage_daily_nanos, byok_usage_weekly_nanos,
                     byok_usage_monthly_nanos, limit_nanos, limit_remaining_nanos,
                     is_free_tier, currency, raw_source_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
                params![
                    snap.id,
                    snap.idempotency_key,
                    snap.key_hash,
                    snap.observed_at,
                    snap.usage_nanos,
                    snap.byok_usage_nanos,
                    snap.usage_daily_nanos,
                    snap.usage_weekly_nanos,
                    snap.usage_monthly_nanos,
                    snap.byok_usage_daily_nanos,
                    snap.byok_usage_weekly_nanos,
                    snap.byok_usage_monthly_nanos,
                    snap.limit_nanos,
                    snap.limit_remaining_nanos,
                    opt_bool(snap.is_free_tier),
                    snap.currency,
                    opt_json(&snap.raw_source_json),
                ],
            )?;
            Ok(changed > 0)
        }))
    }

    fn latest_key_snapshot(
        &self,
        key_hash: Option<&str>,
    ) -> UsageStoreResult<Option<OpenRouterKeySnapshot>> {
        from_sql(self.run(|c| {
            let mut sql = format!(
                "SELECT {} FROM openrouter_key_snapshots WHERE 1=1",
                KEY_SNAPSHOT_COLUMNS
            );
            let mut args: Vec<SqlValue> = Vec::new();
            if let Some(hash) = key_hash {
                sql.push_str(" AND key_hash = ?");
                args.push(SqlValue::Text(hash.to_string()));
            }
            sql.push_str(" ORDER BY observed_at DESC, id DESC LIMIT 1");
            let mut stmt = c.prepare(&sql)?;
            let mut rows = stmt.query_map(params_from_iter(args.iter()), row_to_key_snapshot)?;
            match rows.next() {
                Some(r) => Ok(Some(r?)),
                None => Ok(None),
            }
        }))
    }

    fn insert_purchase(&self, purchase: OpenRouterCreditPurchase) -> UsageStoreResult<bool> {
        let purchase = purchase.normalize().map_err(UsageStoreError::Invalid)?;
        from_sql(self.run(|c| {
            let changed = c.execute(
                "INSERT OR IGNORE INTO openrouter_credit_purchases
                    (id, idempotency_key, external_id, purchased_at, credit_amount_nanos,
                     platform_fee_nanos, total_charged_nanos, currency, source, notes,
                     raw_source_json, recorded_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    purchase.id,
                    purchase.idempotency_key,
                    purchase.external_id,
                    purchase.purchased_at,
                    purchase.credit_amount_nanos,
                    purchase.platform_fee_nanos,
                    purchase.total_charged_nanos,
                    purchase.currency,
                    purchase.source,
                    purchase.notes,
                    opt_json(&purchase.raw_source_json),
                    purchase.recorded_at,
                ],
            )?;
            Ok(changed > 0)
        }))
    }

    fn list_purchases(
        &self,
        from: Option<&str>,
        to: Option<&str>,
    ) -> UsageStoreResult<Vec<OpenRouterCreditPurchase>> {
        from_sql(self.run(|c| {
            let mut sql = format!(
                "SELECT {} FROM openrouter_credit_purchases WHERE 1=1",
                PURCHASE_COLUMNS
            );
            let mut args: Vec<SqlValue> = Vec::new();
            if let Some(from) = from {
                sql.push_str(" AND purchased_at >= ?");
                args.push(SqlValue::Text(from.to_string()));
            }
            if let Some(to) = to {
                sql.push_str(" AND purchased_at <= ?");
                args.push(SqlValue::Text(to.to_string()));
            }
            sql.push_str(" ORDER BY purchased_at ASC, id ASC LIMIT 10000");
            let mut stmt = c.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(args.iter()), row_to_purchase)?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        }))
    }
}

const COMPAT_COLUMNS: &str = "agent_id, vendor, integration_method, operating_systems_json, supported_versions_json, telemetry_fields_json, subagent_support, provider_flexibility, local_model_support, integration_status, last_verified, docs_links_json, updated_at";

fn row_to_compat(row: &rusqlite::Row<'_>) -> rusqlite::Result<CompatibilityRecord> {
    use umr_usage::capability::{CapabilityState, IntegrationMethod, IntegrationStatus};
    let methods_text: Option<String> = row.get(2)?;
    let methods: Vec<IntegrationMethod> = match methods_text {
        Some(text) => match serde_json::from_str::<Vec<String>>(&text) {
            Ok(list) => list
                .into_iter()
                .filter_map(|s: String| IntegrationMethod::parse_str(&s))
                .collect(),
            Err(_) => IntegrationMethod::parse_str(&text).into_iter().collect(),
        },
        None => Vec::new(),
    };
    let parse_vec = |text: Option<String>| -> Vec<String> {
        text.and_then(|t| serde_json::from_str::<Vec<String>>(&t).ok())
            .unwrap_or_default()
    };
    let subagent_text: Option<String> = row.get(6)?;
    let status_text: String = row.get(9)?;
    Ok(CompatibilityRecord {
        agent_id: row.get(0)?,
        vendor: row.get(1)?,
        integration_methods: methods,
        operating_systems: parse_vec(row.get(3)?),
        supported_versions: parse_vec(row.get(4)?),
        telemetry_fields: parse_vec(row.get(5)?),
        subagent_support: subagent_text.and_then(|s| CapabilityState::parse_str(&s)),
        provider_flexibility: row.get(7)?,
        local_model_support: row.get(8)?,
        integration_status: IntegrationStatus::parse_str(&status_text)
            .unwrap_or(IntegrationStatus::Planned),
        last_verified: row.get(10)?,
        docs_links: parse_vec(row.get(11)?),
        updated_at: row.get(12)?,
    })
}

fn row_to_health(row: &rusqlite::Row<'_>) -> rusqlite::Result<AdapterHealth> {
    Ok(AdapterHealth {
        adapter_id: row.get(0)?,
        last_run: row.get(1)?,
        ok_count: row.get::<_, i64>(2)?.max(0) as u64,
        error_count: row.get::<_, i64>(3)?.max(0) as u64,
        schema_version: row.get(4)?,
        auth_status: row.get(5)?,
        status: row.get(6)?,
        offline_queue_depth: row.get::<_, i64>(7)?.max(0) as usize,
        last_error: row.get(8)?,
    })
}

fn normalize_limit(limit: usize) -> usize {
    if limit == 0 {
        100
    } else {
        limit.min(10_000)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use umr_usage::compat::default_compatibility_registry;
    use umr_usage::event::{IntegrationEvent, IntegrationEventKind};

    fn temp_db_path(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "umr-usage-db-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("operations.sqlite")
    }

    fn event(overrides: impl FnOnce(&mut UsageEvent)) -> UsageEvent {
        let mut ev = UsageEvent {
            occurred_at: "2026-12-20T10:00:00Z".into(),
            source: "agent".into(),
            adapter_id: "pi".into(),
            session_id: Some("sess-1".into()),
            model_id: Some("glm-5".into()),
            id: "entry-1".into(),
            input_tokens: Some(100),
            output_tokens: Some(50),
            ..UsageEvent::default()
        };
        overrides(&mut ev);
        ev
    }

    fn env(ev: UsageEvent) -> IntegrationEvent {
        IntegrationEvent::from_usage(ev.adapter_id.clone(), "pi-session-jsonl-v3", ev)
    }

    #[test]
    fn migrations_on_empty_db_create_all_tables_and_rerun_is_idempotent() {
        let store = SqliteUsageStore::memory().unwrap();
        store.execute_batch_for_test("").expect("connection usable");
        let versions: Vec<i64> = {
            let guard = store.conn().unwrap();
            let mut stmt = guard
                .prepare("SELECT version FROM schema_migrations ORDER BY version")
                .unwrap();
            stmt.query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        assert_eq!(versions, vec![1, 2, 3]);
        // All required tables exist.
        let guard = store.conn().unwrap();
        for table in [
            "schema_migrations",
            "provider_health",
            "discovery_runs",
            "syncs",
            "imports",
            "usage_events",
            "usage_allowance_snapshots",
            "usage_fixed_charges",
            "adapter_compatibility",
            "usage_outcomes",
            "usage_adapter_events",
            "openrouter_connections",
            "openrouter_generation_links",
            "openrouter_activity_aggregates",
            "openrouter_credits_snapshots",
            "openrouter_credit_purchases",
            "openrouter_key_snapshots",
        ] {
            let count: i64 = guard
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                    params![table],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(count, 1, "missing table {table}");
        }
        drop(guard);
        // Rerun migrations explicitly -> still versions 1..3 and data intact.
        let mut guard = store.conn().unwrap();
        run_migrations(&mut guard).unwrap();
        let n: i64 = guard
            .query_row("SELECT COUNT(*) FROM schema_migrations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 3);
    }

    #[test]
    fn migration_upgrades_old_four_table_db_without_losing_rows() {
        let path = temp_db_path("old-db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE provider_health (provider_id TEXT PRIMARY KEY, healthy INTEGER NOT NULL, latency_ms INTEGER, reason TEXT, probed_at TEXT NOT NULL);
                 CREATE TABLE discovery_runs (provider_id TEXT NOT NULL, discovered_at TEXT NOT NULL, models_found INTEGER NOT NULL);
                 CREATE TABLE syncs (agent_id TEXT NOT NULL, applied INTEGER NOT NULL, changes INTEGER NOT NULL, applied_at TEXT NOT NULL);
                 CREATE TABLE imports (agent_id TEXT NOT NULL, providers_imported INTEGER NOT NULL, imported_at TEXT NOT NULL);
                 INSERT INTO provider_health VALUES ('openrouter', 1, 12, NULL, 't1');",
            )
            .unwrap();
        }
        let store = SqliteUsageStore::open(&path).unwrap();
        let health = {
            use crate::OperationStore;
            let op_store = crate::SqliteOperationStore::open(&path).unwrap();
            op_store
                .latest_health("openrouter")
                .expect("old row preserved")
        };
        assert_eq!(health.probed_at, "t1");
        let n: i64 = {
            let guard = store.conn().unwrap();
            guard
                .query_row("SELECT COUNT(*) FROM schema_migrations", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(n, 3);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn duplicate_ingest_is_noop_and_counted_duplicate() {
        let store = SqliteUsageStore::memory().unwrap();
        let ev = event(|_| {});
        let report1 = store.ingest(vec![env(ev.clone())]).unwrap();
        assert_eq!(report1.inserted, 1);
        assert_eq!(report1.duplicates, 0);
        let report2 = store.ingest(vec![env(ev)]).unwrap();
        assert_eq!(report2.inserted, 0);
        assert_eq!(report2.duplicates, 1);
        let events = store.query_events(&UsageQuery::default()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].input_tokens, Some(100));
    }

    #[test]
    fn cost_enrichment_raises_rank_without_changing_tokens() {
        let store = SqliteUsageStore::memory().unwrap();
        let first = event(|ev| {
            ev.cost_provenance = CostProvenance::CatalogEstimate;
            ev.estimated_cost_nanos = Some(100);
            ev.currency = Some("USD".into());
        });
        store.ingest(vec![env(first)]).unwrap();

        // Lower/equal rank duplicate with different tokens/cost -> ignored.
        let dup = event(|ev| {
            ev.cost_provenance = CostProvenance::RegistryPricingEstimate;
            ev.estimated_cost_nanos = Some(999);
            ev.input_tokens = Some(1);
            ev.output_tokens = None;
        });
        let report = store.ingest(vec![env(dup)]).unwrap();
        assert_eq!(report.duplicates, 1);
        assert_eq!(report.updated, 0);
        let events = store.query_events(&UsageQuery::default()).unwrap();
        assert_eq!(events[0].estimated_cost_nanos, Some(100));
        assert_eq!(events[0].input_tokens, Some(100));

        // Higher-rank actual cost enriches cost only; tokens unchanged.
        let actual = event(|ev| {
            ev.cost_provenance = CostProvenance::ProviderReportedActual;
            ev.cost_confidence = CostConfidence::High;
            ev.actual_cost_nanos = Some(250);
            ev.billing_source = BillingSource::PayAsYouGo;
            ev.input_tokens = Some(1);
            ev.output_tokens = None;
        });
        let report = store.ingest(vec![env(actual)]).unwrap();
        assert_eq!(report.updated, 1);
        let events = store.query_events(&UsageQuery::default()).unwrap();
        assert_eq!(events[0].actual_cost_nanos, Some(250));
        assert_eq!(events[0].estimated_cost_nanos, Some(100));
        assert_eq!(
            events[0].cost_provenance,
            CostProvenance::ProviderReportedActual
        );
        assert_eq!(events[0].input_tokens, Some(100));
        assert_eq!(events[0].output_tokens, Some(50));
    }

    #[test]
    fn delayed_event_queried_by_occurred_day_not_ingest_time() {
        let store = SqliteUsageStore::memory().unwrap();
        let ev = event(|ev| {
            ev.occurred_at = "2026-12-01T23:30:00Z".into();
        });
        store.ingest(vec![env(ev)]).unwrap();
        let old_day = store.query_events(&UsageQuery::day("2026-12-01")).unwrap();
        assert_eq!(old_day.len(), 1);
        let today = store.query_events(&UsageQuery::day("2026-12-20")).unwrap();
        assert!(today.is_empty());
        let range = store
            .query_events(&UsageQuery {
                from: Some("2026-11-30T00:00:00Z".into()),
                to: Some("2026-12-02T00:00:00Z".into()),
                ..UsageQuery::default()
            })
            .unwrap();
        assert_eq!(range.len(), 1);
    }

    #[test]
    fn missing_and_partial_fields_remain_null() {
        let store = SqliteUsageStore::memory().unwrap();
        let ev = event(|ev| {
            ev.input_tokens = None;
            ev.output_tokens = None;
            ev.currency = None;
            ev.actual_cost_nanos = None;
            ev.completeness = Completeness::Interrupted;
        });
        store.ingest(vec![env(ev)]).unwrap();
        let events = store.query_events(&UsageQuery::default()).unwrap();
        assert_eq!(events.len(), 1);
        assert!(events[0].input_tokens.is_none());
        assert!(events[0].output_tokens.is_none());
        assert!(events[0].reasoning_tokens.is_none());
        assert!(events[0].cache_read_tokens.is_none());
        assert!(events[0].currency.is_none());
        assert_eq!(events[0].completeness, Completeness::Interrupted);
        assert_eq!(events[0].request_count, 1);
    }

    #[test]
    fn malformed_batch_has_no_partial_writes() {
        let store = SqliteUsageStore::memory().unwrap();
        let good = env(event(|_| {}));
        let mut bad_ev = event(|ev| ev.occurred_at = "not-a-timestamp".into());
        bad_ev.id = "bad".into();
        let err = store.ingest(vec![good, env(bad_ev)]).unwrap_err();
        assert!(matches!(err, UsageStoreError::Invalid(_)));
        assert!(store
            .query_events(&UsageQuery::default())
            .unwrap()
            .is_empty());
        let too_many: Vec<IntegrationEvent> = (0..1001)
            .map(|i| {
                env(event(|ev| {
                    ev.id = format!("e{i}");
                    ev.occurred_at = "2026-12-20T10:00:00Z".into();
                }))
            })
            .collect();
        assert!(store.ingest(too_many).is_err());
    }

    #[test]
    fn canary_secret_and_prompt_never_reach_database() {
        let store = SqliteUsageStore::memory().unwrap();
        let ev = event(|ev| {
            ev.usage_metadata_json = Some(json!({
                "input_tokens": 100,
                "prompt": "PROMPT_CANARY_9f3a",
                "messages": [{"role": "user", "content": "PROMPT_CANARY_9f3a"}]
            }));
            ev.raw_source_json = Some(json!({
                "api_key": "sk-SECRET_CANARY_7d21",
                "authorization": "Bearer SECRET_CANARY_7d21",
                "content": "PROMPT_CANARY_9f3a",
                "usage": {"cost": 0.01}
            }));
        });
        store.ingest(vec![env(ev)]).unwrap();
        let guard = store.conn().unwrap();
        let mut stmt = guard.prepare("SELECT * FROM usage_events").unwrap();
        let col_count = stmt.column_count();
        let mut rows = stmt.query([]).unwrap();
        let mut all = String::new();
        while let Some(row) = rows.next().unwrap() {
            for i in 0..col_count {
                if let Ok(Some(text)) = row.get::<_, Option<String>>(i) {
                    all.push_str(&text);
                }
            }
        }
        assert!(!all.contains("PROMPT_CANARY_9f3a"));
        assert!(!all.contains("SECRET_CANARY_7d21"));
        assert!(all.contains("input_tokens"));
    }

    #[test]
    fn currency_and_retention_work() {
        let store = SqliteUsageStore::memory().unwrap();
        let old = event(|ev| {
            ev.id = "old".into();
            ev.occurred_at = "2025-01-01T00:00:00Z".into();
            ev.currency = Some("EUR".into());
            ev.estimated_cost_nanos = Some(500);
        });
        let new = event(|ev| {
            ev.id = "new".into();
            ev.occurred_at = "2026-12-20T00:00:00Z".into();
            ev.currency = Some("USD".into());
            ev.estimated_cost_nanos = Some(700);
        });
        store.ingest(vec![env(old), env(new)]).unwrap();
        let events = store.query_events(&UsageQuery::default()).unwrap();
        let summary = umr_usage::cost::summarize_events(&events);
        assert_eq!(summary.estimated_list.get("EUR").unwrap().nanos, 500);
        assert_eq!(summary.estimated_list.get("USD").unwrap().nanos, 700);

        // Snapshot retention separately.
        for (observed, pct) in [("2025-02-01T00:00:00Z", 1.0), ("2026-12-20T00:00:00Z", 2.0)] {
            store
                .insert_allowance_snapshots(vec![AllowanceSnapshot {
                    id: String::new(),
                    idempotency_key: Some(format!("snap-{observed}")),
                    provider_id: "opencode-go".into(),
                    window: AllowanceWindow::Weekly,
                    percent_consumed: pct,
                    resets_at: None,
                    status: Some("ok".into()),
                    rate_limit_status: None,
                    observed_at: observed.into(),
                    adapter_id: "opencode-go".into(),
                    raw_source_json: None,
                }])
                .unwrap();
        }
        let policy = RetentionPolicy::new("2026-12-20T10:00:00Z", Some(30), Some(365));
        let report = store.prune(&policy).unwrap();
        assert_eq!(report.events_pruned, 1);
        assert_eq!(report.snapshots_pruned, 1);
        let remaining = store.query_events(&UsageQuery::default()).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].currency.as_deref(), Some("USD"));
        let snaps = store
            .list_allowance_snapshots(Some("opencode-go"), None, 10)
            .unwrap();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].percent_consumed, 2.0);
    }

    #[test]
    fn snapshots_dedupe_and_latest_per_window() {
        let store = SqliteUsageStore::memory().unwrap();
        let mk = |window: AllowanceWindow, observed: &str, pct: f64| AllowanceSnapshot {
            id: String::new(),
            idempotency_key: None,
            provider_id: "opencode-go".into(),
            window,
            percent_consumed: pct,
            resets_at: Some("2026-12-20T15:00:00Z".into()),
            status: Some("ok".into()),
            rate_limit_status: None,
            observed_at: observed.into(),
            adapter_id: "opencode-go".into(),
            raw_source_json: None,
        };
        assert_eq!(
            store
                .insert_allowance_snapshots(vec![
                    mk(AllowanceWindow::Rolling5h, "2026-12-20T10:00:10Z", 16.0),
                    mk(AllowanceWindow::Weekly, "2026-12-20T10:00:10Z", 6.0),
                    mk(AllowanceWindow::Monthly, "2026-12-20T10:00:10Z", 3.0),
                ])
                .unwrap(),
            3
        );
        // Same bucket -> deduped.
        assert_eq!(
            store
                .insert_allowance_snapshots(vec![mk(
                    AllowanceWindow::Rolling5h,
                    "2026-12-20T10:00:50Z",
                    17.0
                )])
                .unwrap(),
            0
        );
        // New minute -> new snapshot.
        assert_eq!(
            store
                .insert_allowance_snapshots(vec![mk(
                    AllowanceWindow::Rolling5h,
                    "2026-12-20T10:01:05Z",
                    18.0
                )])
                .unwrap(),
            1
        );
        let latest = store.latest_allowance_snapshots("opencode-go").unwrap();
        assert_eq!(latest.len(), 3);
        let rolling = latest
            .iter()
            .find(|s| s.window == AllowanceWindow::Rolling5h)
            .unwrap();
        assert_eq!(rolling.percent_consumed, 18.0);
        let history = store
            .list_allowance_snapshots(Some("opencode-go"), Some(AllowanceWindow::Rolling5h), 10)
            .unwrap();
        assert_eq!(history.len(), 2);
    }

    #[test]
    fn fixed_charge_outcome_adapter_event_health_compat_roundtrip() {
        let store = SqliteUsageStore::memory().unwrap();
        let charge = FixedCharge {
            id: String::new(),
            idempotency_key: None,
            provider_id: "opencode-go".into(),
            period_start: Some("2026-12-01T00:00:00Z".into()),
            period_end: Some("2027-01-01T00:00:00Z".into()),
            amount_nanos: 20_000_000_000,
            currency: "USD".into(),
            charge_kind: ChargeKind::SubscriptionFixed,
            source: Some("manual".into()),
            recorded_at: "2026-12-20T10:00:00Z".into(),
            notes: None,
            raw_source_json: None,
        };
        assert!(store.insert_fixed_charge(charge.clone()).unwrap());
        assert!(!store.insert_fixed_charge(charge).unwrap());
        assert_eq!(
            store
                .list_fixed_charges(Some("opencode-go"), 10)
                .unwrap()
                .len(),
            1
        );

        let outcome = OutcomeRecord {
            id: String::new(),
            idempotency_key: None,
            task_id: Some("T-1".into()),
            session_id: Some("sess-1".into()),
            project_id: None,
            outcome_kind: OutcomeKind::TaskCompleted,
            observed_at: "2026-12-20T10:00:00Z".into(),
            source: "manual".into(),
            evidence_ref: None,
            is_inferred: false,
            confidence: Some(CostConfidence::High),
            metadata_json: Some(json!({"content": "PROMPT_CANARY"})),
        };
        assert!(store.record_outcome(outcome.clone()).unwrap());
        assert!(!store.record_outcome(outcome).unwrap());
        let outcomes = store.list_outcomes(10).unwrap();
        assert_eq!(outcomes.len(), 1);
        assert!(!serde_json::to_string(&outcomes[0].metadata_json)
            .unwrap()
            .contains("PROMPT_CANARY"));

        let adapter_event = IntegrationEvent {
            adapter_id: "pi".into(),
            adapter_schema_version: "pi-session-jsonl-v3".into(),
            idempotency_key: Some("pi:evt:1".into()),
            occurred_at: Some("2026-12-20T10:00:00Z".into()),
            event_kind: IntegrationEventKind::ToolExecution,
            usage: None,
            payload: Some(json!({
                "session_id": "sess-1",
                "project_id": "proj-1",
                "prompt": "PROMPT_CANARY"
            })),
        };
        let report = store.ingest(vec![adapter_event]).unwrap();
        assert_eq!(report.inserted, 1);
        let adapter_events = store.list_adapter_events(10).unwrap();
        assert_eq!(adapter_events.len(), 1);
        assert_eq!(adapter_events[0].event_kind, "tool_execution");
        assert_eq!(adapter_events[0].session_id.as_deref(), Some("sess-1"));
        assert!(!serde_json::to_string(&adapter_events[0].payload_json)
            .unwrap()
            .contains("PROMPT_CANARY"));

        let health = {
            let mut h = AdapterHealth::new("pi", "pi-session-jsonl-v3");
            h.record_ok("2026-12-20T10:00:00Z");
            h.offline_queue_depth = 2;
            h
        };
        store.upsert_adapter_health(health.clone()).unwrap();
        assert_eq!(store.get_adapter_health("pi").unwrap().unwrap(), health);
        assert_eq!(store.list_adapter_health().unwrap().len(), 1);

        let mut reg = default_compatibility_registry();
        let rec = reg.get("pi").unwrap().clone();
        store.upsert_compatibility(rec.clone()).unwrap();
        assert_eq!(store.get_compatibility("pi").unwrap().unwrap(), rec);
        reg.insert(rec);
        let stored = store.list_compatibility().unwrap();
        assert_eq!(stored.len(), 1);
    }

    #[test]
    fn migration_upgrades_usage_v2_db_to_v3_preserves_rows_and_reruns_idempotently() {
        let path = temp_db_path("usage-v2");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, applied_at TEXT NOT NULL);
                 INSERT INTO schema_migrations (version, applied_at) VALUES (1, '2026-01-01T00:00:00Z');
                 INSERT INTO schema_migrations (version, applied_at) VALUES (2, '2026-01-01T00:00:00Z');",
            )
            .unwrap();
            conn.execute_batch(BASELINE_SCHEMA).unwrap();
            conn.execute_batch(USAGE_SCHEMA).unwrap();
            conn.execute(
                "INSERT INTO usage_events (id, idempotency_key, occurred_at, ingested_at, source, adapter_id)
                 VALUES ('old-event', 'old-key', '2026-12-20T10:00:00Z', '2026-12-20T10:00:01Z', 'agent', 'pi')",
                [],
            )
            .unwrap();
        }
        let store = SqliteUsageStore::open(&path).unwrap();
        let events = store.query_events(&UsageQuery::default()).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].id, "old-event");
        let versions: Vec<i64> = {
            let guard = store.conn().unwrap();
            let mut stmt = guard
                .prepare("SELECT version FROM schema_migrations ORDER BY version")
                .unwrap();
            stmt.query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        assert_eq!(versions, vec![1, 2, 3]);
        {
            let guard = store.conn().unwrap();
            for table in [
                "openrouter_connections",
                "openrouter_generation_links",
                "openrouter_activity_aggregates",
                "openrouter_credits_snapshots",
                "openrouter_credit_purchases",
                "openrouter_key_snapshots",
            ] {
                let count: i64 = guard
                    .query_row(
                        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
                        params![table],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(count, 1, "missing v3 table {table}");
            }
        }
        // Rerun migrations explicitly -> still version 1..3 and old row intact.
        {
            let mut guard = store.conn().unwrap();
            run_migrations(&mut guard).unwrap();
        }
        let n: i64 = {
            let guard = store.conn().unwrap();
            guard
                .query_row("SELECT COUNT(*) FROM schema_migrations", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(n, 3);
        assert_eq!(store.query_events(&UsageQuery::default()).unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn openrouter_store_crud_upsert_dedupe_and_invariants() {
        let store = SqliteUsageStore::memory().unwrap();

        // -- connections ---------------------------------------------------
        let conn = OpenRouterConnection {
            id: "conn-1".into(),
            secret_ref: "environment:OPENROUTER_API_KEY".into(),
            label: Some("default".into()),
            ..OpenRouterConnection::default()
        };
        assert!(store.upsert_openrouter_connection(conn.clone()).unwrap());
        let saved = store
            .get_openrouter_connection(&conn.id)
            .unwrap()
            .expect("connection");
        assert_eq!(saved.secret_ref, "environment:OPENROUTER_API_KEY");
        assert_eq!(saved.auth_kind, "inference");
        assert_eq!(saved.status, "active");
        let mut updated = saved.clone();
        updated.status = "revoked".into();
        updated.revoked_at = Some("2026-12-20T11:00:00Z".into());
        store.upsert_openrouter_connection(updated).unwrap();
        let list = store.list_openrouter_connections().unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].status, "revoked");
        // Raw key refs are rejected.
        assert!(store
            .upsert_openrouter_connection(OpenRouterConnection {
                secret_ref: "sk-or-v1-raw".into(),
                ..OpenRouterConnection::default()
            })
            .is_err());

        // -- generation links ---------------------------------------------
        let link = OpenRouterGenerationLink {
            generation_id: "gen-1".into(),
            event_id: Some("evt_1".into()),
            event_idempotency_key: Some("gateway:gen-1".into()),
            requested_model: Some("openai/gpt-x".into()),
            is_byok: Some(false),
            byok_status: Some("credits".into()),
            actual_cost_nanos: Some(1_230_000),
            currency: Some("USD".into()),
            cost_source: "gateway_response".into(),
            lookup_status: "pending".into(),
            raw_generation_json: Some(json!({"usage": {"cost": 0.00123}})),
            ..OpenRouterGenerationLink::default()
        };
        assert!(store.upsert_generation_link(link.clone()).unwrap());
        let got = store.get_generation_link("gen-1").unwrap().unwrap();
        assert_eq!(got.event_id.as_deref(), Some("evt_1"));
        assert_eq!(got.actual_cost_nanos, Some(1_230_000));
        assert_eq!(got.lookup_status, "pending");
        assert_eq!(got.is_byok, Some(false));
        // Enrichment status update.
        assert!(store
            .update_generation_link_status("gen-1", "enriched", "2026-12-20T12:00:00Z")
            .unwrap());
        let enriched = store.get_generation_link("gen-1").unwrap().unwrap();
        assert_eq!(enriched.lookup_status, "enriched");
        assert_eq!(enriched.last_synced_at, "2026-12-20T12:00:00Z");
        assert_eq!(
            store
                .list_generation_links(Some("enriched"), 10)
                .unwrap()
                .len(),
            1
        );
        assert!(!store
            .update_generation_link_status("missing-id", "enriched", "")
            .unwrap());
        assert!(store
            .update_generation_link_status("gen-1", "bogus", "")
            .is_err());
        // Enrichment upsert preserves existing non-null costs when incoming is null.
        let enrichment = OpenRouterGenerationLink {
            generation_id: "gen-1".into(),
            upstream_provider: Some("OpenAI".into()),
            lookup_status: "enriched".into(),
            ..OpenRouterGenerationLink::default()
        };
        store.upsert_generation_link(enrichment).unwrap();
        let got = store.get_generation_link("gen-1").unwrap().unwrap();
        assert_eq!(got.actual_cost_nanos, Some(1_230_000));
        assert_eq!(got.upstream_provider.as_deref(), Some("OpenAI"));
        assert_eq!(got.event_id.as_deref(), Some("evt_1"));
        assert!(store.get_generation_link("nope").unwrap().is_none());

        // -- activity aggregates ------------------------------------------
        let agg = OpenRouterActivityAggregate {
            activity_date: "2026-12-19".into(),
            model: "openai/gpt-x".into(),
            model_permaslug: Some("openai/gpt-x".into()),
            endpoint_id: Some("ep-1".into()),
            provider_name: Some("OpenAI".into()),
            requests: Some(4),
            prompt_tokens: Some(1000),
            completion_tokens: Some(200),
            usage_nanos: Some(1_500_000),
            byok_usage_inference_nanos: Some(400_000),
            currency: Some("USD".into()),
            raw_source_json: Some(json!({"requests": 4, "usage": 0.0015})),
            ..OpenRouterActivityAggregate::default()
        };
        let report = store.upsert_activity_aggregates(vec![agg.clone()]).unwrap();
        assert_eq!(report.inserted, 1);
        assert_eq!(report.updated, 0);
        assert_eq!(report.duplicates, 0);
        let report = store.upsert_activity_aggregates(vec![agg.clone()]).unwrap();
        assert_eq!(report.inserted, 0);
        assert_eq!(report.duplicates, 1);
        let mut delayed = agg.clone();
        delayed.requests = Some(6);
        delayed.usage_nanos = Some(2_000_000);
        let report = store.upsert_activity_aggregates(vec![delayed]).unwrap();
        assert_eq!(report.updated, 1);
        let all = store
            .query_activity_aggregates(&OpenRouterAggregateQuery {
                activity_date: Some("2026-12-19".into()),
                ..OpenRouterAggregateQuery::default()
            })
            .unwrap();
        assert_eq!(all.len(), 1);
        assert!(all[0].is_aggregate);
        assert_eq!(all[0].requests, Some(6));
        assert_eq!(all[0].usage_nanos, Some(2_000_000));
        assert!(store
            .query_activity_aggregates(&OpenRouterAggregateQuery {
                workspace_id: Some("ws-none".into()),
                ..OpenRouterAggregateQuery::default()
            })
            .unwrap()
            .is_empty());
        let mut non_aggregate = agg.clone();
        non_aggregate.is_aggregate = false;
        assert!(matches!(
            store.upsert_activity_aggregates(vec![non_aggregate]),
            Err(UsageStoreError::Invalid(_))
        ));
        // Aggregates never enter usage_events.
        assert!(store
            .query_events(&UsageQuery::default())
            .unwrap()
            .is_empty());

        // -- credits snapshots --------------------------------------------
        let credits = OpenRouterCreditsSnapshot {
            observed_at: "2026-12-20T10:00:10Z".into(),
            total_credits_nanos: Some(10_000_000),
            total_usage_nanos: Some(4_000_000),
            grant_credits_nanos: None,
            grant_usage_nanos: None,
            currency: Some("USD".into()),
            ..OpenRouterCreditsSnapshot::default()
        };
        assert!(store.insert_credits_snapshot(credits.clone()).unwrap());
        // Same minute bucket deduped.
        let mut same_bucket = credits.clone();
        same_bucket.observed_at = "2026-12-20T10:00:55Z".into();
        same_bucket.total_usage_nanos = Some(5_000_000);
        assert!(!store.insert_credits_snapshot(same_bucket).unwrap());
        let latest = store.latest_credits_snapshot().unwrap().unwrap();
        assert_eq!(latest.remaining_credit_nanos, Some(6_000_000));
        assert_eq!(latest.total_usage_nanos, Some(4_000_000));
        assert_eq!(store.list_credits_snapshots(10).unwrap().len(), 1);

        // -- purchases ----------------------------------------------------
        let purchase = OpenRouterCreditPurchase {
            external_id: Some("pay_123".into()),
            purchased_at: "2026-12-20T09:00:00Z".into(),
            credit_amount_nanos: 5_000_000,
            platform_fee_nanos: Some(100_000),
            total_charged_nanos: Some(5_100_000),
            notes: Some("manual statement".into()),
            ..OpenRouterCreditPurchase::default()
        };
        assert!(store.insert_purchase(purchase.clone()).unwrap());
        assert!(!store.insert_purchase(purchase).unwrap());
        let purchases = store
            .list_purchases(Some("2026-12-01T00:00:00Z"), Some("2026-12-31T00:00:00Z"))
            .unwrap();
        assert_eq!(purchases.len(), 1);
        assert_eq!(purchases[0].total_charged_nanos, Some(5_100_000));
        assert_eq!(purchases[0].platform_fee_nanos, Some(100_000));
        assert!(store
            .list_purchases(Some("2026-12-21T00:00:00Z"), None)
            .unwrap()
            .is_empty());

        // -- key snapshots ------------------------------------------------
        let key_snap = OpenRouterKeySnapshot {
            key_hash: Some("hash-1".into()),
            observed_at: "2026-12-20T10:00:10Z".into(),
            usage_nanos: Some(123_000),
            is_free_tier: Some(false),
            currency: Some("USD".into()),
            ..OpenRouterKeySnapshot::default()
        };
        assert!(store.insert_key_snapshot(key_snap.clone()).unwrap());
        assert!(!store.insert_key_snapshot(key_snap).unwrap());
        let latest_key = store
            .latest_key_snapshot(Some("hash-1"))
            .unwrap()
            .expect("key snapshot");
        assert_eq!(latest_key.usage_nanos, Some(123_000));
        assert_eq!(latest_key.is_free_tier, Some(false));
        assert!(store
            .latest_key_snapshot(Some("hash-none"))
            .unwrap()
            .is_none());
    }

    #[test]
    fn prune_covers_openrouter_tables_with_retention_settings() {
        let store = SqliteUsageStore::memory().unwrap();

        // Connections are never pruned.
        for (id, created) in [
            ("conn-old", "2025-01-01T00:00:00Z"),
            ("conn-new", "2026-12-20T00:00:00Z"),
        ] {
            store
                .upsert_openrouter_connection(OpenRouterConnection {
                    id: id.into(),
                    secret_ref: "environment:OPENROUTER_API_KEY".into(),
                    created_at: created.into(),
                    ..OpenRouterConnection::default()
                })
                .unwrap();
        }

        // Generation links age by last_synced_at against event retention.
        for (gen_id, synced) in [
            ("gen-old", "2025-01-01T00:00:00Z"),
            ("gen-new", "2026-12-20T00:00:00Z"),
        ] {
            store
                .upsert_generation_link(OpenRouterGenerationLink {
                    generation_id: gen_id.into(),
                    first_seen_at: synced.into(),
                    last_synced_at: synced.into(),
                    lookup_status: "linked".into(),
                    ..OpenRouterGenerationLink::default()
                })
                .unwrap();
        }

        // Activity aggregates age by activity_date against event retention.
        for (date, model) in [("2025-01-01", "old/model"), ("2026-12-20", "new/model")] {
            store
                .upsert_activity_aggregates(vec![OpenRouterActivityAggregate {
                    activity_date: date.into(),
                    model: model.into(),
                    requests: Some(1),
                    ..OpenRouterActivityAggregate::default()
                }])
                .unwrap();
        }

        // Credits + key snapshots age by observed_at against snapshot retention.
        for observed in ["2025-01-01T00:00:00Z", "2026-12-20T00:00:00Z"] {
            store
                .insert_credits_snapshot(OpenRouterCreditsSnapshot {
                    observed_at: observed.into(),
                    total_credits_nanos: Some(1_000),
                    total_usage_nanos: Some(100),
                    ..OpenRouterCreditsSnapshot::default()
                })
                .unwrap();
            store
                .insert_key_snapshot(OpenRouterKeySnapshot {
                    observed_at: observed.into(),
                    key_hash: Some("hash-1".into()),
                    usage_nanos: Some(100),
                    ..OpenRouterKeySnapshot::default()
                })
                .unwrap();
        }

        // Purchases are financial records and retained regardless of age.
        for (external_id, purchased) in [
            ("pay-old", "2025-01-01T00:00:00Z"),
            ("pay-new", "2026-12-20T00:00:00Z"),
        ] {
            store
                .insert_purchase(OpenRouterCreditPurchase {
                    external_id: Some(external_id.into()),
                    purchased_at: purchased.into(),
                    credit_amount_nanos: 1_000,
                    total_charged_nanos: Some(1_000),
                    ..OpenRouterCreditPurchase::default()
                })
                .unwrap();
        }

        let policy = RetentionPolicy::new("2026-12-20T10:00:00Z", Some(30), Some(365));
        let report = store.prune(&policy).unwrap();
        assert_eq!(report.openrouter_generation_links_pruned, 1);
        assert_eq!(report.openrouter_activity_aggregates_pruned, 1);
        assert_eq!(report.openrouter_credits_snapshots_pruned, 1);
        assert_eq!(report.openrouter_key_snapshots_pruned, 1);
        assert_eq!(report.openrouter_credit_purchases_pruned, 0);
        assert_eq!(report.events_pruned, 0);
        assert_eq!(report.snapshots_pruned, 0);
        assert_eq!(report.adapter_events_pruned, 0);
        assert_eq!(report.total_pruned(), 4);

        // Fresh rows kept, aged rows removed, purchases/connections intact.
        assert!(store.get_generation_link("gen-old").unwrap().is_none());
        assert!(store.get_generation_link("gen-new").unwrap().is_some());
        let agg = store
            .query_activity_aggregates(&OpenRouterAggregateQuery::default())
            .unwrap();
        assert_eq!(agg.len(), 1);
        assert_eq!(agg[0].activity_date, "2026-12-20");
        let credits = store.list_credits_snapshots(10).unwrap();
        assert_eq!(credits.len(), 1);
        assert_eq!(credits[0].observed_at, "2026-12-20T00:00:00Z");
        let key = store
            .latest_key_snapshot(Some("hash-1"))
            .unwrap()
            .expect("fresh key snapshot kept");
        assert_eq!(key.observed_at, "2026-12-20T00:00:00Z");
        assert_eq!(store.list_purchases(None, None).unwrap().len(), 2);
        assert_eq!(store.list_openrouter_connections().unwrap().len(), 2);
        let key_count: i64 = {
            let guard = store.conn().unwrap();
            guard
                .query_row("SELECT COUNT(*) FROM openrouter_key_snapshots", [], |r| {
                    r.get(0)
                })
                .unwrap()
        };
        assert_eq!(key_count, 1);

        // Idempotent repeated prune removes nothing.
        let again = store.prune(&policy).unwrap();
        assert_eq!(again.total_pruned(), 0);
    }

    #[test]
    fn persistent_open_sets_wal_busy_timeout_and_survives_reopen() {
        let path = temp_db_path("reopen");
        {
            let store = SqliteUsageStore::open(&path).unwrap();
            let (journal_mode, busy_timeout, foreign_keys): (String, i64, i64) = {
                let guard = store.conn().unwrap();
                (
                    guard
                        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                        .unwrap(),
                    guard
                        .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
                        .unwrap(),
                    guard
                        .query_row("PRAGMA foreign_keys", [], |r| r.get(0))
                        .unwrap(),
                )
            };
            assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
            assert_eq!(busy_timeout, 5000);
            assert_eq!(foreign_keys, 1);
            store
                .ingest(vec![env(event(|ev| {
                    ev.id = "persisted".into();
                    ev.occurred_at = "2025-01-01T00:00:00Z".into();
                }))])
                .unwrap();
        }
        // Reopen after the process/db handle is gone: data present, migrations
        // replay idempotently, pragmas still applied, prune works and persists.
        {
            let store = SqliteUsageStore::open(&path).unwrap();
            let events = store.query_events(&UsageQuery::default()).unwrap();
            assert_eq!(events.len(), 1);
            assert_eq!(events[0].id, "persisted");
            let versions: Vec<i64> = {
                let guard = store.conn().unwrap();
                let mut stmt = guard
                    .prepare("SELECT version FROM schema_migrations ORDER BY version")
                    .unwrap();
                stmt.query_map([], |r| r.get(0))
                    .unwrap()
                    .map(|r| r.unwrap())
                    .collect()
            };
            assert_eq!(versions, vec![1, 2, 3]);
            let policy = RetentionPolicy::new("2027-01-01T00:00:00Z", Some(30), Some(365));
            let report = store.prune(&policy).unwrap();
            assert_eq!(report.events_pruned, 1);
        }
        {
            let store = SqliteUsageStore::open(&path).unwrap();
            assert!(store
                .query_events(&UsageQuery::default())
                .unwrap()
                .is_empty());
            let policy = RetentionPolicy::new("2027-01-01T00:00:00Z", Some(30), Some(365));
            assert_eq!(store.prune(&policy).unwrap().total_pruned(), 0);
            let guard = store.conn().unwrap();
            let journal_mode: String = guard
                .query_row("PRAGMA journal_mode", [], |r| r.get(0))
                .unwrap();
            assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
        }
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn memory_db_remains_usable_with_pragmas() {
        let store = SqliteUsageStore::memory().unwrap();
        let guard = store.conn().unwrap();
        let journal_mode: String = guard
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(journal_mode.to_ascii_lowercase(), "memory");
        let busy_timeout: i64 = guard
            .query_row("PRAGMA busy_timeout", [], |r| r.get(0))
            .unwrap();
        assert_eq!(busy_timeout, 5000);
    }

    #[cfg(unix)]
    #[test]
    fn open_creates_parent_and_restricts_permissions() {
        use std::os::unix::fs::PermissionsExt;
        let path = temp_db_path("perms");
        let nested = path.parent().unwrap().join("nested").join("ops.sqlite");
        let store = SqliteUsageStore::open(&nested).unwrap();
        let mode = std::fs::metadata(&nested).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        drop(store);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
