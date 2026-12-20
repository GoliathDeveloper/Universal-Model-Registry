//! Real [`V1ModelsConnector`] / [`StatusConnector`] backed by a blocking
//! reqwest client, configured for a specific local server base URL.
//!
//! Discovery and status are abstracted behind the [`V1ModelsConnector`] and
//! [`StatusConnector`] traits so that the pure parse/normalise logic never
//! touches the network. [`LocalServerConnector`] is the concrete, URL-configured
//! implementation the CLI uses to talk to live local inference servers
//! (oMLX, llama.cpp, mlx_lm, …).
//!
//! The network round-trips cannot be unit-tested without a live server, so the
//! module keeps the trait impls thin and exposes a pure [`endpoint_url`]
//! helper (fully unit-tested) for the URL-joining logic.

use std::time::Duration;

use crate::discovery::{DiscoveryError, DiscoveryResult, V1ModelsConnector};
use crate::status::{StatusConnector, StatusError, StatusResult};

/// Default timeout for live local-server connections.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

/// A URL-configured connector to a single local OpenAI-compatible server.
///
/// Issues blocking GETs to `{base_url}/v1/models` and `{base_url}/v1/status`
/// via a shared [`reqwest::blocking::Client`].
pub struct LocalServerConnector {
    /// Reused blocking client. Built once in `new`/`for_url`.
    client: reqwest::blocking::Client,
    /// Base URL the server is served at (e.g. `http://127.0.0.1:8000`).
    base_url: String,
}

impl LocalServerConnector {
    /// Build a connector for `base_url` with an explicit `timeout`.
    pub fn new(base_url: impl Into<String>, timeout: Duration) -> Self {
        let client = reqwest::blocking::Client::builder()
            .timeout(timeout)
            .build()
            .expect("failed to build reqwest client");
        LocalServerConnector {
            client,
            base_url: base_url.into(),
        }
    }

    /// Build a connector for `url` using [`DEFAULT_TIMEOUT`].
    pub fn for_url(url: impl Into<String>) -> Self {
        Self::new(url, DEFAULT_TIMEOUT)
    }
}

/// Join a base URL with a path `segment`, injecting the OpenAI `/v1` prefix.
///
/// The result is `{base}/v1/{segment}` with trailing/leading slashes
/// normalised so a base that already ends in `/v1` (or a segment that begins
/// with `/v1`) does not produce a doubled `/v1/v1`.
///
/// Pure and side-effect free, so URL-joining is fully unit-tested here.
pub fn endpoint_url(base: &str, segment: &str) -> String {
    // Strip trailing slashes from the base, then any trailing `/v1` so a base
    // that already carries the OpenAI prefix does not double up with the one we
    // inject below.
    let base = base.trim_end_matches('/');
    let base = base.strip_suffix("/v1").unwrap_or(base);
    // The segment is normally `"v1/..."`; accept a bare `"..."` too by injecting
    // the `/v1/` prefix. `"v1/"` is ASCII, so byte slicing is safe.
    let mut seg = segment.trim_start_matches('/');
    if seg.starts_with("v1/") {
        seg = &seg["v1/".len()..];
    }
    format!("{base}/v1/{seg}")
}

impl V1ModelsConnector for LocalServerConnector {
    fn fetch_model_list(&self) -> DiscoveryResult<String> {
        let url = endpoint_url(&self.base_url, "v1/models");
        match self.client.get(&url).send().and_then(|r| r.text()) {
            Ok(body) => Ok(body),
            Err(e) => {
                // A timeout, connection failure, or body-read error all surface
                // as a request-level failure — the caller only needs to know the
                // server could not be queried.
                Err(DiscoveryError::Request(e.to_string()))
            }
        }
    }
}

impl StatusConnector for LocalServerConnector {
    fn fetch_status(&self) -> StatusResult<String> {
        let url = endpoint_url(&self.base_url, "v1/status");
        match self.client.get(&url).send().and_then(|r| r.text()) {
            Ok(body) => Ok(body),
            Err(e) => Err(StatusError::Request(e.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_url_prepends_v1() {
        assert_eq!(
            endpoint_url("http://127.0.0.1:8000", "v1/models"),
            "http://127.0.0.1:8000/v1/models"
        );
        assert_eq!(
            endpoint_url("http://localhost:8080", "v1/status"),
            "http://localhost:8080/v1/status"
        );
    }

    #[test]
    fn endpoint_url_normalises_trailing_slash_on_base() {
        assert_eq!(
            endpoint_url("http://127.0.0.1:8000/", "v1/models"),
            "http://127.0.0.1:8000/v1/models"
        );
        assert_eq!(
            endpoint_url("http://127.0.0.1:8000///", "v1/models"),
            "http://127.0.0.1:8000/v1/models"
        );
    }

    #[test]
    fn endpoint_url_normalises_leading_slash_on_segment() {
        assert_eq!(
            endpoint_url("http://127.0.0.1:8000", "/v1/models"),
            "http://127.0.0.1:8000/v1/models"
        );
    }

    #[test]
    fn endpoint_url_does_not_double_up_v1() {
        // Base already carries the `/v1` prefix, segment too: no `/v1/v1`.
        assert_eq!(
            endpoint_url("http://127.0.0.1:8000/v1", "v1/models"),
            "http://127.0.0.1:8000/v1/models"
        );
        // Base carries `/v1`, segment is plain: still a single `/v1`.
        assert_eq!(
            endpoint_url("http://127.0.0.1:8000/v1", "models"),
            "http://127.0.0.1:8000/v1/models"
        );
    }

    /// Compile-time proof that a single `LocalServerConnector` satisfies both
    /// traits, and therefore can be passed as both trait objects (exactly what
    /// `discover_with_status` / the CLI command do).
    fn implements_both_traits<T>()
    where
        T: V1ModelsConnector + StatusConnector,
    {
    }

    #[test]
    fn local_server_connector_implements_both_traits() {
        implements_both_traits::<LocalServerConnector>();
        let conn = LocalServerConnector::for_url("http://127.0.0.1:8000");
        let _models: &dyn V1ModelsConnector = &conn;
        let _status: &dyn StatusConnector = &conn;
    }
}
