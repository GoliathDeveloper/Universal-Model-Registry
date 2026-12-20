//! Production blocking `BillingHttp` transport for provider billing endpoints.
//!
//! Uses `reqwest::blocking` with rustls (no system OpenSSL, no async runtime
//! or tokio handle required). Request headers are applied per call and are
//! never logged; errors are fixed safe messages that never include URLs (which
//! could carry query credentials), header values or response bodies.

use std::fmt;
use std::io::Read;
use std::time::Duration;

use serde_json::Value;

use crate::billing::{BillingError, BillingHttp, BillingHttpResponse};

/// Default request timeout for provider billing calls.
pub const DEFAULT_BILLING_HTTP_TIMEOUT_SECS: u64 = 30;
/// Maximum response body bytes read into memory; larger bodies are truncated
/// (and subsequently fail JSON parsing in the typed client instead of reading
/// unbounded data).
pub const MAX_BILLING_RESPONSE_BODY_BYTES: usize = 4 * 1024 * 1024;
const MAX_RESPONSE_HEADERS: usize = 64;
const SENSITIVE_RESPONSE_HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
];

/// Blocking HTTP transport implementing [`BillingHttp`] over `reqwest`.
pub struct ReqwestBillingHttp {
    client: Result<reqwest::blocking::Client, String>,
    timeout: Duration,
    max_body_bytes: usize,
}

impl fmt::Debug for ReqwestBillingHttp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReqwestBillingHttp")
            .field("initialized", &self.client.is_ok())
            .field("timeout", &self.timeout)
            .field("max_body_bytes", &self.max_body_bytes)
            .finish()
    }
}

impl Default for ReqwestBillingHttp {
    fn default() -> Self {
        Self::new()
    }
}

impl ReqwestBillingHttp {
    /// Build a transport with the default 30 second timeout.
    pub fn new() -> Self {
        Self::with_timeout(Duration::from_secs(DEFAULT_BILLING_HTTP_TIMEOUT_SECS))
    }

    /// Build a transport with an explicit request timeout (zero falls back to
    /// the default 30 seconds).
    pub fn with_timeout(timeout: Duration) -> Self {
        let timeout = if timeout.is_zero() {
            Duration::from_secs(DEFAULT_BILLING_HTTP_TIMEOUT_SECS)
        } else {
            timeout
        };
        let client = reqwest::blocking::Client::builder()
            .timeout(timeout)
            .connect_timeout(timeout)
            .user_agent(concat!("umr-usage/", env!("CARGO_PKG_VERSION")))
            .build()
            .map_err(|_| "failed to initialize billing HTTP transport".to_string());
        Self {
            client,
            timeout,
            max_body_bytes: MAX_BILLING_RESPONSE_BODY_BYTES,
        }
    }

    /// Override the response body byte cap (minimum 1 byte).
    pub fn with_max_body_bytes(mut self, max_body_bytes: usize) -> Self {
        self.max_body_bytes = max_body_bytes.max(1);
        self
    }

    /// Configured request timeout.
    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    fn client(&self) -> Result<&reqwest::blocking::Client, BillingError> {
        self.client
            .as_ref()
            .map_err(|message| BillingError::Config(message.clone()))
    }
}

impl BillingHttp for ReqwestBillingHttp {
    fn get(
        &self,
        url: &str,
        headers: &[(String, String)],
    ) -> Result<BillingHttpResponse, BillingError> {
        self.send(false, url, headers, None)
    }

    fn post_json(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &Value,
    ) -> Result<BillingHttpResponse, BillingError> {
        self.send(true, url, headers, Some(body))
    }
}

impl ReqwestBillingHttp {
    fn send(
        &self,
        post: bool,
        url: &str,
        headers: &[(String, String)],
        body: Option<&Value>,
    ) -> Result<BillingHttpResponse, BillingError> {
        let client = self.client()?;
        let mut request = if post {
            client.post(url)
        } else {
            client.get(url)
        };

        let mut has_content_type = false;
        for (name, value) in headers {
            let trimmed_name = name.trim();
            if trimmed_name.is_empty() {
                return Err(BillingError::Config(
                    "invalid empty billing request header name".to_string(),
                ));
            }
            let header_name = reqwest::header::HeaderName::from_bytes(trimmed_name.as_bytes())
                .map_err(|_| {
                    BillingError::Config("invalid billing request header name".to_string())
                })?;
            let header_value = reqwest::header::HeaderValue::from_str(value).map_err(|_| {
                BillingError::Config(format!(
                    "invalid value for billing request header '{}'",
                    trimmed_name.to_ascii_lowercase()
                ))
            })?;
            if trimmed_name.eq_ignore_ascii_case("content-type") {
                has_content_type = true;
            }
            request = request.header(header_name, header_value);
        }

        if let Some(body) = body {
            let serialized = serde_json::to_string(body).map_err(|_| {
                BillingError::Parse("failed to serialize billing request body".to_string())
            })?;
            if !has_content_type {
                request = request.header(reqwest::header::CONTENT_TYPE, "application/json");
            }
            request = request.body(serialized);
        }

        let response = request.send().map_err(map_reqwest_error)?;
        let status = response.status().as_u16();
        let response_headers = collect_safe_headers(response.headers());
        let mut limited = response.take((self.max_body_bytes as u64).saturating_add(1));
        let mut buf = Vec::new();
        limited
            .read_to_end(&mut buf)
            .map_err(|_| BillingError::Http("billing response read failed".to_string()))?;
        if buf.len() > self.max_body_bytes {
            buf.truncate(self.max_body_bytes);
        }
        let body = String::from_utf8_lossy(&buf).into_owned();
        Ok(BillingHttpResponse {
            status,
            headers: response_headers,
            body,
        })
    }
}

