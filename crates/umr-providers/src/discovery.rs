//! Read-only discovery of local OpenAI-compatible inference servers.
//!
//! Local servers (oMLX, llama.cpp, mlx_lm, …) expose the OpenAI
//! `/v1/models` endpoint. This module discovers them by querying that endpoint
//! and parsing the response into structured [`LocalServer`] results.
//!
//! Like [`crate::health`], the transport is abstracted behind a [`V1ModelsConnector`]
//! trait: the pure parse/normalize logic never touches the network, so it is
//! fully unit-testable. Tests inject a deterministic fake connector, while a
//! real connector (see `crate::http`) performs the actual GET.

use serde::{Deserialize, Serialize};
use std::collections::HashSet;

use umr_core::provider::ProviderKind;
use umr_core::registry::Registry;

/// Result type for discovery operations.
pub type DiscoveryResult<T> = Result<T, DiscoveryError>;

/// A model as reported by an OpenAI-compatible `/v1/models` response, with the
/// best-effort quantization label captured from its id (or `owned_by`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalModel {
    /// Model id, e.g. `Ornith-1.5-35B-A3B-MLX-4bit`.
    pub id: String,
    /// Who owns/serves the model, if the server reported it.
    #[serde(default)]
    pub owned_by: Option<String>,
    /// Detected quantization label (e.g. `4bit`, `q8`, `bf16`), or `None`.
    #[serde(default)]
    pub quantization: Option<String>,
}

/// A discovered local server and the models it serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalServer {
    /// Base URL the server was discovered at.
    pub url: String,
    /// Models reported by the server's `/v1/models` endpoint.
    pub models: Vec<LocalModel>,
}

/// A raw OpenAI `/v1/models` entry.
///
/// `object` and `owned_by` are optional because not all local servers populate
/// them, but `data` must be present on the top-level response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenAIModel {
    /// Model id.
    pub id: String,
    /// Object type, e.g. `model`. Defaults to `""` when omitted.
    #[serde(default)]
    pub object: String,
    /// Owner/sender of the model, when reported.
    #[serde(default)]
    pub owned_by: Option<String>,
}

/// Top-level shape of an OpenAI `/v1/models` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct V1ModelsResponse {
    /// Object type, e.g. `list`. Defaults to `""` when omitted.
    #[serde(default)]
    pub object: String,
    /// The list of models.
    pub data: Vec<OpenAIModel>,
}

/// Transport-level abstraction for fetching a server's `/v1/models` body.
///
/// Mirrors [`crate::health::ProbeConnector`]: the real connector talks to a
/// server, while tests inject a deterministic fake.
pub trait V1ModelsConnector: Send + Sync {
    /// Return the raw `/v1/models` response body for the configured base URL.
    fn fetch_model_list(&self) -> DiscoveryResult<String>;
}

/// Quantization token -> canonical label. Ordered most-specific first so a
/// general token (e.g. `q4`) cannot shadow a more specific one (e.g. `oQ4e`).
const QUANT_PATTERNS: &[(&str, &str)] = &[
    ("oq4e", "oQ4e"),
    ("it4", "it4"),
    ("4bit", "4bit"),
    ("q4", "q4"),
    ("q8", "q8"),
    ("bf16", "bf16"),
    ("fp16", "fp16"),
];

/// Best-effort quantization detection from a model id.
///
/// Scans the lowercased id for a known quantization token and returns its
/// canonical label, or `None` when the id carries no such token.
pub fn detect_quantization(id: &str) -> Option<String> {
    let lower = id.to_lowercase();
    QUANT_PATTERNS
        .iter()
        .find(|(token, _)| lower.contains(token))
        .map(|(_, label)| label.to_string())
}

/// Parse a raw `/v1/models` response body into a [`V1ModelsResponse`].
///
/// Pure and side-effect free: rejects any body whose top-level shape is not an
/// object carrying a `data` array (mapped to [`DiscoveryError::Parse`]).
pub fn parse_v1_models(body: &str) -> DiscoveryResult<V1ModelsResponse> {
    serde_json::from_str(body).map_err(|e| DiscoveryError::Parse(e.to_string()))
}

