//! Unified per-server status report for local OpenAI-compatible inference servers.
//!
//! This slice composes the two prior local-server slices into one report:
//!
//! * [`discovery`] answers *what* a server serves via its `/v1/models` endpoint.
//! * [`status`] answers *how* the server is running via its `/v1/status`
//!   endpoint (the "monitor local servers" half of the feature, spec §M2).
//!
//! [`LocalServerStatus`] merges both into a single struct. Like the modules it
//! builds on, the transport is abstracted behind the [`V1ModelsConnector`] and
//! [`StatusConnector`] traits so the pure merge logic never touches the
//! network: tests inject deterministic fake connectors.
//!
//! ## Graceful status handling
//!
//! `discover_with_status` treats the two endpoints asymmetrically by design:
//!
//! * A `/v1/models` failure is a hard error — without the model list there is
//!   no server to report, so it surfaces as [`LocalStatusError::Models`].
//! * A `/v1/status` failure is swallowed — a server that exposes `/v1/models`
//!   but not `/v1/status` is still useful, so we report the models with
//!   [`LocalServerStatus::stats`] set to `None` rather than aborting.
//!
//! This keeps monitoring resilient: one missing telemetry endpoint never hides
//! an otherwise-discoverable server.

use serde::{Deserialize, Serialize};

use crate::discovery::{
    discover_local_servers, DiscoveryError, LocalModel, LocalServer, V1ModelsConnector,
};
use crate::status::{fetch_stats, parse_status, ServerStats, StatusConnector, StatusError};

/// A unified report for a single local server: what it serves plus (when
/// available) its live telemetry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LocalServerStatus {
    /// Base URL the server was reported at.
    pub url: String,
    /// Models reported by the server's `/v1/models` endpoint.
    pub models: Vec<LocalModel>,
    /// Live telemetry from `/v1/status`, when the server exposed it. `None`
    /// when the status endpoint was unreachable or unsupported.
    pub stats: Option<ServerStats>,
    /// Number of models the server is serving.
    ///
    /// Prefers the telemetry-reported `ServerStats::model_count` (authoritative
    /// for what the server is actually running); falls back to the number of
    /// models in the `/v1/models` list when no stats are available.
    pub model_count: usize,
}

