//! Upstream POST transport (design §4/§5).
//!
//! The gateway talks to candidate providers through the [`ChatTransport`] trait
//! so the routing/handler layer stays testable with a fake transport. The real
//! implementation uses a blocking `reqwest` client (the workspace is fully
//! synchronous — no tokio/axum/hyper).
//!
//! Errors and `Debug` output never include auth header values: [`AuthHeader`]
//! redacts its value in `Debug`, and [`TransportError`] only carries a
//! sanitised description of the failure (never headers, never secrets).

use std::fmt;
use std::io::Read;
use std::time::Duration;

use serde_json::Value;

use crate::target::AuthHeader;

/// Status code, response headers and body text returned by an upstream
/// provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpstreamResponse {
    /// HTTP status code.
    pub status: u16,
    /// Raw response body text.
    pub body: String,
    /// Upstream response headers as `(name, value)` pairs (preserved in wire
    /// order). Used for response identity metadata such as `X-Generation-Id`;
    /// never exposed in errors, events or `/v1/usage` output.
    pub headers: Vec<(String, String)>,
}

/// A streaming upstream response (SSE): the status plus a live body reader
/// that yields bytes as they arrive from the provider.
pub struct TransportStream {
    /// HTTP status code returned by the upstream.
    pub status: u16,
    /// Streaming response body (the upstream connection body).
    pub body: Box<dyn Read + Send>,
    /// Upstream response headers as `(name, value)` pairs (available before the
    /// body is consumed, e.g. `X-Generation-Id`).
    pub headers: Vec<(String, String)>,
}

impl fmt::Debug for TransportStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TransportStream")
            .field("status", &self.status)
            .field("body", &"<stream>")
            .field("headers", &self.headers.len())
            .finish()
    }
}

/// Case-insensitive lookup of one response header value.
pub fn response_header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn collect_response_headers(headers: &reqwest::header::HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            value
                .to_str()
                .ok()
                .map(|value| (name.as_str().to_string(), value.to_string()))
        })
        .collect()
}

/// Failure to reach/complete a request to an upstream provider.
///
/// Never carries auth headers or secret values. The connection/other strings
/// are sanitised (URLs stripped) so credential-bearing endpoints cannot leak.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    /// The upstream request timed out.
    Timeout,
    /// The upstream could not be reached / the connection failed.
    Connection(String),
    /// Any other transport failure.
    Other(String),
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TransportError::Timeout => f.write_str("upstream request timed out"),
            TransportError::Connection(msg) => write!(f, "upstream connection failed: {msg}"),
            TransportError::Other(msg) => write!(f, "upstream transport error: {msg}"),
        }
    }
}

impl std::error::Error for TransportError {}

/// Abstracts the upstream JSON POST so the gateway handler can be unit-tested
/// with a fake transport.
pub trait ChatTransport: Send + Sync {
    /// POST `body` as JSON to `url` with the already-derived auth `headers`.
    fn post_json(
        &self,
        url: &str,
        headers: &[AuthHeader],
        body: &Value,
    ) -> Result<UpstreamResponse, TransportError>;

    /// POST `body` as JSON and return the streaming (SSE) response body.
    ///
    /// Used for `stream: true` requests to OpenAI-compatible upstreams; the
    /// returned reader is passed through to the client without buffering the
    /// whole stream. The default implementation reports that streaming is not
    /// supported by this transport.
    fn post_stream(
        &self,
        _url: &str,
        _headers: &[AuthHeader],
        _body: &Value,
    ) -> Result<TransportStream, TransportError> {
        Err(TransportError::Other(
            "streaming is not supported by this transport".to_string(),
        ))
    }
}

/// Blocking `reqwest` transport used by `umr serve`.
pub struct ReqwestTransport {
    client: reqwest::blocking::Client,
}

impl ReqwestTransport {
    /// Build a transport with the default 60-second request timeout.
    pub fn new() -> Self {
        Self::with_timeout(Duration::from_secs(60))
    }

    /// Build a transport with an explicit per-request timeout.
    pub fn with_timeout(timeout: Duration) -> Self {
        let client = reqwest::blocking::Client::builder()
            .timeout(timeout)
            .build()
            .unwrap_or_else(|_| reqwest::blocking::Client::new());
        Self { client }
    }
}

impl Default for ReqwestTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl ChatTransport for ReqwestTransport {
    fn post_json(
        &self,
        url: &str,
        headers: &[AuthHeader],
        body: &Value,
    ) -> Result<UpstreamResponse, TransportError> {
        let mut request = self
            .client
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/json");
        for header in headers {
            request = request.header(header.name.as_str(), header.value.as_str());
        }
        let payload = serde_json::to_vec(body)
            .map_err(|e| TransportError::Other(format!("failed to serialise body: {e}")))?;
        let response = request.body(payload).send().map_err(|e| {
            // Strip the URL so a credential-bearing endpoint cannot leak via
            // the error string.
            let clean = e.without_url();
            if clean.is_timeout() {
                TransportError::Timeout
            } else if clean.is_connect() {
                TransportError::Connection(clean.to_string())
            } else {
                TransportError::Other(clean.to_string())
            }
        })?;
        let status = response.status().as_u16();
        let headers = collect_response_headers(response.headers());
        let body = response.text().map_err(|e| {
            let clean = e.without_url();
            if clean.is_timeout() {
                TransportError::Timeout
            } else {
                TransportError::Other(clean.to_string())
            }
        })?;
        Ok(UpstreamResponse {
            status,
            body,
            headers,
        })
    }

    fn post_stream(
        &self,
        url: &str,
        headers: &[AuthHeader],
        body: &Value,
    ) -> Result<TransportStream, TransportError> {
        let mut request = self
            .client
            .post(url)
            .header(reqwest::header::CONTENT_TYPE, "application/json");
        for header in headers {
            request = request.header(header.name.as_str(), header.value.as_str());
        }
        let payload = serde_json::to_vec(body)
            .map_err(|e| TransportError::Other(format!("failed to serialise body: {e}")))?;
        let response = request.body(payload).send().map_err(|e| {
            let clean = e.without_url();
            if clean.is_timeout() {
                TransportError::Timeout
            } else if clean.is_connect() {
                TransportError::Connection(clean.to_string())
            } else {
                TransportError::Other(clean.to_string())
            }
        })?;
        let status = response.status().as_u16();
        let headers = collect_response_headers(response.headers());
        Ok(TransportStream {
            status,
            body: Box::new(response),
            headers,
        })
    }
}
