//! OpenRouter analytics metadata cache + guarded query helper (OR-6.2).
//!
//! The official Analytics API serves its metrics/dimensions/operators/
//! granularities catalog dynamically from `GET /analytics/meta`; this module
//! caches that catalog (interior `Mutex`, synchronous) and validates every
//! `POST /analytics/query` request against it instead of hard-coding a metric
//! catalog. It also:
//!
//! * rejects unsupported metrics/dimensions/granularities before issuing a
//!   network call (server-side 400s still surface as sanitised API errors);
//! * enforces the documented raw-path interval limit of <= 31 days for
//!   raw-generation-only metrics/dimensions (`generation_id`, `country`, …);
//! * surfaces `metadata.truncated = true` as an explicit
//!   [`GuardedAnalyticsQueryResult::truncated`] flag and warning;
//! * parses count/number columns defensively (the API may return counts as
//!   strings).

use std::collections::HashSet;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::billing::openrouter::{
    OpenRouterAnalyticsMeta, OpenRouterAnalyticsQueryRequest, OpenRouterAnalyticsQueryResponse,
    OpenRouterClient, OpenRouterCredential,
};
use crate::event::{is_valid_rfc3339_utc, parse_rfc3339_utc_epoch_secs};
use crate::openrouter::util::ANALYTICS_RAW_MAX_RANGE_SECS;
use crate::openrouter::{OpenRouterServiceError, OpenRouterServiceResult};

/// Default meta cache TTL (1 hour).
pub const ANALYTICS_META_DEFAULT_TTL_SECS: i64 = 3_600;

/// Documented raw-generation-only dimension names (raw path queries are
/// limited to <= 31 days). This is a constraint allow-list, **not** a metric
/// catalog: the catalog always comes from `GET /analytics/meta`.
const RAW_PATH_ONLY_DIMENSIONS: &[&str] = &["generation_id", "country", "api_key_id"];
/// Documented raw-generation-only metric examples (`p50_throughput`, etc.).
const RAW_PATH_ONLY_METRICS: &[&str] = &[
    "p50_throughput",
    "p75_throughput",
    "p90_throughput",
    "p95_throughput",
    "p99_throughput",
    "latency_p50",
    "latency_p90",
    "country",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CachedAnalyticsMeta {
    pub fetched_at: String,
    pub meta: OpenRouterAnalyticsMeta,
}

/// Result of a guarded analytics query: raw typed response plus validation
/// metadata, truncation flag and explicit warnings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GuardedAnalyticsQueryResult {
    pub response: OpenRouterAnalyticsQueryResponse,
    pub meta: OpenRouterAnalyticsMeta,
    /// `true` only when `metadata.truncated == Some(true)` (partial totals).
    pub truncated: bool,
    /// `true` when the query used raw-path-only metrics/dimensions.
    pub raw_path_query: bool,
    /// Requested time-range span in seconds, when both bounds were supplied.
    pub time_range_secs: Option<i64>,
    /// Explicit warnings (including truncation); safe fixed text.
    pub warnings: Vec<String>,
}

impl GuardedAnalyticsQueryResult {
    pub fn row_count(&self) -> usize {
        self.response.data.len()
    }

    /// Parse a count-like column from row `row_index` tolerating string/number.
    pub fn count(&self, row_index: usize, key: &str) -> Option<u64> {
        self.response
            .data
            .get(row_index)
            .and_then(|row| row.count(key))
    }

    /// Parse a numeric column from row `row_index` tolerating string/number.
    pub fn number(&self, row_index: usize, key: &str) -> Option<f64> {
        self.response
            .data
            .get(row_index)
            .and_then(|row| row.number(key))
    }

    /// Parse a text column from row `row_index`.
    pub fn text(&self, row_index: usize, key: &str) -> Option<String> {
        self.response
            .data
            .get(row_index)
            .and_then(|row| row.text(key))
    }
}

/// Caching `/analytics/meta` helper + guarded `/analytics/query` wrapper.
pub struct OpenRouterAnalyticsHelper<'a> {
    client: &'a OpenRouterClient,
    cache: Mutex<Option<CachedAnalyticsMeta>>,
    ttl_secs: i64,
}

impl<'a> OpenRouterAnalyticsHelper<'a> {
    pub fn new(client: &'a OpenRouterClient) -> Self {
        Self {
            client,
            cache: Mutex::new(None),
            ttl_secs: ANALYTICS_META_DEFAULT_TTL_SECS,
        }
    }

    pub fn with_ttl_secs(mut self, ttl_secs: i64) -> Self {
        self.ttl_secs = ttl_secs.max(0);
        self
    }