/// Errors returned by unified local-server status operations.
///
/// Wraps the discovery and status errors so callers of this slice see a single
/// error type. A [`LocalStatusError::Models`] is a hard failure (the server
/// could not be discovered); a [`LocalStatusError::Status`] would only appear
/// if status were treated as mandatory — this slice treats it as optional.
#[derive(Debug, Clone, thiserror::Error)]
pub enum LocalStatusError {
    /// The `/v1/models` endpoint could not be fetched or parsed.
    #[error("failed to query /v1/models: {0}")]
    Models(#[from] DiscoveryError),
    /// The `/v1/status` endpoint could not be fetched or parsed.
    #[error("failed to query /v1/status: {0}")]
    Status(#[from] StatusError),
}

/// Build a unified [`LocalServerStatus`] from an already-discovered server and
/// optional telemetry.
///
/// Pure and side-effect free (no I/O): `model_count` is `stats.model_count`
/// when stats are present, otherwise it falls back to the number of models in
/// the discovered server.
pub fn build_local_server_status(
    url: &str,
    models: &LocalServer,
    stats: Option<&ServerStats>,
) -> LocalServerStatus {
    let model_count = stats
        .map(|s| s.model_count)
        .unwrap_or_else(|| models.models.len());

    LocalServerStatus {
        url: url.to_string(),
        models: models.models.clone(),
        stats: stats.cloned(),
        model_count,
    }
}

/// A pair of connectors used to fetch both endpoints of a single server.
///
/// A convenience handle so a single call can reach both `/v1/models` and
/// `/v1/status`; [`LocalServerConnectors::discover_with_status`] delegates to
/// [`discover_with_status`].
pub struct LocalServerConnectors<'a> {
    /// Fetches the server's `/v1/models` body.
    pub models: &'a dyn V1ModelsConnector,
    /// Fetches the server's `/v1/status` body.
    pub status: &'a dyn StatusConnector,
}

impl<'a> LocalServerConnectors<'a> {
    /// Discover this server's unified status using both connectors.
    pub fn discover_with_status(&self, url: &str) -> Result<LocalServerStatus, LocalStatusError> {
        discover_with_status(url, self.models, self.status)
    }
}

/// Discover a single server's unified status by fetching `/v1/models` and
/// `/v1/status` and merging them.
///
/// A `/v1/models` failure surfaces as [`LocalStatusError::Models`]; a
/// `/v1/status` failure is swallowed and reported as [`LocalServerStatus::stats`]
/// of `None` (see the module-level note on graceful status handling).
pub fn discover_with_status(
    url: &str,
    models_conn: &dyn V1ModelsConnector,
    status_conn: &dyn StatusConnector,
) -> Result<LocalServerStatus, LocalStatusError> {
    // `?` converts `DiscoveryError` -> `LocalStatusError::Models` via `#[from]`.
    let server = discover_local_servers(url, models_conn)?;
    // Optional: a missing/errored telemetry endpoint degrades gracefully.
    let stats = fetch_stats(url, status_conn).ok();
    Ok(build_local_server_status(url, &server, stats.as_ref()))
}

/// Discover the unified status of every server in `urls`, skipping any that
/// error.
///
/// Returns only the servers that were discovered successfully; a single
/// unreachable server (or one that failed discovery) never aborts the fan-out.
/// This mirrors [`crate::discovery::discover_servers`] and
/// [`crate::status::fetch_all`].
pub fn discover_local_statuses(
    urls: &[&str],
    models_conn: &dyn V1ModelsConnector,
    status_conn: &dyn StatusConnector,
) -> Vec<LocalServerStatus> {
    urls.iter()
        .filter_map(|url| discover_with_status(url, models_conn, status_conn).ok())
        .collect()
}

/// Parse a `/v1/status` body into [`ServerStats`], re-exported for callers that
/// want the raw parse without a connector.
pub fn parse_local_status(body: &str) -> Result<ServerStats, StatusError> {
    parse_status(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::DiscoveryResult;
    use crate::discovery::{detect_quantization, parse_v1_models};

    const VALID_LIST: &str = r#"{
        "object": "list",
        "data": [
            {"id": "Ornith-1.5-35B-A3B-MLX-4bit", "object": "model", "owned_by": "mlx"},
            {"id": "gpt-4o", "object": "model", "owned_by": "openai"}
        ]
    }"#;

    const VALID_STATUS: &str = r#"{
        "models": [
            {"id": "Ornith-1.5-35B-A3B-MLX-4bit"},
            {"id": "llama-3.1-8b"}
        ],
        "busy_tokens": 64,
        "cpu_info": "Apple M2",
        "memory": {"used_total": 4294967296, "total": 8589934592}
    }"#;

    struct FakeModels {
        result: DiscoveryResult<String>,
    }

    impl V1ModelsConnector for FakeModels {
        fn fetch_model_list(&self) -> DiscoveryResult<String> {
            self.result.clone()
        }
    }

    struct FakeStatus {
        result: Result<String, StatusError>,
    }

    impl StatusConnector for FakeStatus {
        fn fetch_status(&self) -> Result<String, StatusError> {
            self.result.clone()
        }
    }

    /// Build a [`LocalServer`] from `VALID_LIST`.
    fn server_from_list(url: &str) -> LocalServer {
        LocalServer {
            url: url.to_string(),
            models: parse_v1_models(VALID_LIST)
                .unwrap()
                .data
                .into_iter()
                .map(|m| {
                    let quantization = detect_quantization(&m.id);
                    LocalModel {
                        id: m.id,
                        owned_by: m.owned_by,
                        quantization,
                    }
                })
                .collect(),
        }
    }

    #[test]
    fn build_merges_models_and_stats_uses_stats_model_count() {
        // The model list reports 2 models, but telemetry reports model_count 3:
        // the stats value must win.
        let server = server_from_list("http://localhost:8000");
        assert_eq!(server.models.len(), 2);

        let mut stats = parse_status(VALID_STATUS).unwrap();
        assert_eq!(stats.model_count, 2);
        stats.model_count = 5; // artificial, differs from list length

        let status = build_local_server_status("http://localhost:8000", &server, Some(&stats));
        assert_eq!(status.model_count, 5);
        assert_eq!(status.models.len(), 2);
        assert_eq!(status.url, "http://localhost:8000");
        assert_eq!(status.models[0].quantization.as_deref(), Some("4bit"));
    }

