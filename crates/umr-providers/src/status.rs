//! Read-only telemetry for local OpenAI-compatible inference servers.
//!
//! Local servers (llama.cpp, mlx_lm, oMLX, …) expose a `/v1/status` endpoint
//! with server stats. This module fetches that endpoint and parses the response
//! into a structured [`ServerStats`].
//!
//! Like [`crate::health`] and [`crate::discovery`], the transport is
//! abstracted behind a [`StatusConnector`] trait: the pure parse/normalize
//! logic never touches the network, so it is fully unit-testable. Tests inject
//! a deterministic fake connector, while a real connector (see `crate::http`)
//! performs the actual GET.

use serde::{Deserialize, Serialize};

/// Result type for status/telemetry operations.
pub type StatusResult<T> = Result<T, StatusError>;

/// Server telemetry parsed from a server's `/v1/status` response.
///
/// Different servers report different subsets of fields, so every derived
/// scalar is optional and defaults to `None` (and `loaded_models` to empty)
/// via `#[serde(default)]`. [`ServerStats::raw`] preserves the untouched
/// response for callers that need information this slice does not model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ServerStats {
    /// Number of models the server reports serving.
    pub model_count: usize,
    /// Model ids the server reports serving.
    pub loaded_models: Vec<String>,
    /// Tokens queued/busy for computation, when reported.
    pub busy_tokens: Option<u64>,
    /// CPU utilization string, when reported.
    pub cpu_info: Option<String>,
    /// Memory currently used (bytes), when reported.
    pub memory_used: Option<u64>,
    /// Total memory (bytes), when reported.
    pub memory_total: Option<u64>,
    /// Time spent loading the current model (ms), when reported.
    pub load_duration_ms: Option<f64>,
    /// The untouched `/v1/status` JSON, preserved verbatim.
    pub raw: serde_json::Value,
}

impl Default for ServerStats {
    fn default() -> Self {
        ServerStats {
            model_count: 0,
            loaded_models: Vec::new(),
            busy_tokens: None,
            cpu_info: None,
            memory_used: None,
            memory_total: None,
            load_duration_ms: None,
            raw: serde_json::Value::Null,
        }
    }
}

/// Transport-level abstraction for fetching a server's `/v1/status` body.
///
/// Mirrors [`crate::discovery::V1ModelsConnector`] and [`crate::health::ProbeConnector`]:
/// the real connector talks to a server, while tests inject a deterministic
/// fake.
pub trait StatusConnector: Send + Sync {
    /// Return the raw `/v1/status` response body for the configured base URL.
    fn fetch_status(&self) -> StatusResult<String>;
}

/// Parse a raw `/v1/status` response body into a [`ServerStats`].
///
/// Pure and side-effect free: rejects any body whose top-level shape is not a
/// JSON object (mapped to [`StatusError::Parse`]). Derived scalars are
/// best-effort and stay `None` when the server omits them.
pub fn parse_status(body: &str) -> StatusResult<ServerStats> {
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|e| StatusError::Parse(e.to_string()))?;

    if !value.is_object() {
        return Err(StatusError::Parse(
            "/v1/status body must be a JSON object".to_string(),
        ));
    }

    let mut stats = ServerStats {
        raw: value.clone(),
        ..ServerStats::default()
    };

    stats.model_count = count_models(&value);
    stats.loaded_models = collect_models(&value);
    stats.busy_tokens = extract_busy_tokens(&value);
    stats.cpu_info = extract_string(&value, &["cpu_info"]);
    stats.memory_used = extract_u64(&value, &["memory", "used_total"]);
    stats.memory_total = extract_u64(&value, &["memory", "total"]);
    stats.load_duration_ms = extract_f64(&value, &["load_duration_ms"]);

    Ok(stats)
}

/// Fetch a server's `/v1/status` body and parse it into [`ServerStats`].
pub fn fetch_stats(url: &str, connector: &dyn StatusConnector) -> StatusResult<ServerStats> {
    let _ = url;
    let body = connector.fetch_status()?;
    parse_status(&body)
}

