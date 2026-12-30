//! Stage 1b basic query: BM25 full-text over Steps/Trajectories with provenance.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use umr_core::registry::ArcadedbSettings;
use umr_secrets::SecretStoreBackend;

use crate::catalog::parse_allowed_use;
use crate::client::ArcadedbClient;
use crate::error::MemoryError;
use crate::util::{parse_timestamp_epoch, result_rows, row_rid, unix_now_secs};

/// Weighted retrieval components (all in `[0, 1]`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct QueryComponents {
    /// Normalized BM25 relevance within the result batch.
    pub bm25_rel: f64,
    /// 1.0 when the hit shares the best trajectory family (project+task).
    pub family_match: f64,
    /// Outcome weight (success 1.0, mixed/unknown 0.5, failure 0.1).
    pub outcome_weight: f64,
    /// `exp(-age_days/30)` recency decay (0 if timestamp unavailable).
    pub recency_decay: f64,
}

/// One scored trajectory/step result.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueryResultItem {
    /// `"step"` or `"trajectory"`.
    pub kind: String,
    /// ArcadeDB record id (`#bucket:pos` or stable id).
    pub id: String,
    /// Trajectory record id for step hits (or the trajectory id itself).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trajectory_id: Option<String>,
    /// Step index for step hits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idx: Option<u32>,
    /// Provisional weighted score (`0.4*family + 0.2*recency + 0.2*outcome + 0.4*bm25`).
    pub score: f64,
    /// Raw retrieval components.
    pub components: QueryComponents,
    /// Text snippet (instruction for trajectories, text_snippet for steps).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
    /// Source id from the owning trajectory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_id: Option<String>,
    /// Source license label (informational from Source vertex).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub license: Option<String>,
    /// Source allowed-use tags parsed from `Source.allowed_use`.
    #[serde(default)]
    pub allowed_use: Vec<String>,
}

/// Query response returned by CLI/API.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueryResponse {
    /// Query text.
    pub query: String,
    /// Database queried.
    pub database: String,
    /// Wall time in milliseconds.
    pub elapsed_ms: u64,
    /// True when retrieval exceeded the configured `query_ms` timeout budget.
    pub timed_out: bool,
    /// Optional error text.
    #[serde(default)]
    pub error: Option<String>,
    /// Scored results (empty on timeout/error).
    pub results: Vec<QueryResultItem>,
}

struct RawHit {
    kind: &'static str,
    id: String,
    trajectory_id: Option<String>,
    idx: Option<u32>,
    raw_bm25: f64,
    snippet: Option<String>,
    source_id: Option<String>,
    outcome: Option<String>,
    recorded_at: Option<String>,
    project: Option<String>,
    task_id: Option<String>,
}

/// Run a Stage 1b query against ArcadeDB.
pub fn query_memory(
    settings: &ArcadedbSettings,
    secrets: &dyn SecretStoreBackend,
    query_text: &str,
    limit: usize,
) -> Result<QueryResponse, MemoryError> {
    let query_text = query_text.trim();
    if query_text.is_empty() {
        return Err(MemoryError::Validation(
            "query text must not be empty".to_string(),
        ));
    }
    let client = ArcadedbClient::from_settings(settings, secrets)?;
    let started = Instant::now();
    match run_query(&client, query_text, limit) {
        Ok(results) => Ok(QueryResponse {
            query: query_text.to_string(),
            database: client.database().to_string(),
            elapsed_ms: started.elapsed().as_millis() as u64,
            timed_out: false,
            error: None,
            results,
        }),
        Err(MemoryError::Timeout(_)) => Ok(QueryResponse {
            query: query_text.to_string(),
            database: client.database().to_string(),
            elapsed_ms: started.elapsed().as_millis() as u64,
            timed_out: true,
            error: None,
            results: Vec::new(),
        }),
        Err(err) => Err(err),
    }
}