    #[test]
    fn build_with_no_stats_falls_back_to_model_list_len() {
        let server = server_from_list("http://localhost:8000");
        let status = build_local_server_status("http://localhost:8000", &server, None);
        assert_eq!(status.stats, None);
        assert_eq!(status.model_count, 2);
    }

    #[test]
    fn discover_with_status_merges_both_endpoints() {
        let models = FakeModels {
            result: Ok(VALID_LIST.to_string()),
        };
        let status = FakeStatus {
            result: Ok(VALID_STATUS.to_string()),
        };
        let report = discover_with_status("http://localhost:8000", &models, &status).unwrap();
        assert_eq!(report.url, "http://localhost:8000");
        assert_eq!(report.models.len(), 2);
        assert_eq!(report.models[0].quantization.as_deref(), Some("4bit"));
        assert_eq!(
            report.stats.expect("stats should be present").model_count,
            2
        );
        assert_eq!(report.model_count, 2);
    }

    #[test]
    fn discover_with_status_maps_models_error() {
        let models = FakeModels {
            result: Err(DiscoveryError::Request("connection refused".into())),
        };
        let status = FakeStatus {
            result: Ok(VALID_STATUS.to_string()),
        };
        let err = discover_with_status("http://localhost:8000", &models, &status).unwrap_err();
        assert!(matches!(err, LocalStatusError::Models(_)));
    }

    #[test]
    fn discover_with_status_gracefully_drops_status_errors() {
        // Documented choice: a status failure does NOT abort discovery; the
        // report still carries the models with stats: None.
        let models = FakeModels {
            result: Ok(VALID_LIST.to_string()),
        };
        let status = FakeStatus {
            result: Err(StatusError::Request("telemetry down".into())),
        };
        let report = discover_with_status("http://localhost:8000", &models, &status).unwrap();
        assert_eq!(report.models.len(), 2);
        assert_eq!(report.stats, None);
        assert_eq!(report.model_count, 2);
    }

    #[test]
    fn local_server_connectors_struct_delegates() {
        let models = FakeModels {
            result: Ok(VALID_LIST.to_string()),
        };
        let status = FakeStatus {
            result: Ok(VALID_STATUS.to_string()),
        };
        let connectors = LocalServerConnectors {
            models: &models,
            status: &status,
        };
        let report = connectors
            .discover_with_status("http://localhost:8000")
            .unwrap();
        assert_eq!(report.models.len(), 2);
        assert!(report.stats.is_some());
    }

    #[test]
    fn discover_local_statuses_fans_out_over_multiple_urls() {
        // A connector returning a valid body for every URL: both servers are
        // discovered and merged (fan-out).
        let models = FakeModels {
            result: Ok(VALID_LIST.to_string()),
        };
        let status = FakeStatus {
            result: Ok(VALID_STATUS.to_string()),
        };

        let reports = discover_local_statuses(
            &["http://localhost:8000", "http://localhost:8080"],
            &models,
            &status,
        );
        assert_eq!(reports.len(), 2);
        assert_eq!(reports[0].url, "http://localhost:8000");
        assert_eq!(reports[1].url, "http://localhost:8080");
        assert_eq!(reports[0].models.len(), 2);
        assert!(reports[0].stats.is_some());
    }

    #[test]
    fn discover_local_statuses_skips_erroring_servers() {
        // A models connector that errors for every URL: all servers are skipped,
        // so the fan-out yields nothing (a single broken server never aborts).
        let models = FakeModels {
            result: Err(DiscoveryError::Request("connection refused".into())),
        };
        let status = FakeStatus {
            result: Ok(VALID_STATUS.to_string()),
        };

        let reports = discover_local_statuses(
            &["http://localhost:8000", "http://localhost:8080"],
            &models,
            &status,
        );
        assert!(reports.is_empty());
    }

    #[test]
    fn parse_local_status_rejects_non_object() {
        let err = parse_local_status(r#"[1,2,3]"#).expect_err("array body should fail");
        assert!(matches!(err, StatusError::Parse(_)));
    }
}