    pub fn cached_meta(&self) -> Option<OpenRouterAnalyticsMeta> {
        self.cache
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().map(|cached| cached.meta.clone()))
    }

    pub fn invalidate_cache(&self) {
        if let Ok(mut guard) = self.cache.lock() {
            *guard = None;
        }
    }

    /// Fetch (or return cached) `/analytics/meta` catalog. Cache freshness uses
    /// `now` and `ttl_secs`; a fetch failure never overwrites a valid cache.
    pub fn meta(
        &self,
        credential: &OpenRouterCredential,
        now: &str,
    ) -> OpenRouterServiceResult<OpenRouterAnalyticsMeta> {
        if !is_valid_rfc3339_utc(now) {
            return Err(OpenRouterServiceError::Validation(
                "now must be an RFC3339 UTC timestamp".to_string(),
            ));
        }
        let now_secs = parse_rfc3339_utc_epoch_secs(now).ok_or_else(|| {
            OpenRouterServiceError::Validation("invalid now timestamp".to_string())
        })?;
        if let Ok(guard) = self.cache.lock() {
            if let Some(cached) = guard.as_ref() {
                if let Some(fetched_secs) = parse_rfc3339_utc_epoch_secs(&cached.fetched_at) {
                    let age = now_secs.saturating_sub(fetched_secs);
                    if age >= 0 && age < self.ttl_secs {
                        return Ok(cached.meta.clone());
                    }
                }
            }
        }
        let meta = self
            .client
            .get_analytics_meta(credential)
            .map_err(OpenRouterServiceError::from_api)?;
        if let Ok(mut guard) = self.cache.lock() {
            *guard = Some(CachedAnalyticsMeta {
                fetched_at: now.to_string(),
                meta: meta.clone(),
            });
        }
        Ok(meta)
    }

    /// Validate a query request against the dynamically discovered catalog and
    /// execute `POST /analytics/query`. Truncation is surfaced as a warning.
    pub fn query_analytics(
        &self,
        credential: &OpenRouterCredential,
        request: &OpenRouterAnalyticsQueryRequest,
        now: &str,
    ) -> OpenRouterServiceResult<GuardedAnalyticsQueryResult> {
        if !is_valid_rfc3339_utc(now) {
            return Err(OpenRouterServiceError::Validation(
                "now must be an RFC3339 UTC timestamp".to_string(),
            ));
        }
        if request.metrics.is_empty() {
            return Err(OpenRouterServiceError::Validation(
                "analytics query requires at least one metric".to_string(),
            ));
        }
        if request.dimensions.len() > 3 {
            return Err(OpenRouterServiceError::Validation(
                "analytics query supports at most 3 dimensions".to_string(),
            ));
        }
        let meta = self.meta(credential, now)?;
        let metric_catalog = collect_names(meta.metrics.iter().filter_map(|m| m.name.as_deref()));
        let dimension_catalog =
            collect_names(meta.dimensions.iter().filter_map(|d| d.name.as_deref()));
        let granularity_catalog =
            collect_names(meta.granularities.iter().filter_map(|g| g.name.as_deref()));
        let operator_catalog =
            collect_names(meta.operators.iter().filter_map(|o| o.name.as_deref()));

        if metric_catalog.is_empty() {
            return Err(OpenRouterServiceError::Validation(
                "analytics meta returned no metrics for this credential scope".to_string(),
            ));
        }
        for metric in &request.metrics {
            let name = metric.trim();
            if name.is_empty() {
                return Err(OpenRouterServiceError::Validation(
                    "analytics metric name must not be empty".to_string(),
                ));
            }
            if !metric_catalog.contains(name) {
                return Err(OpenRouterServiceError::Validation(format!(
                    "unsupported analytics metric {name:?} for the discovered catalog"
                )));
            }
        }
        for dim in &request.dimensions {
            let name = dim.trim();
            if !dimension_catalog.contains(name) {
                return Err(OpenRouterServiceError::Validation(format!(
                    "unsupported analytics dimension {name:?} for the discovered catalog"
                )));
            }
        }
        if let Some(granularity) = &request.granularity {
            if !granularity_catalog.contains(granularity.trim()) {
                return Err(OpenRouterServiceError::Validation(format!(
                    "unsupported analytics granularity {granularity:?} for the discovered catalog"
                )));
            }
        }
        for filter in &request.filters {
            if let Some(operator) = &filter.operator {
                if !operator_catalog.is_empty() && !operator_catalog.contains(operator.trim()) {
                    return Err(OpenRouterServiceError::Validation(format!(
                        "unsupported analytics filter operator {operator:?}"
                    )));
                }
            }
        }

        let mut time_range_secs = None;
        if let Some(range) = &request.time_range {
            let start = range
                .start
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let end = range
                .end
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if start.is_some() || end.is_some() {
                let start_secs = start
                    .and_then(parse_rfc3339_utc_epoch_secs)
                    .ok_or_else(|| {
                        OpenRouterServiceError::Validation(
                            "time_range.start must be an RFC3339 UTC timestamp".to_string(),
                        )
                    })?;
                let end_secs = end.and_then(parse_rfc3339_utc_epoch_secs).ok_or_else(|| {
                    OpenRouterServiceError::Validation(
                        "time_range.end must be an RFC3339 UTC timestamp".to_string(),
                    )
                })?;
                if end_secs < start_secs {
                    return Err(OpenRouterServiceError::Validation(
                        "time_range.end must not be before time_range.start".to_string(),
                    ));
                }
                time_range_secs = Some(end_secs - start_secs);
            }
        }
        let raw_path_query = request.metrics.iter().any(|m| is_raw_path_metric(m.trim()))
            || request
                .dimensions
                .iter()
                .any(|d| is_raw_path_dimension(d.trim()));
        if raw_path_query {
            let span = time_range_secs.ok_or_else(|| {
                OpenRouterServiceError::Validation(
                    "raw-path analytics queries require an explicit time_range (start/end RFC3339 UTC) of at most 31 days".to_string(),
                )
            })?;
            if span > ANALYTICS_RAW_MAX_RANGE_SECS {
                return Err(OpenRouterServiceError::Validation(format!(
                    "raw-path analytics query range {} seconds exceeds the 31-day limit ({} seconds)",
                    span, ANALYTICS_RAW_MAX_RANGE_SECS
                )));
            }
        }

        let response = self
            .client
            .query_analytics(credential, request)
            .map_err(OpenRouterServiceError::from_api)?;
        let truncated = response.is_truncated().unwrap_or(false);
        let mut warnings = Vec::new();
        if truncated {
            warnings.push(
                "analytics response metadata.truncated=true: totals are partial (increase limit/group_limit or narrow the range)"
                    .to_string(),
            );
        }
        if raw_path_query {
            warnings.push(
                "raw-path analytics query (e.g. generation_id/country/throughput): coverage is limited to <= 31 days and may be incomplete; treat as Experimental"
                    .to_string(),
            );
        }
        Ok(GuardedAnalyticsQueryResult {
            response,
            meta,
            truncated,
            raw_path_query,
            time_range_secs,
            warnings,
        })
    }
}