fn run_query(
    client: &ArcadedbClient,
    query_text: &str,
    limit: usize,
) -> Result<Vec<QueryResultItem>, MemoryError> {
    let bounded = limit.clamp(1, 100);
    let params = json!({"q": query_text});
    let step_sql = format!(
        "SELECT @rid AS rid, trajectory_id, idx, role, text_snippet, $score AS score \
         FROM Step WHERE SEARCH_FIELDS(['text_snippet'], :q) \
         ORDER BY $score DESC LIMIT {bounded}"
    );
    let traj_sql = format!(
        "SELECT @rid AS rid, agent, project, session_id, task_id, instruction_snippet, \
         outcome, source_id, recorded_at, $score AS score \
         FROM Trajectory WHERE SEARCH_FIELDS(['instruction_snippet'], :q) \
         ORDER BY $score DESC LIMIT {bounded}"
    );
    let step_value = client.query(&step_sql, Some(params.clone()), client.query_ms())?;
    let traj_value = client.query(&traj_sql, Some(params), client.query_ms())?;
    let mut hits: Vec<RawHit> = Vec::new();
    let mut trajectory_meta: BTreeMap<String, Option<Value>> = BTreeMap::new();
    for row in result_rows(&step_value) {
        let mut augmented = row.clone();
        if let Some(tid) = row
            .get("trajectory_id")
            .and_then(Value::as_str)
            .map(str::to_string)
        {
            if crate::util::is_valid_rid(&tid) {
                let meta = trajectory_meta
                    .entry(tid.clone())
                    .or_insert_with(|| load_trajectory_meta(client, &tid));
                if let (Some(meta_row), Some(obj)) = (
                    meta.as_ref().and_then(|v| v.as_object()),
                    augmented.as_object_mut(),
                ) {
                    for key in ["outcome", "source_id", "recorded_at", "project", "task_id"] {
                        if let Some(value) = meta_row.get(key) {
                            obj.entry(key.to_string()).or_insert_with(|| value.clone());
                        }
                    }
                }
            }
        }
        if let Some(hit) = parse_hit("step", &augmented, row_rid(&augmented), None) {
            hits.push(hit);
        }
    }
    for row in result_rows(&traj_value) {
        if let Some(hit) = parse_hit("trajectory", &row, row_rid(&row), None) {
            hits.push(hit);
        }
    }
    if hits.is_empty() {
        return Ok(Vec::new());
    }
    // Stage 1b graph expansion: ≤2 hops over same_task_family/similar_failure
    // from the top direct trajectory hits (server-side traversal query).
    let mut expanded_roots: Vec<String> = hits
        .iter()
        .filter(|h| h.kind == "trajectory" && crate::util::is_valid_rid(&h.id))
        .filter(|h| h.raw_bm25 > 0.0)
        .collect::<Vec<_>>()
        .into_iter()
        .map(|h| h.id.clone())
        .collect();
    expanded_roots.sort();
    expanded_roots.truncate(3);
    let existing_ids: BTreeSet<String> = hits.iter().map(|h| h.id.clone()).collect();
    let mut expanded_ids: BTreeSet<String> = BTreeSet::new();
    for root_rid in &expanded_roots {
        let traverse_sql = format!(
            "SELECT @rid AS rid, agent, project, session_id, task_id, instruction_snippet, \
             outcome, source_id, recorded_at FROM (TRAVERSE both('same_task_family'), \
             both('similar_failure') FROM {root_rid} MAXDEPTH 2) WHERE @type = 'Trajectory'"
        );
        match client.query(&traverse_sql, None, client.query_ms()) {
            Ok(value) => {
                for row in result_rows(&value) {
                    let Some(id) = row_rid(&row) else { continue };
                    if existing_ids.contains(&id) || !expanded_ids.insert(id) {
                        continue;
                    }
                    if let Some(mut hit) = parse_hit("trajectory", &row, row_rid(&row), None) {
                        // Graph-expanded neighbors have no direct BM25 match score.
                        hit.raw_bm25 = 0.0;
                        hits.push(hit);
                    }
                }
            }
            Err(MemoryError::Timeout(_)) => {
                return Err(MemoryError::Timeout(
                    "graph expansion timed out".to_string(),
                ))
            }
            Err(_) => {}
        }
    }
    let max_bm25 = hits
        .iter()
        .map(|h| h.raw_bm25)
        .fold(0.0f64, f64::max)
        .max(0.0);
    let top_family = hits
        .iter()
        .filter(|h| h.kind == "trajectory")
        .max_by(|a, b| a.raw_bm25.total_cmp(&b.raw_bm25))
        .and_then(|h| match (&h.project, &h.task_id) {
            (Some(project), Some(task_id)) if !project.is_empty() && !task_id.is_empty() => {
                Some((project.clone(), task_id.clone()))
            }
            _ => None,
        });
    let now = unix_now_secs();
    let mut source_ids: BTreeSet<String> = BTreeSet::new();
    for hit in &hits {
        if let Some(source_id) = &hit.source_id {
            if !source_id.is_empty() {
                source_ids.insert(source_id.clone());
            }
        }
    }
    let source_meta = load_source_meta(client, &source_ids);
    let mut results: Vec<QueryResultItem> = Vec::with_capacity(hits.len());
    for hit in hits {
        let bm25_rel = if max_bm25 > 0.0 {
            (hit.raw_bm25 / max_bm25).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let family_match = match (&top_family, &hit.project, &hit.task_id) {
            (Some((project, task)), Some(hp), Some(ht)) if hp == project && ht == task => 1.0,
            _ => 0.0,
        };
        let outcome_weight = match hit.outcome.as_deref().map(|s| s.to_ascii_lowercase()) {
            Some(s) if matches!(s.as_str(), "success" | "pass" | "passed") => 1.0,
            Some(s) if matches!(s.as_str(), "failure" | "fail" | "failed") => 0.1,
            Some(s) if matches!(s.as_str(), "mixed" | "partial") => 0.5,
            _ => 0.5,
        };
        let recency_decay = match hit.recorded_at.as_deref().and_then(parse_timestamp_epoch) {
            Some(epoch) => {
                let age_secs = (now - epoch).max(0) as f64;
                let age_days = age_secs / 86_400.0;
                (-age_days / 30.0).exp().clamp(0.0, 1.0)
            }
            None => 0.0,
        };
        let score =
            0.4 * family_match + 0.2 * recency_decay + 0.2 * outcome_weight + 0.4 * bm25_rel;
        let (license, allowed_use) = match hit
            .source_id
            .as_deref()
            .and_then(|sid| source_meta.get(sid))
        {
            Some((license, allowed_use)) => (license.clone(), allowed_use.clone()),
            None => (None, Vec::new()),
        };
        results.push(QueryResultItem {
            kind: hit.kind.to_string(),
            id: hit.id,
            trajectory_id: hit.trajectory_id,
            idx: hit.idx,
            score,
            components: QueryComponents {
                bm25_rel,
                family_match,
                outcome_weight,
                recency_decay,
            },
            snippet: hit.snippet,
            source_id: hit.source_id,
            license,
            allowed_use,
        });
    }
    results.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.id.cmp(&b.id)));
    results.truncate(bounded);
    Ok(results)
}