/// Normalize a raw body into a [`LocalServer`], capturing quantization.
fn normalize(url: &str, response: V1ModelsResponse) -> LocalServer {
    LocalServer {
        url: url.to_string(),
        models: response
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

/// Discover and normalize a single server from `url`.
pub fn discover_local_servers(
    url: &str,
    connector: &dyn V1ModelsConnector,
) -> DiscoveryResult<LocalServer> {
    let body = connector.fetch_model_list()?;
    let response = parse_v1_models(&body)?;
    Ok(normalize(url, response))
}

/// Discover every server in `urls`, skipping any that error.
///
/// Returns only the servers that parsed successfully; failures are silently
/// dropped so a single unreachable server never aborts discovery.
pub fn discover_servers(urls: &[&str], connector: &dyn V1ModelsConnector) -> Vec<LocalServer> {
    urls.iter()
        .filter_map(|url| discover_local_servers(url, connector).ok())
        .collect()
}

/// What has drifted between a local server and the registry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalDrift {
    /// The server URL that was polled.
    pub url: String,
    /// Model ids the server serves that are NOT in the registry (can be imported).
    pub added: Vec<String>,
    /// Model ids the registry declares for this server that the server no longer serves.
    pub removed: Vec<String>,
}

/// The set of model ids the registry declares for a polled server at `url`.
///
/// Local providers are keyed in the registry by their discovery URL and each
/// deployment references that same URL via [`Deployment::provider`], so the
/// conceptual per-server model set is the union of `model_id` values across
/// the server's [`ProviderKind::Local`] deployments.
fn registry_models_for_url(registry: &Registry, url: &str) -> HashSet<String> {
    let mut ids = HashSet::new();
    for dep in registry.deployments.values() {
        if dep.provider != url {
            continue;
        }
        if let Some(provider) = registry.providers.get(&dep.provider) {
            if provider.kind == ProviderKind::Local {
                ids.insert(dep.model_id.clone());
            }
        }
    }
    ids
}

/// Diff a polled server's served models against the registry's declared set.
///
/// `added` keeps the server's model order (de-duplicated); `removed` is sorted
/// so the result is deterministic regardless of the registry's insertion order.
fn diff_models(served: &[String], declared: &HashSet<String>) -> (Vec<String>, Vec<String>) {
    let mut added = Vec::new();
    let mut seen = HashSet::new();
    for id in served {
        if declared.contains(id) || !seen.insert(id.clone()) {
            continue;
        }
        added.push(id.clone());
    }
    let mut removed: Vec<String> = declared
        .iter()
        .filter(|id| !served.contains(*id))
        .cloned()
        .collect();
    removed.sort();
    (added, removed)
}

/// Poll `urls` and diff each server's current `/v1/models` against `registry`.
///
/// Uses `discover_servers` (so a real connector talks the network); a URL the
/// connector cannot reach contributes no drift (skipped), matching the existing
/// CLI behaviour where one dead server never aborts the command. Results are
/// returned in input URL order.
pub fn poll_local_drift(
    urls: &[&str],
    connector: &dyn V1ModelsConnector,
    registry: &Registry,
) -> Vec<LocalDrift> {
    let servers = discover_servers(urls, connector);
    servers
        .into_iter()
        .map(|server| {
            let served: Vec<String> = server.models.iter().map(|m| m.id.clone()).collect();
            let declared = registry_models_for_url(registry, &server.url);
            let (added, removed) = diff_models(&served, &declared);
            LocalDrift {
                url: server.url,
                added,
                removed,
            }
        })
        .collect()
}

/// Summarise a set of [`LocalDrift`] values as `(added_total, removed_total)`.
///
/// Handy for callers and tests that only care about the aggregate counts.
pub fn drift_summary(drift: &[LocalDrift]) -> (usize, usize) {
    let added: usize = drift.iter().map(|d| d.added.len()).sum();
    let removed: usize = drift.iter().map(|d| d.removed.len()).sum();
    (added, removed)
}

/// Errors returned by discovery operations.
#[derive(Debug, Clone, thiserror::Error)]
pub enum DiscoveryError {
    /// The `/v1/models` body could not be parsed into the expected shape.
    #[error("failed to parse /v1/models response: {0}")]
    Parse(String),
    /// The server could not be reached or did not return a valid body.
    #[error("failed to fetch model list: {0}")]
    Request(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic fake connector for offline tests (no network).
    struct FakeConnector {
        result: DiscoveryResult<String>,
    }

    impl V1ModelsConnector for FakeConnector {
        fn fetch_model_list(&self) -> DiscoveryResult<String> {
            self.result.clone()
        }
    }

    const VALID_LIST: &str = r#"{
        "object": "list",
        "data": [
            {"id": "Ornith-1.5-35B-A3B-MLX-4bit", "object": "model", "owned_by": "mlx"},
            {"id": "gpt-4o", "object": "model", "owned_by": "openai"}
        ]
    }"#;

    #[test]
    fn parse_valid_list_reads_ids_and_owners() {
        let resp = parse_v1_models(VALID_LIST).expect("valid list should parse");
        assert_eq!(resp.object, "list");
        assert_eq!(resp.data.len(), 2);
        assert_eq!(resp.data[0].id, "Ornith-1.5-35B-A3B-MLX-4bit");
        assert_eq!(resp.data[0].owned_by.as_deref(), Some("mlx"));
        assert_eq!(resp.data[1].id, "gpt-4o");
        assert_eq!(resp.data[1].owned_by.as_deref(), Some("openai"));
    }

    #[test]
    fn parse_captures_quantization_from_id() {
        let connector = FakeConnector {
            result: Ok(VALID_LIST.to_string()),
        };
        let server = discover_local_servers("http://localhost:8000", &connector).unwrap();
        assert_eq!(server.models[0].quantization.as_deref(), Some("4bit"));
        assert_eq!(server.models[1].quantization.as_deref(), None);
    }

    #[test]
    fn quantization_is_none_for_unquantified_id() {
        assert_eq!(detect_quantization("gpt-4o"), None);
        assert_eq!(detect_quantization("Llama-3-8B"), None);
    }

    #[test]
    fn quantization_detects_common_tokens() {
        assert_eq!(
            detect_quantization("model-oQ4e-quant").as_deref(),
            Some("oQ4e")
        );
        assert_eq!(
            detect_quantization("model-it4-quant").as_deref(),
            Some("it4")
        );
        assert_eq!(detect_quantization("model-q4_0").as_deref(), Some("q4"));
        assert_eq!(detect_quantization("model-q8_0").as_deref(), Some("q8"));
        assert_eq!(detect_quantization("model-bf16").as_deref(), Some("bf16"));
        assert_eq!(detect_quantization("model-fp16").as_deref(), Some("fp16"));
    }

    #[test]
    fn parse_rejects_missing_data() {
        let err = parse_v1_models(r#"{"object":"list"}"#).expect_err("missing data should fail");
        assert!(matches!(err, DiscoveryError::Parse(_)));
    }

    #[test]
    fn parse_rejects_wrong_shape() {
        // `data` present but not an array -> parse error.
        let err = parse_v1_models(r#"{"data":"nope"}"#).expect_err("wrong shape should fail");
        assert!(matches!(err, DiscoveryError::Parse(_)));

        // Top-level array instead of object -> parse error.
        let err = parse_v1_models(r#"[1,2,3]"#).expect_err("array body should fail");
        assert!(matches!(err, DiscoveryError::Parse(_)));
    }

    #[test]
    fn discover_local_servers_parses_and_normalizes() {
        let connector = FakeConnector {
            result: Ok(VALID_LIST.to_string()),
        };
        let server = discover_local_servers("http://localhost:8000", &connector).unwrap();
        assert_eq!(server.url, "http://localhost:8000");
        assert_eq!(server.models.len(), 2);
        assert_eq!(server.models[0].id, "Ornith-1.5-35B-A3B-MLX-4bit");
        assert_eq!(server.models[0].owned_by.as_deref(), Some("mlx"));
        assert_eq!(server.models[0].quantization.as_deref(), Some("4bit"));
        assert_eq!(server.models[1].quantization.as_deref(), None);
    }

    #[test]
    fn discover_servers_skips_erroring_servers() {
        let connector = FakeConnector {
            result: Err(DiscoveryError::Request("connection refused".into())),
        };
        let servers = discover_servers(&["http://localhost:8000"], &connector);
        assert!(servers.is_empty());
    }

    use crate::registry_import::import_local_servers;
    use umr_core::registry::Registry;

    /// A two-model `/v1/models` body used to seed a test registry.
    const TWO_MODELS: &str = r#"{
        "object": "list",
        "data": [
            {"id": "Ornith-1.5-35B-A3B-MLX-4bit", "owned_by": "mlx"},
            {"id": "Llama-3-8B", "owned_by": "meta"}
        ]
    }"#;

    /// Parse a body into a [`LocalServer`] at `url` (no network).
    fn server_at(url: &str, body: &str) -> LocalServer {
        let connector = FakeConnector {
            result: Ok(body.to_string()),
        };
        discover_local_servers(url, &connector).expect("valid body")
    }

    /// A registry pre-seeded with a single Local provider for `url`.
    fn registry_with(url: &str, body: &str) -> Registry {
        let server = server_at(url, body);
        let mut registry = Registry::new();
        import_local_servers(&mut registry, &[server]);
        registry
    }

    #[test]
    fn added_reports_model_not_in_registry() {
        // Registry declares `existing-model`; the server now serves it plus a
        // brand-new one, so only the new id is drift (nothing removed).
        let connector = FakeConnector {
            result: Ok(r#"{"object":"list","data":[
                    {"id":"existing-model"},
                    {"id":"brand-new-model"}
                ]}"#
            .into()),
        };
        let registry = registry_with(
            "http://localhost:8000",
            r#"{"object":"list","data":[{"id":"existing-model"}]}"#,
        );
        let drift = poll_local_drift(&["http://localhost:8000"], &connector, &registry);
        assert_eq!(drift.len(), 1);
        assert_eq!(drift[0].added, vec!["brand-new-model".to_string()]);
        assert!(drift[0].removed.is_empty());
    }

    #[test]
    fn removed_reports_model_no_longer_served() {
        // Registry declares both models; the server now serves only Ornith,
        // so Llama-3-8B has been removed.
        let connector = FakeConnector {
            result: Ok(r#"{"object":"list","data":[{"id":"Ornith-1.5-35B-A3B-MLX-4bit"}]}"#.into()),
        };
        let registry = registry_with("http://localhost:8000", TWO_MODELS);
        let drift = poll_local_drift(&["http://localhost:8000"], &connector, &registry);
        assert!(drift[0].added.is_empty());
        assert_eq!(drift[0].removed, vec!["Llama-3-8B".to_string()]);
    }

    #[test]
    fn no_false_drift_when_served_matches_registry() {
        let connector = FakeConnector {
            result: Ok(TWO_MODELS.to_string()),
        };
        let registry = registry_with("http://localhost:8000", TWO_MODELS);
        let drift = poll_local_drift(&["http://localhost:8000"], &connector, &registry);
        assert_eq!(drift.len(), 1);
        assert!(drift[0].added.is_empty());
        assert!(drift[0].removed.is_empty());
    }

    #[test]
    fn unreachable_url_contributes_no_drift() {
        let connector = FakeConnector {
            result: Err(DiscoveryError::Request("connection refused".into())),
        };
        let registry = registry_with("http://localhost:8000", TWO_MODELS);
        let drift = poll_local_drift(&["http://localhost:9999"], &connector, &registry);
        assert!(drift.is_empty());
    }

    #[test]
    fn results_preserve_input_url_order() {
        let connector = FakeConnector {
            result: Ok(r#"{"object":"list","data":[{"id":"x"}]}"#.into()),
        };
        let registry = Registry::new();
        let drift = poll_local_drift(&["http://a:8000", "http://b:8000"], &connector, &registry);
        assert_eq!(drift.len(), 2);
        assert_eq!(drift[0].url, "http://a:8000");
        assert_eq!(drift[1].url, "http://b:8000");
    }

    #[test]
    fn drift_summary_counts_added_and_removed() {
        let drift = vec![
            LocalDrift {
                url: "a".into(),
                added: vec!["1".into(), "2".into()],
                removed: vec!["3".into()],
            },
            LocalDrift {
                url: "b".into(),
                added: vec!["4".into()],
                removed: vec![],
            },
        ];
        assert_eq!(drift_summary(&drift), (3, 1));
    }

    #[test]
    fn empty_urls_yields_empty_drift() {
        let connector = FakeConnector {
            result: Ok(TWO_MODELS.to_string()),
        };
        let registry = Registry::new();
        assert!(poll_local_drift(&[], &connector, &registry).is_empty());
    }

    #[test]
    fn discover_servers_fans_out_and_ignores_failures() {
        // A connector that returns the same valid body for every URL: both
        // servers should be discovered.
        let connector = FakeConnector {
            result: Ok(VALID_LIST.to_string()),
        };
        let servers = discover_servers(
            &["http://localhost:8000", "http://localhost:8080"],
            &connector,
        );
        assert_eq!(servers.len(), 2);
        assert_eq!(servers[0].url, "http://localhost:8000");
        assert_eq!(servers[1].url, "http://localhost:8080");
    }
}
