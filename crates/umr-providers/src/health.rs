//! Provider connectivity / health checks (spec §12, Milestone 2).
//!
//! A *probe* validates a provider's base URL and then asks a [`ProbeConnector`]
//! to reach the endpoint. The transport is abstracted behind a trait so the
//! classification logic is fully unit-testable without touching the network:
//! the real [`http::ReqwestConnector`] talks to endpoints, while tests inject a
//! deterministic fake.

use crate::{ProviderHealth, ServerStats, StatusConnector};
use umr_core::provider::Provider;

/// Milliseconds past which a healthy endpoint is reported as [`ProviderHealth::Slow`].
pub const SLOW_THRESHOLD_MS: u64 = 2_000;

/// Transport-level failure that is not itself an HTTP error status.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeError {
    /// The endpoint did not respond within the configured timeout.
    Timeout,
    /// No connection could be established (DNS failure, connection refused, …).
    Connection,
}

/// A single probe response: the HTTP status and how long the request took.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeResponse {
    /// HTTP status code returned by the endpoint.
    pub status_code: u16,
    /// Round-trip time in milliseconds.
    pub elapsed_ms: u64,
}

/// Abstraction over the transport used to probe an endpoint.
///
/// * `Ok(Some(response))` — the endpoint answered with an HTTP status.
/// * `Ok(None)` — no connection was established.
/// * `Err(_)` — a transport failure (timeout / connection error).
pub trait ProbeConnector: Send + Sync {
    /// Probe `url`, returning the HTTP status (if any) and elapsed time.
    fn probe(&self, url: &str) -> Result<Option<ProbeResponse>, ProbeError>;
}

/// Returns `true` when `url` is an absolute `http(s)` URL we are willing to probe.
pub fn is_probeable_url(url: &str) -> bool {
    let trimmed = url.trim();
    trimmed.starts_with("http://") || trimmed.starts_with("https://")
}

/// Probe a registered [`Provider`].
pub fn probe_provider(provider: &Provider, connector: &impl ProbeConnector) -> ProviderHealth {
    probe_url(&provider.base_url, connector)
}

/// Scrub any `user:pass@` userinfo from a URL before showing it in an error or
/// diagnostic (spec §13 / M10 addendum note). Non-URLs are returned unchanged.
///
/// `http://user:pass@host/v1` → `http://[redacted]@host/v1`.
pub fn scrub_url_userinfo(url: &str) -> String {
    let trimmed = url.trim();
    let Some(scheme_end) = trimmed.find("://") else {
        return trimmed.to_string();
    };
    let after_scheme = scheme_end + 3;
    let rest = &trimmed[after_scheme..];
    // Authority ends at the first path/query/fragment delimiter.
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    match authority.rfind('@') {
        Some(at) => {
            let host = &authority[at + 1..];
            format!(
                "{}://[redacted]@{}{}",
                &trimmed[..scheme_end],
                host,
                &rest[auth_end..]
            )
        }
        None => trimmed.to_string(),
    }
}

/// Probe a raw URL string (used by the `provider test --url` command).
pub fn probe_url(url: &str, connector: &impl ProbeConnector) -> ProviderHealth {
    if !is_probeable_url(url) {
        return ProviderHealth::Unreachable {
            reason: format!("invalid base URL: {}", scrub_url_userinfo(url)),
        };
    }
    match connector.probe(url) {
        Ok(Some(response)) => classify_response(response),
        Ok(None) => ProviderHealth::Unreachable {
            reason: "connection refused or no response".to_string(),
        },
        Err(ProbeError::Timeout) => ProviderHealth::Unreachable {
            reason: "request timed out".to_string(),
        },
        Err(ProbeError::Connection) => ProviderHealth::Unreachable {
            reason: "connection failed".to_string(),
        },
    }
}

/// A health probe result enriched with optional server telemetry.
///
/// Pairs the probe outcome ([`ProviderHealth`]) with the server's
/// `/v1/status` stats ([`ServerStats`]) when the endpoint is reachable. When
/// the endpoint is unreachable, or the status fetch fails, `stats` is `None`.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderHealthReport {
    /// The health of the endpoint after a probe.
    pub health: ProviderHealth,
    /// Server telemetry attached when the endpoint was reachable, else `None`.
    pub stats: Option<ServerStats>,
}

/// Returns `true` when the report carries attached server telemetry.
pub fn stats_present(report: &ProviderHealthReport) -> bool {
    report.stats.is_some()
}