fn parse_hit(
    kind: &'static str,
    row: &Value,
    id: Option<String>,
    explicit_trajectory: Option<String>,
) -> Option<RawHit> {
    let raw_bm25 = row.get("score").and_then(Value::as_f64).unwrap_or(0.0);
    let id = id.or_else(|| row.get("id").and_then(Value::as_str).map(str::to_string))?;
    let text_field = if kind == "step" {
        row.get("text_snippet")
    } else {
        row.get("instruction_snippet")
            .or_else(|| row.get("text_snippet"))
    };
    let trajectory_id = explicit_trajectory.or_else(|| {
        if kind == "step" {
            row.get("trajectory_id")
                .and_then(Value::as_str)
                .map(str::to_string)
        } else {
            Some(id.clone())
        }
    });
    let idx = row.get("idx").and_then(Value::as_u64).map(|v| v as u32);
    Some(RawHit {
        kind,
        id,
        trajectory_id,
        idx,
        raw_bm25,
        snippet: text_field
            .and_then(Value::as_str)
            .map(|s| s.chars().take(500).collect()),
        source_id: row
            .get("source_id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        outcome: row
            .get("outcome")
            .and_then(Value::as_str)
            .map(str::to_string),
        recorded_at: row
            .get("recorded_at")
            .and_then(Value::as_str)
            .map(str::to_string),
        project: row
            .get("project")
            .and_then(Value::as_str)
            .map(str::to_string),
        task_id: row
            .get("task_id")
            .and_then(Value::as_str)
            .map(str::to_string),
    })
}

fn load_trajectory_meta(client: &ArcadedbClient, rid: &str) -> Option<Value> {
    if !crate::util::is_valid_rid(rid) {
        return None;
    }
    let sql = format!(
        "SELECT outcome, source_id, recorded_at, project, task_id FROM Trajectory WHERE @rid = {rid} LIMIT 1"
    );
    client
        .query(&sql, None, client.health_ms())
        .ok()
        .and_then(|value| result_rows(&value).into_iter().next())
}

fn load_source_meta(
    client: &ArcadedbClient,
    source_ids: &BTreeSet<String>,
) -> BTreeMap<String, (Option<String>, Vec<String>)> {
    let mut out = BTreeMap::new();
    for source_id in source_ids {
        let value = client.query(
            "SELECT license, allowed_use FROM Source WHERE name = :name LIMIT 1",
            Some(json!({"name": source_id})),
            client.query_ms(),
        );
        let Ok(value) = value else {
            continue;
        };
        let Some(row) = result_rows(&value).into_iter().next() else {
            continue;
        };
        let license = row
            .get("license")
            .and_then(Value::as_str)
            .map(str::to_string);
        let allowed_use = row
            .get("allowed_use")
            .and_then(Value::as_str)
            .map(parse_allowed_use)
            .unwrap_or_default();
        out.insert(source_id.clone(), (license, allowed_use));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::format_rfc3339;

    #[test]
    fn parse_hit_maps_step_and_trajectory_rows() {
        let row = json!({
            "rid": "#5:1",
            "trajectory_id": "#4:1",
            "idx": 2,
            "text_snippet": "fix flaky test",
            "score": 3.5,
            "source_id": "AgentTrove",
            "outcome": "success",
            "recorded_at": format_rfc3339(unix_now_secs()),
            "project": "demo",
            "task_id": "task-a"
        });
        let hit = parse_hit("step", &row, row_rid(&row), None).expect("hit");
        assert_eq!(hit.kind, "step");
        assert_eq!(hit.id, "#5:1");
        assert_eq!(hit.idx, Some(2));
        assert_eq!(hit.source_id.as_deref(), Some("AgentTrove"));
        assert_eq!(hit.trajectory_id.as_deref(), Some("#4:1"));
    }

    #[test]
    fn empty_query_is_rejected() {
        let settings = umr_core::registry::ArcadedbSettings {
            enabled: true,
            password_ref: umr_core::secret::SecretRef::new(
                umr_core::secret::SecretStore::Environment,
                "UNSET_TEST_PASSWORD",
            ),
            ..umr_core::registry::ArcadedbSettings::default()
        };
        let secrets = umr_secrets::InMemorySecretStore::new();
        let err = query_memory(&settings, &secrets, "   ", 10).unwrap_err();
        assert!(matches!(err, MemoryError::Validation(_)));
    }
}