/// Fetch and parse `/v1/status` for every server in `urls`, skipping any that
/// error.
///
/// Returns only the servers that parsed successfully; a single unreachable
/// server never aborts the fan-out. The returned list is not ordered by input.
pub fn fetch_all(urls: &[&str], connector: &dyn StatusConnector) -> Vec<ServerStats> {
    urls.iter()
        .filter_map(|_| fetch_stats("", connector).ok())
        .collect()
}

/// Count the number of models reported in a `/v1/status` body.
fn count_models(value: &serde_json::Value) -> usize {
    extract_models(value).len()
}

/// Collect the model ids reported in a `/v1/status` body.
///
/// Each entry may carry its id under `id`, `model`, or `model_id`. Entries that
/// carry none of these are skipped.
fn collect_models(value: &serde_json::Value) -> Vec<String> {
    extract_models(value)
}

/// Extract the model-id candidates from a `/v1/status` body's `models` array.
fn extract_models(value: &serde_json::Value) -> Vec<String> {
    let models = match value.get("models") {
        Some(serde_json::Value::Array(items)) => items,
        _ => return Vec::new(),
    };

    models
        .iter()
        .filter_map(|entry| {
            entry
                .get("id")
                .or_else(|| entry.get("model"))
                .or_else(|| entry.get("model_id"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
        })
        .collect()
}

/// Extract `busy_tokens`: a top-level `busy_tokens` number, or the first
/// `compute_*` field under `timings` when present.
fn extract_busy_tokens(value: &serde_json::Value) -> Option<u64> {
    if let Some(t) = extract_u64(value, &["busy_tokens"]) {
        return Some(t);
    }

    let timings = value.get("timings")?;
    if let serde_json::Value::Object(map) = timings {
        let mut keys: Vec<&String> = map.keys().filter(|k| k.starts_with("compute_")).collect();
        keys.sort();
        for k in keys {
            if let Some(n) = map.get(k).and_then(|v| v.as_u64()) {
                return Some(n);
            }
        }
    }

    None
}

/// Fetch a string at the given nested key path, if every segment exists.
fn extract_string(value: &serde_json::Value, path: &[&str]) -> Option<String> {
    let mut cur = value;
    for seg in path {
        cur = cur.get(*seg)?;
    }
    cur.as_str().map(str::to_string)
}

/// Fetch an unsigned integer at the given nested key path, if every segment
/// exists.
fn extract_u64(value: &serde_json::Value, path: &[&str]) -> Option<u64> {
    let mut cur = value;
    for seg in path {
        cur = cur.get(*seg)?;
    }
    cur.as_u64()
}

/// Fetch a float at the given nested key path, if every segment exists.
fn extract_f64(value: &serde_json::Value, path: &[&str]) -> Option<f64> {
    let mut cur = value;
    for seg in path {
        cur = cur.get(*seg)?;
    }
    cur.as_f64()
}

/// Errors returned by status/telemetry operations.
#[derive(Debug, Clone, thiserror::Error)]
pub enum StatusError {
    /// The `/v1/status` body could not be parsed into the expected shape.
    #[error("failed to parse /v1/status response: {0}")]
    Parse(String),
    /// The server could not be reached or did not return a valid body.
    #[error("failed to fetch /v1/status response: {0}")]
    Request(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic fake connector for offline tests (no network).
    struct FakeConnector {
        result: StatusResult<String>,
    }

    impl StatusConnector for FakeConnector {
        fn fetch_status(&self) -> StatusResult<String> {
            self.result.clone()
        }
    }

    const LLAMA_CPP_STATUS: &str = r#"{
        "models": [
            {"id": "Ornith-1.5-35B-A3B-MLX-4bit", "model": "Ornith-1.5-35B-A3B-MLX-4bit"},
            {"id": "llama-3.1-8b", "model_id": "llama-3.1-8b"},
            {"id": "gpt-4o"}
        ],
        "busy_tokens": 128,
        "timings": {
            "compute_cpu": 0,
            "prompt_n": 3,
            "prompt_ms": 12.5
        },
        "cpu_info": "Apple M2",
        "memory": {
            "used_total": 8589934592,
            "total": 17179869184
        },
        "load_duration_ms": 2345.6
    }"#;

    const PARTIAL_STATUS: &str = r#"{
        "models": [{"id": "solo-model"}]
    }"#;

    const EMPTY_MODELS_STATUS: &str = r#"{
        "models": []
    }"#;

    #[test]
    fn parse_llama_cpp_status_reads_all_fields() {
        let stats = parse_status(LLAMA_CPP_STATUS).expect("valid status should parse");
        assert_eq!(stats.model_count, 3);
        assert_eq!(
            stats.loaded_models,
            vec!["Ornith-1.5-35B-A3B-MLX-4bit", "llama-3.1-8b", "gpt-4o"]
        );
        assert_eq!(stats.busy_tokens, Some(128));
        assert_eq!(stats.cpu_info.as_deref(), Some("Apple M2"));
        assert_eq!(stats.memory_used, Some(8589934592));
        assert_eq!(stats.memory_total, Some(17179869184));
        assert_eq!(stats.load_duration_ms, Some(2345.6));
    }

    #[test]
    fn busy_tokens_falls_back_to_timings_compute_fields() {
        let body = r#"{
            "timings": {
                "compute_cpu": 7,
                "prompt_n": 1
            }
        }"#;
        let stats = parse_status(body).expect("valid status should parse");
        assert_eq!(stats.busy_tokens, Some(7));
    }

    #[test]
    fn partial_status_leaves_scalars_none() {
        let stats = parse_status(PARTIAL_STATUS).expect("partial status should parse");
        assert_eq!(stats.model_count, 1);
        assert_eq!(stats.loaded_models, vec!["solo-model".to_string()]);
        assert_eq!(stats.busy_tokens, None);
        assert_eq!(stats.cpu_info, None);
        assert_eq!(stats.memory_used, None);
        assert_eq!(stats.memory_total, None);
        assert_eq!(stats.load_duration_ms, None);
    }

    #[test]
    fn empty_models_array_yields_no_models() {
        let stats = parse_status(EMPTY_MODELS_STATUS).expect("empty models should parse");
        assert_eq!(stats.model_count, 0);
        assert!(stats.loaded_models.is_empty());
    }

    #[test]
    fn parse_rejects_non_object_body() {
        let err = parse_status(r#"[1,2,3]"#).expect_err("array body should fail");
        assert!(matches!(err, StatusError::Parse(_)));

        let err = parse_status(r#""just a string""#).expect_err("string body should fail");
        assert!(matches!(err, StatusError::Parse(_)));
    }

    #[test]
    fn raw_preserves_original_json() {
        let stats = parse_status(PARTIAL_STATUS).expect("partial status should parse");
        assert_eq!(
            stats.raw,
            serde_json::from_str::<serde_json::Value>(PARTIAL_STATUS).unwrap(),
        );
    }

    #[test]
    fn fetch_stats_end_to_end_via_fake_connector() {
        let connector = FakeConnector {
            result: Ok(LLAMA_CPP_STATUS.to_string()),
        };
        let stats = fetch_stats("http://localhost:8000", &connector).unwrap();
        assert_eq!(stats.model_count, 3);
        assert_eq!(stats.memory_used, Some(8589934592));
    }

    #[test]
    fn fetch_all_skips_erroring_servers() {
        let connector = FakeConnector {
            result: Err(StatusError::Request("connection refused".into())),
        };
        let stats = fetch_all(&["http://localhost:8000"], &connector);
        assert!(stats.is_empty());
    }

    #[test]
    fn fetch_all_fans_out_and_ignores_failures() {
        let connector = FakeConnector {
            result: Ok(PARTIAL_STATUS.to_string()),
        };
        let stats = fetch_all(
            &["http://localhost:8000", "http://localhost:8080"],
            &connector,
        );
        assert_eq!(stats.len(), 2);
        assert_eq!(stats[0].model_count, 1);
        assert_eq!(stats[1].model_count, 1);
    }

    #[test]
    fn parse_rejects_parse_error_from_body() {
        let err = parse_status("not json at all").expect_err("malformed body should fail");
        assert!(matches!(err, StatusError::Parse(_)));
    }
}