/// Map a reqwest error to a fixed safe billing error without URL/header/body
/// details.
fn map_reqwest_error(err: reqwest::Error) -> BillingError {
    if err.is_timeout() {
        BillingError::Http("billing request timed out".to_string())
    } else if err.is_connect() {
        BillingError::Http("billing connection failed".to_string())
    } else if err.is_builder() {
        BillingError::Config("billing request could not be built".to_string())
    } else {
        BillingError::Http("billing request failed".to_string())
    }
}

/// Collect a bounded set of non-sensitive response headers. Authorization,
/// cookies and request credentials are never returned or logged.
fn collect_safe_headers(headers: &reqwest::header::HeaderMap) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (name, value) in headers.iter() {
        if out.len() >= MAX_RESPONSE_HEADERS {
            break;
        }
        let lower = name.as_str().to_ascii_lowercase();
        if SENSITIVE_RESPONSE_HEADERS.contains(&lower.as_str()) {
            continue;
        }
        if let Ok(text) = value.to_str() {
            out.push((name.as_str().to_string(), text.to_string()));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::{HeaderMap, HeaderValue};

    #[test]
    fn default_timeout_and_debug_are_safe() {
        let http = ReqwestBillingHttp::new();
        assert_eq!(
            http.timeout(),
            Duration::from_secs(DEFAULT_BILLING_HTTP_TIMEOUT_SECS)
        );
        let rendered = format!("{http:?}");
        assert!(rendered.contains("ReqwestBillingHttp"));
        assert!(!rendered.to_lowercase().contains("authorization"));
    }

    #[test]
    fn zero_timeout_falls_back_to_default() {
        let http = ReqwestBillingHttp::with_timeout(Duration::ZERO);
        assert_eq!(
            http.timeout(),
            Duration::from_secs(DEFAULT_BILLING_HTTP_TIMEOUT_SECS)
        );
    }

    #[test]
    fn safe_headers_filter_credentials_and_cookies() {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", HeaderValue::from_static("application/json"));
        headers.insert("authorization", HeaderValue::from_static("Bearer canary"));
        headers.insert("set-cookie", HeaderValue::from_static("session=canary"));
        headers.insert("x-request-id", HeaderValue::from_static("req-1"));
        let safe = collect_safe_headers(&headers);
        assert!(safe
            .iter()
            .any(|(k, v)| k == "content-type" && v == "application/json"));
        assert!(safe
            .iter()
            .any(|(k, v)| k == "x-request-id" && v == "req-1"));
        assert!(!safe.iter().any(|(k, _)| k == "authorization"));
        assert!(!safe.iter().any(|(k, _)| k == "set-cookie"));
        let rendered = format!("{safe:?}");
        assert!(!rendered.contains("canary"));
    }

    #[test]
    fn invalid_header_value_error_never_echoes_secret() {
        let http = ReqwestBillingHttp::new();
        let canary = "Bearer UMR_HEADER_CANARY_SECRET";
        let err = http
            .get(
                "http://127.0.0.1:9/never-called",
                &[("Authorization".to_string(), format!("{canary}\n"))],
            )
            .expect_err("newline in header value is rejected before any network call");
        let message = err.to_string();
        assert!(matches!(err, BillingError::Config(_)));
        assert!(!message.contains("UMR_HEADER_CANARY_SECRET"));
        assert!(message.contains("authorization"));
    }

    #[test]
    fn invalid_header_name_is_rejected_without_network() {
        let http = ReqwestBillingHttp::new();
        let err = http
            .get(
                "http://127.0.0.1:9/never-called",
                &[("Bad Header Name".to_string(), "value".to_string())],
            )
            .expect_err("invalid header name rejected before network");
        assert!(matches!(err, BillingError::Config(_)));
        assert!(!err.to_string().contains("value"));
    }

    #[test]
    fn max_body_bytes_floor_is_one() {
        let http = ReqwestBillingHttp::new().with_max_body_bytes(0);
        assert_eq!(http.max_body_bytes, 1);
    }
}