fn collect_names<'a>(iter: impl Iterator<Item = &'a str>) -> HashSet<String> {
    iter.map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .collect()
}

fn is_raw_path_dimension(name: &str) -> bool {
    RAW_PATH_ONLY_DIMENSIONS.contains(&name)
}

fn is_raw_path_metric(name: &str) -> bool {
    RAW_PATH_ONLY_METRICS.contains(&name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::billing::openrouter::OpenRouterAnalyticsTimeRange;
    use crate::openrouter::test_support::{test_credential, MockHttp};
    use std::sync::Arc;

    const FIX_META: &str =
        include_str!("../../../umr-adapters/tests/fixtures/usage/openrouter_analytics_meta.json");
    const FIX_QUERY: &str =
        include_str!("../../../umr-adapters/tests/fixtures/usage/openrouter_analytics_query.json");

    fn setup() -> (
        Arc<MockHttp>,
        OpenRouterAnalyticsHelper<'static>,
        crate::billing::openrouter::OpenRouterCredential,
    ) {
        let (_backend, credential) = test_credential("sk-or-v1-analytics-test");
        let http = Arc::new(MockHttp::new());
        http.add_persistent("/analytics/meta", 200, FIX_META);
        http.add_persistent("/analytics/query", 200, FIX_QUERY);
        let client: &'static OpenRouterClient =
            Box::leak(Box::new(OpenRouterClient::new(http.clone())));
        let helper = OpenRouterAnalyticsHelper::new(client);
        (http, helper, credential)
    }

    #[test]
    fn t_or_24_meta_cache_guarded_query_string_counts_and_truncation() {
        let (http, helper, credential) = setup();
        let now = "2026-12-20T10:00:00Z";
        let meta = helper.meta(&credential, now).unwrap();
        assert!(meta.metric_names().contains(&"total_usage"));
        assert!(meta
            .dimensions
            .iter()
            .any(|d| d.name.as_deref() == Some("model")));
        assert!(helper.cached_meta().is_some());
        // Second call hits the cache, no additional /analytics/meta request.
        let meta2 = helper.meta(&credential, "2026-12-20T10:05:00Z").unwrap();
        assert_eq!(meta, meta2);
        let meta_requests = http
            .requests()
            .iter()
            .filter(|r| r.url.contains("/analytics/meta"))
            .count();
        assert_eq!(meta_requests, 1);

        // TTL expiry forces a refresh.
        let short = OpenRouterAnalyticsHelper::new(Box::leak(Box::new(OpenRouterClient::new(
            http.clone(),
        ))))
        .with_ttl_secs(60);
        short.meta(&credential, now).unwrap();
        short.meta(&credential, "2026-12-20T10:02:00Z").unwrap();
        let meta_requests = http
            .requests()
            .iter()
            .filter(|r| r.url.contains("/analytics/meta"))
            .count();
        assert_eq!(meta_requests, 3);

        // Valid query -> string counts parsed, truncated flagged.
        let request = OpenRouterAnalyticsQueryRequest {
            metrics: vec![
                "total_usage".into(),
                "credits_usage".into(),
                "byok_usage".into(),
                "request_count".into(),
            ],
            dimensions: vec!["model".into()],
            granularity: Some("day".into()),
            time_range: Some(OpenRouterAnalyticsTimeRange {
                start: Some("2026-12-18T00:00:00Z".into()),
                end: Some("2026-12-19T23:59:59Z".into()),
            }),
            ..Default::default()
        };
        let result = helper.query_analytics(&credential, &request, now).unwrap();
        assert!(result.truncated);
        assert!(result.warnings.iter().any(|w| w.contains("truncated")));
        assert_eq!(result.row_count(), 2);
        assert_eq!(result.count(0, "request_count"), Some(4));
        assert_eq!(result.number(0, "total_usage"), Some(0.0123));
        assert_eq!(result.number(0, "credits_usage"), Some(0.0123));
        assert_eq!(result.number(0, "byok_usage"), Some(0.0));
        assert_eq!(result.count(1, "request_count"), Some(2));
        assert_eq!(
            result.text(0, "model").as_deref(),
            Some("example/model-beta")
        );
        // total_usage = credits_usage + byok_usage holds per row (separate fields).
        let total0 = result.number(0, "total_usage").unwrap();
        let parts0 =
            result.number(0, "credits_usage").unwrap() + result.number(0, "byok_usage").unwrap();
        assert!((total0 - parts0).abs() < 1e-12);

        // Unsupported metric rejected before any POST.
        let previous_query_requests = http
            .requests()
            .iter()
            .filter(|r| r.url.contains("/analytics/query"))
            .count();
        let bad = OpenRouterAnalyticsQueryRequest {
            metrics: vec!["made_up_metric".into()],
            dimensions: vec!["model".into()],
            ..Default::default()
        };
        assert!(helper.query_analytics(&credential, &bad, now).is_err());
        let query_requests = http
            .requests()
            .iter()
            .filter(|r| r.url.contains("/analytics/query"))
            .count();
        assert_eq!(query_requests, previous_query_requests);

        // Raw-path query > 31 days rejected; <=31 days passes.
        let too_long = OpenRouterAnalyticsQueryRequest {
            metrics: vec!["request_count".into()],
            dimensions: vec!["generation_id".into()],
            time_range: Some(OpenRouterAnalyticsTimeRange {
                start: Some("2026-11-01T00:00:00Z".into()),
                end: Some("2026-12-19T00:00:00Z".into()),
            }),
            ..Default::default()
        };
        assert!(helper.query_analytics(&credential, &too_long, now).is_err());
        let ok_raw = OpenRouterAnalyticsQueryRequest {
            metrics: vec!["request_count".into()],
            dimensions: vec!["model".into()],
            time_range: Some(OpenRouterAnalyticsTimeRange {
                start: Some("2026-12-10T00:00:00Z".into()),
                end: Some("2026-12-19T00:00:00Z".into()),
            }),
            ..Default::default()
        };
        let raw_result = helper.query_analytics(&credential, &ok_raw, now).unwrap();
        assert!(!raw_result.raw_path_query);
        let raw_dim = OpenRouterAnalyticsQueryRequest {
            metrics: vec!["request_count".into()],
            dimensions: vec!["country".into()],
            time_range: Some(OpenRouterAnalyticsTimeRange {
                start: Some("2026-12-10T00:00:00Z".into()),
                end: Some("2026-12-19T00:00:00Z".into()),
            }),
            ..Default::default()
        };
        // country not in fixture meta dimensions -> rejected as unsupported
        // dimension (dynamic catalog, no hard-coded dimensions).
        assert!(helper.query_analytics(&credential, &raw_dim, now).is_err());

        // Server-side 400 surfaces as sanitized API error.
        let http_err = Arc::new(MockHttp::new());
        http_err.add_persistent("/analytics/meta", 200, FIX_META);
        http_err.add_persistent("/analytics/query", 400, r#"{"error":{"message":"bad"}}"#);
        let client_err = Box::leak(Box::new(OpenRouterClient::new(http_err)));
        let helper_err = OpenRouterAnalyticsHelper::new(client_err);
        let err = helper_err
            .query_analytics(&credential, &request, now)
            .unwrap_err();
        assert!(matches!(err, OpenRouterServiceError::Api(_)));
        assert!(!err.to_string().contains("sk-or-v1-analytics-test"));
    }
}