/// Probe a base URL for health and, if reachable, attach `/v1/status` stats.
///
/// Given a probe connector and a status connector, this probes the URL via
/// [`probe_url`] and, unless the endpoint is unreachable, attaches the parsed
/// server stats from `status_conn.fetch_status()` when that fetch succeeds.
/// The probe path itself is unchanged — only the enrichment is added.
pub fn probe_with_stats(
    url: &str,
    probe_conn: &impl ProbeConnector,
    status_conn: &impl StatusConnector,
) -> ProviderHealthReport {
    match probe_url(url, probe_conn) {
        ProviderHealth::Unreachable { .. } => ProviderHealthReport {
            health: ProviderHealth::Unreachable {
                reason: "unreachable".to_string(),
            },
            stats: None,
        },
        other => {
            let stats = status_conn
                .fetch_status()
                .ok()
                .and_then(|body| crate::status::parse_status(&body).ok());
            ProviderHealthReport {
                health: other,
                stats,
            }
        }
    }
}

/// Map a raw probe response to a [`ProviderHealth`] outcome.
fn classify_response(response: ProbeResponse) -> ProviderHealth {
    if (200..300).contains(&response.status_code) {
        if response.elapsed_ms > SLOW_THRESHOLD_MS {
            ProviderHealth::Slow {
                latency_ms: response.elapsed_ms,
            }
        } else {
            ProviderHealth::Healthy {
                latency_ms: response.elapsed_ms,
            }
        }
    } else {
        ProviderHealth::Unreachable {
            reason: format!("unexpected HTTP status {}", response.status_code),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use umr_core::protocol::ProtocolId;

    /// Deterministic fake connector for offline tests.
    struct FakeConnector {
        outcome: Result<Option<ProbeResponse>, ProbeError>,
    }

    impl ProbeConnector for FakeConnector {
        fn probe(&self, _url: &str) -> Result<Option<ProbeResponse>, ProbeError> {
            self.outcome.clone()
        }
    }

    fn provider_with(url: &str) -> Provider {
        Provider {
            name: "Test".into(),
            kind: umr_core::provider::ProviderKind::Hosted,
            protocol: ProtocolId::openai_chat(),
            base_url: url.into(),
            authentication: umr_core::provider::Authentication::None,
            enabled: true,
            options: serde_json::Value::Null,
            created_at: None,
        }
    }

    #[test]
    fn valid_http_urls_are_probeable() {
        assert!(is_probeable_url("http://example.com/v1"));
        assert!(is_probeable_url("https://example.com"));
    }

    #[test]
    fn non_http_or_empty_urls_are_not_probeable() {
        assert!(!is_probeable_url("ftp://example.com"));
        assert!(!is_probeable_url("example.com"));
        assert!(!is_probeable_url("not-a-url"));
        assert!(!is_probeable_url(""));
    }

    #[test]
    fn healthy_endpoint_reports_healthy() {
        let connector = FakeConnector {
            outcome: Ok(Some(ProbeResponse {
                status_code: 200,
                elapsed_ms: 5,
            })),
        };
        let health = probe_provider(&provider_with("https://example.com/v1"), &connector);
        assert_eq!(health, ProviderHealth::Healthy { latency_ms: 5 });
    }

    #[test]
    fn slow_but_healthy_endpoint_reports_slow() {
        let connector = FakeConnector {
            outcome: Ok(Some(ProbeResponse {
                status_code: 200,
                elapsed_ms: SLOW_THRESHOLD_MS + 1,
            })),
        };
        let health = probe_url("http://example.com", &connector);
        assert_eq!(
            health,
            ProviderHealth::Slow {
                latency_ms: SLOW_THRESHOLD_MS + 1
            }
        );
    }

    #[test]
    fn non_2xx_status_reports_unreachable_with_status() {
        let connector = FakeConnector {
            outcome: Ok(Some(ProbeResponse {
                status_code: 503,
                elapsed_ms: 10,
            })),
        };
        let health = probe_url("http://example.com", &connector);
        match health {
            ProviderHealth::Unreachable { reason } => {
                assert!(reason.contains("503"));
            }
            other => panic!("expected Unreachable, got {other:?}"),
        }
    }

    #[test]
    fn missing_connection_reports_unreachable() {
        let connector = FakeConnector { outcome: Ok(None) };
        let health = probe_url("http://example.com", &connector);
        assert!(!health.is_healthy());
    }

    #[test]
    fn timeout_reports_unreachable() {
        let connector = FakeConnector {
            outcome: Err(ProbeError::Timeout),
        };
        let health = probe_url("http://example.com", &connector);
        assert!(!health.is_healthy());
    }

    #[test]
    fn connection_error_reports_unreachable() {
        let connector = FakeConnector {
            outcome: Err(ProbeError::Connection),
        };
        let health = probe_url("http://example.com", &connector);
        assert!(!health.is_healthy());
    }

    use crate::status::{StatusError, StatusResult};

    /// Deterministic fake status connector for offline tests.
    struct FakeStatusConnector {
        result: StatusResult<String>,
    }

    impl StatusConnector for FakeStatusConnector {
        fn fetch_status(&self) -> StatusResult<String> {
            self.result.clone()
        }
    }

    #[test]
    fn scrub_url_userinfo_removes_credentials() {
        assert_eq!(
            scrub_url_userinfo("http://user:pass@host/v1"),
            "http://[redacted]@host/v1"
        );
        assert_eq!(
            scrub_url_userinfo("https://user@host:8080/x?y=1"),
            "https://[redacted]@host:8080/x?y=1"
        );
        assert_eq!(scrub_url_userinfo("https://host/v1"), "https://host/v1");
        assert_eq!(scrub_url_userinfo("not a url"), "not a url");
    }

    #[test]
    fn invalid_url_reason_does_not_leak_userinfo() {
        let connector = FakeConnector {
            outcome: Ok(Some(ProbeResponse {
                status_code: 200,
                elapsed_ms: 1,
            })),
        };
        // ftp:// is not probeable, so the invalid-base-URL branch runs.
        let health = probe_url("ftp://user:super-secret@host/v1", &connector);
        match health {
            ProviderHealth::Unreachable { reason } => {
                assert!(reason.contains("invalid base URL"));
                assert!(!reason.contains("super-secret"), "reason leaked: {reason}");
                assert!(!reason.contains("user:"), "reason leaked: {reason}");
            }
            other => panic!("expected Unreachable, got {other:?}"),
        }
    }

    #[test]
    fn invalid_url_short_circuits_without_connecting() {
        // A connector that would report Healthy must not be consulted for a
        // malformed URL — this proves URL validation happens first.
        let connector = FakeConnector {
            outcome: Ok(Some(ProbeResponse {
                status_code: 200,
                elapsed_ms: 1,
            })),
        };
        let health = probe_url("   ", &connector);
        match health {
            ProviderHealth::Unreachable { reason } => assert!(reason.contains("invalid base URL")),
            other => panic!("expected Unreachable, got {other:?}"),
        }
    }

    fn healthy_report(url: &str) -> ProviderHealthReport {
        let probe = FakeConnector {
            outcome: Ok(Some(ProbeResponse {
                status_code: 200,
                elapsed_ms: 5,
            })),
        };
        let status = FakeStatusConnector {
            result: Ok(
                r#"{"models":[{"id":"model-a"},{"id":"model-b"}],"busy_tokens":16}"#.to_string(),
            ),
        };
        probe_with_stats(url, &probe, &status)
    }

    #[test]
    fn reachable_endpoint_attaches_stats() {
        let report = healthy_report("http://example.com");
        assert!(stats_present(&report));
        match report.health {
            ProviderHealth::Healthy { .. } => {}
            other => panic!("expected Healthy, got {other:?}"),
        }
        let stats = report.stats.expect("stats should be Some").clone();
        assert_eq!(stats.model_count, 2);
        assert_eq!(stats.busy_tokens, Some(16));
    }

    #[test]
    fn reachable_but_status_error_yields_none_stats() {
        let probe = FakeConnector {
            outcome: Ok(Some(ProbeResponse {
                status_code: 200,
                elapsed_ms: 3,
            })),
        };
        let status = FakeStatusConnector {
            result: Err(StatusError::Request("refused".into())),
        };
        let report = probe_with_stats("http://example.com", &probe, &status);
        assert!(!stats_present(&report));
        match report.health {
            ProviderHealth::Healthy { .. } => {}
            other => panic!("expected Healthy, got {other:?}"),
        }
        assert!(report.stats.is_none());
    }

    #[test]
    fn unreachable_endpoint_has_no_stats() {
        let probe = FakeConnector { outcome: Ok(None) };
        let status = FakeStatusConnector {
            result: Ok("{}".to_string()),
        };
        let report = probe_with_stats("http://example.com", &probe, &status);
        assert!(!stats_present(&report));
        assert!(matches!(report.health, ProviderHealth::Unreachable { .. }));
        assert!(report.stats.is_none());
    }

    #[test]
    fn stats_present_helper_reports_some_and_none() {
        let with = healthy_report("http://example.com");
        assert!(stats_present(&with));
        let without = ProviderHealthReport {
            health: ProviderHealth::Unreachable { reason: "x".into() },
            stats: None,
        };
        assert!(!stats_present(&without));
    }
}
