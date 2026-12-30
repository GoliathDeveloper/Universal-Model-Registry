//! HTTP/1.1 server + routing for `umr serve` (design §4/§5, oMLX audit A.4,
//! A.6, A.9, A.11).
//!
//! Fully synchronous: the listener is `std::net::TcpListener` and upstream
//! calls go through [`ChatTransport`] (blocking `reqwest` in production). The
//! request parser, response writer and [`Gateway::handle`] are pure over an
//! injected transport and secret store so the whole surface is unit-testable
//! without sockets.
//!
//! Scope notes for this increment:
//!
//! * **Streaming (SSE) passthrough** is supported for OpenAI-compatible
//!   upstream protocols (`openai-chat-completions`, `openai-compatible`).
//!   `POST /v1/chat/completions` with `"stream": true` encodes the canonical
//!   request with `stream: true`, opens the upstream stream, and replies with
//!   `Content-Type: text/event-stream` / `Connection: close`, copying SSE bytes
//!   straight through without buffering. Non-OpenAI protocols with
//!   `stream: true` (`anthropic-messages`, `gemini`, `openai-responses`) return
//!   a clear 501 JSON error naming the protocol — `stream` is never silently
//!   dropped.
//! * **Usage/cost/latency tracking** is in-memory only ([`UsageStats`] in the
//!   shared gateway state) and exposed at `GET /v1/usage`. Streaming usage is
//!   parsed best-effort from SSE `data:` `usage` objects.
//! * **The gateway is read-only.** It never writes the registry file; circuit
//!   breaker state, round-robin counters and usage counters are in-memory and
//!   ephemeral (design §5.4 / §A.11).
//! * **No secret leaks.** Resolved secrets only flow into [`AuthHeader`] values
//!   (redacted in `Debug`); error responses never include header values.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use umr_core::provider::{Authentication, ProviderKind};
use umr_core::registry::Registry;
use umr_secrets::remote_keys::{self, KeyScope};
use umr_secrets::{resolve_secret, SecretStoreBackend};

use crate::canonical::ChatRequest;
use crate::circuit::CircuitBreaker;
use crate::codec::{codec_for, Feature};
use crate::fallback::rotate_ranking;
use crate::resolver::{resolve_candidates, Candidate};
use crate::stream_translate::{StreamProtocol, TranslatedStreamReader};
use crate::target::{auth_headers, route_url, route_url_stream, AuthHeader};
use crate::transport::{ChatTransport, TransportStream};
use crate::usage::{UsageStats, UsageTrackingReader};
use crate::usage_sink::{
    finalize_event, parse_caller_headers, sanitize_error, CompletedRequest, Completeness,
    CompletionStatus, NoopSink, ResponseIdentity, SinkStreamReader, UsageSink,
};

/// Maximum accepted request body (8 MiB). Larger `Content-Length` values are
/// rejected with `413 Payload Too Large`.
pub const MAX_BODY_BYTES: usize = 8 * 1024 * 1024;

/// Maximum accepted header block size (64 KiB).
const MAX_HEADER_BYTES: usize = 64 * 1024;

/// Default consecutive failures before a provider circuit opens.
const DEFAULT_BREAKER_THRESHOLD: u32 = 3;

/// Default circuit-breaker cooldown.
const DEFAULT_BREAKER_COOLDOWN: Duration = Duration::from_secs(30);

/// Read/write timeout applied to each client connection.
const CONNECTION_TIMEOUT: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------------------
// HTTP request / response types
// ---------------------------------------------------------------------------

/// A parsed HTTP/1.1 request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpRequest {
    /// HTTP method (e.g. `GET`, `POST`).
    pub method: String,
    /// Request target/path (without query handling; query is ignored for
    /// route matching).
    pub path: String,
    /// Header name/value pairs (names are stored lowercase on parse).
    pub headers: Vec<(String, String)>,
    /// Raw body bytes.
    pub body: Vec<u8>,
}

impl HttpRequest {
    /// Look up a header by name (case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// An HTTP response to be written over the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    /// HTTP status code.
    pub status: u16,
    /// Response headers (name/value pairs).
    pub headers: Vec<(String, String)>,
    /// Raw body bytes.
    pub body: Vec<u8>,
}

impl HttpResponse {
    /// Empty response with a status code.
    pub fn new(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    /// JSON response with `Content-Type: application/json`.
    pub fn json(status: u16, value: &Value) -> Self {
        let body = serde_json::to_vec(value).unwrap_or_else(|_| b"{}".to_vec());
        Self {
            status,
            headers: vec![("Content-Type".to_string(), "application/json".to_string())],
            body,
        }
    }

    /// OpenAI-style JSON error response:
    /// `{"error":{"message":...,"type":...}}`.
    pub fn error(status: u16, message: impl Into<String>, error_type: &str) -> Self {
        Self::json(
            status,
            &json!({
                "error": {
                    "message": message.into(),
                    "type": error_type,
                }
            }),
        )
    }

    /// Append a header and return `self` (builder style).
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Look up a response header by name (case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// The handler outcome: either a buffered [`HttpResponse`] (status, headers,
/// body) or, when `stream` is `Some`, an SSE streaming response whose body is
/// copied to the client socket as it arrives (status/headers are still in the
/// same fields; `body` is empty for streaming responses).
pub struct GatewayResponse {
    /// HTTP status code.
    pub status: u16,
    /// Response headers (name/value pairs).
    pub headers: Vec<(String, String)>,
    /// Buffered body bytes for a normal response (empty when streaming).
    pub body: Vec<u8>,
    /// Live streaming body; when `Some`, the server writes a close-delimited
    /// SSE response and copies this reader to the socket.
    pub stream: Option<Box<dyn Read + Send>>,
}

impl std::fmt::Debug for GatewayResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GatewayResponse")
            .field("status", &self.status)
            .field("headers", &self.headers)
            .field("body_len", &self.body.len())
            .field("streaming", &self.stream.is_some())
            .finish()
    }
}

impl GatewayResponse {
    /// Convert a buffered [`HttpResponse`] into a gateway outcome.
    pub fn from_http(response: HttpResponse) -> Self {
        Self {
            status: response.status,
            headers: response.headers,
            body: response.body,
            stream: None,
        }
    }

    /// Build an SSE streaming outcome. `status` is normally `200`.
    pub fn stream(status: u16, headers: Vec<(String, String)>, body: Box<dyn Read + Send>) -> Self {
        Self {
            status,
            headers,
            body: Vec::new(),
            stream: Some(body),
        }
    }

    /// Whether this outcome carries a live streaming body.
    pub fn is_streaming(&self) -> bool {
        self.stream.is_some()
    }

    /// Look up a response header by name (case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

impl From<HttpResponse> for GatewayResponse {
    fn from(response: HttpResponse) -> Self {
        Self::from_http(response)
    }
}

/// A malformed or unsupported HTTP request, carrying the status to return.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpParseError {
    /// HTTP status to respond with (`400`, `413`, …).
    pub status: u16,
    /// Human-readable explanation (never contains secrets).
    pub message: String,
}

impl HttpParseError {
    fn bad(message: impl Into<String>) -> Self {
        Self {
            status: 400,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for HttpParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.status)
    }
}

impl std::error::Error for HttpParseError {}

// ---------------------------------------------------------------------------
// HTTP parsing / writing
// ---------------------------------------------------------------------------

/// Parse an HTTP/1.1 request from `reader`.
///
/// Reads headers byte-by-byte until `\r\n\r\n` (capped at 64 KiB), parses the
/// request line and headers (names lowercased; duplicate headers preserved),
/// rejects `Transfer-Encoding: chunked`, then reads exactly `Content-Length`
/// body bytes (capped at [`MAX_BODY_BYTES`], else 413). Malformed input yields
/// a 400 [`HttpParseError`]; this function never panics.
pub fn parse_http_request(reader: &mut impl Read) -> Result<HttpRequest, HttpParseError> {
    let mut head_buf: Vec<u8> = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    loop {
        match reader.read(&mut byte) {
            Ok(0) => {
                return Err(HttpParseError::bad(
                    "incomplete HTTP request: connection closed before end of headers",
                ));
            }
            Ok(_) => {
                head_buf.push(byte[0]);
                if head_buf.ends_with(b"\r\n\r\n") {
                    break;
                }
                if head_buf.len() > MAX_HEADER_BYTES {
                    return Err(HttpParseError::bad("request headers too large"));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(HttpParseError::bad(format!(
                    "failed to read request headers: {e}"
                )));
            }
        }
    }

    // Drop the trailing CRLFCRLF and validate as UTF-8.
    let head_bytes = &head_buf[..head_buf.len() - 4];
    let head = std::str::from_utf8(head_bytes)
        .map_err(|_| HttpParseError::bad("request headers are not valid UTF-8"))?;

    let mut lines = head.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| HttpParseError::bad("missing request line"))?;
    let parts: Vec<&str> = request_line.split_whitespace().collect();
    if parts.len() != 3 {
        return Err(HttpParseError::bad(format!(
            "malformed request line: {request_line}"
        )));
    }
    let (method, path, version) = (parts[0], parts[1], parts[2]);
    if method.is_empty() || path.is_empty() || !version.starts_with("HTTP/") {
        return Err(HttpParseError::bad(format!(
            "malformed request line: {request_line}"
        )));
    }

    let mut headers: Vec<(String, String)> = Vec::new();
    for line in lines {
        if line.is_empty() {
            return Err(HttpParseError::bad("unexpected empty header line"));
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err(HttpParseError::bad(format!(
                "malformed header line: {line}"
            )));
        };
        let name = name.trim();
        if name.is_empty() {
            return Err(HttpParseError::bad("header name must not be empty"));
        }
        headers.push((name.to_ascii_lowercase(), value.trim().to_string()));
    }

    if let Some(te) = headers
        .iter()
        .find(|(k, _)| k == "transfer-encoding")
        .map(|(_, v)| v.as_str())
    {
        if te.to_ascii_lowercase().contains("chunked") {
            return Err(HttpParseError::bad(
                "Transfer-Encoding: chunked is not supported; send Content-Length instead",
            ));
        }
    }

    let content_length = headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .map(|(_, v)| v.as_str());
    let body_len = match content_length {
        Some(raw) => raw
            .parse::<usize>()
            .map_err(|_| HttpParseError::bad(format!("invalid Content-Length: {raw}")))?,
        None => 0,
    };
    if body_len > MAX_BODY_BYTES {
        return Err(HttpParseError {
            status: 413,
            message: format!(
                "request body too large: {body_len} bytes exceeds limit of {MAX_BODY_BYTES}"
            ),
        });
    }

    let mut body = vec![0u8; body_len];
    let mut filled = 0usize;
    while filled < body_len {
        match reader.read(&mut body[filled..]) {
            Ok(0) => {
                return Err(HttpParseError::bad(format!(
                    "incomplete request body: expected {body_len} bytes, got {filled}"
                )));
            }
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                return Err(HttpParseError::bad(format!(
                    "failed to read request body: {e}"
                )));
            }
        }
    }

    Ok(HttpRequest {
        method: method.to_string(),
        path: path.to_string(),
        headers,
        body,
    })
}

fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Status",
    }
}

/// Write a streaming response head (`Content-Type: text/event-stream` supplied
/// by the caller in `headers`) with `Connection: close` and no `Content-Length`,
/// then copy `body` to `writer` as bytes arrive — never buffering the stream.
///
/// With `Connection: close`, a close-delimited body without `Content-Length` is
/// valid HTTP/1.1 and lets SSE chunks reach the client immediately.
pub fn write_stream_response(
    writer: &mut impl Write,
    status: u16,
    headers: &[(String, String)],
    body: &mut dyn Read,
) -> io::Result<()> {
    write!(writer, "HTTP/1.1 {} {}\r\n", status, reason_phrase(status))?;
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("content-length")
            || name.eq_ignore_ascii_case("connection")
            || name.eq_ignore_ascii_case("transfer-encoding")
        {
            continue;
        }
        write!(writer, "{name}: {value}\r\n")?;
    }
    write!(writer, "Connection: close\r\n\r\n")?;
    writer.flush()?;
    io::copy(body, writer)?;
    writer.flush()
}

/// Write an [`HttpResponse`] to `writer` with `Content-Length`, `Connection:
/// close`, and a proper status line.
pub fn write_http_response(writer: &mut impl Write, response: &HttpResponse) -> io::Result<()> {
    write!(
        writer,
        "HTTP/1.1 {} {}\r\n",
        response.status,
        reason_phrase(response.status)
    )?;
    for (name, value) in &response.headers {
        if name.eq_ignore_ascii_case("content-length") || name.eq_ignore_ascii_case("connection") {
            continue;
        }
        write!(writer, "{name}: {value}\r\n")?;
    }
    write!(writer, "Content-Length: {}\r\n", response.body.len())?;
    write!(writer, "Connection: close\r\n\r\n")?;
    writer.write_all(&response.body)?;
    writer.flush()
}

// ---------------------------------------------------------------------------
// Gateway handler
// ---------------------------------------------------------------------------

/// Inference-gateway request handler: holds the ephemeral per-provider circuit
/// breaker, per-model round-robin counters, in-memory usage stats and an
/// optional completed-request [`UsageSink`]. Never persists anything itself.
/// Opt-in decoded-response cache for non-streaming chat completions.
#[derive(Clone, Debug)]
pub struct CacheConfig {
    /// Time-to-live for cached responses.
    pub ttl: Duration,
    /// Maximum number of cached entries (oldest evicted first).
    pub max_entries: usize,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            ttl: Duration::from_secs(300),
            max_entries: 256,
        }
    }
}

#[derive(Clone, Debug)]
struct CacheEntry {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    stored_at: Instant,
}

/// Opt-in gateway features: remote-access auth, response cache, request
/// batching (singleflight coalescing of identical in-flight requests).
#[derive(Clone, Debug, Default)]
pub struct GatewayOptions {
    pub remote_auth: Option<GatewayRemoteAuth>,
    pub cache: Option<CacheConfig>,
    pub batch: bool,
}

#[derive(Clone)]
struct StoredResponse {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

struct BatchSlot {
    result: Mutex<Option<StoredResponse>>,
    ready: Condvar,
}

/// Coalesces identical concurrent non-streaming `/v1/chat/completions`
/// requests into one upstream call (opt-in `--batch`). The first caller
/// (leader) performs the request; waiters receive a copy of its response with
/// `x-umr-batch: coalesced`.
#[derive(Default)]
pub struct BatchCoalescer {
    inflight: Mutex<HashMap<String, Arc<BatchSlot>>>,
}

enum BatchBegin {
    Lead { key: String, slot: Arc<BatchSlot> },
    Wait(Arc<BatchSlot>),
}

impl BatchCoalescer {
    fn new() -> Self {
        Self::default()
    }

    fn key_for(req: &HttpRequest) -> Option<String> {
        if !req.method.eq_ignore_ascii_case("POST") {
            return None;
        }
        let path = req.path.split('?').next().unwrap_or(req.path.as_str());
        if path != "/v1/chat/completions" {
            return None;
        }
        let parsed: Value = serde_json::from_slice(&req.body).ok()?;
        if parsed.get("stream").and_then(Value::as_bool) == Some(true) {
            return None;
        }
        Some(format!("chat:{}", remote_keys::sha256_hex(&req.body)))
    }

    fn begin(&self, key: String) -> BatchBegin {
        let mut map = match self.inflight.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        if let Some(slot) = map.get(&key) {
            return BatchBegin::Wait(Arc::clone(slot));
        }
        let slot = Arc::new(BatchSlot {
            result: Mutex::new(None),
            ready: Condvar::new(),
        });
        map.insert(key.clone(), Arc::clone(&slot));
        BatchBegin::Lead { key, slot }
    }

    fn wait(slot: &BatchSlot) -> StoredResponse {
        let mut guard = match slot.result.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        while guard.is_none() {
            guard = match slot.ready.wait(guard) {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
        }
        guard.clone().unwrap_or(StoredResponse {
            status: 503,
            headers: Vec::new(),
            body: b"{\"error\":{\"message\":\"batch leader failed\",\"type\":\"server_error\"}}"
                .to_vec(),
        })
    }

    fn finish(&self, key: &str, slot: &BatchSlot, resp: &GatewayResponse) {
        let stored = StoredResponse {
            status: resp.status,
            headers: resp.headers.clone(),
            body: resp.body.clone(),
        };
        {
            let mut guard = match slot.result.lock() {
                Ok(g) => g,
                Err(p) => p.into_inner(),
            };
            *guard = Some(stored);
        }
        slot.ready.notify_all();
        if let Ok(mut map) = self.inflight.lock() {
            map.remove(key);
        }
    }
}

/// Remote-access auth configuration for the gateway.
#[derive(Clone, Debug)]
pub struct GatewayRemoteAuth {
    /// Path of the remote-access key store (`remote-keys.json`).
    pub keys_path: PathBuf,
    /// Require a valid bearer token on every request (non-loopback binds).
    pub required: bool,
}

/// Access grant resolved for one request (unrestricted when auth is inactive).
#[derive(Clone, Debug, Default)]
struct RequestGrant {
    /// Allowed deployment keys (`None` = all deployments).
    allowed: Option<Vec<String>>,
}

impl RequestGrant {
    fn unrestricted() -> Self {
        Self::default()
    }
}

pub struct Gateway {
    breaker: CircuitBreaker,
    rr: HashMap<String, usize>,
    /// Shared in-memory usage/cost/latency aggregate. Shared via `Arc` so a
    /// streaming body reader can record the request when the stream completes
    /// (after the handler lock is released).
    usage: Arc<Mutex<UsageStats>>,
    /// Optional completed-request sink (defaults to [`NoopSink`]).
    sink: Arc<dyn UsageSink>,
    /// Optional remote-access auth (bearer tokens + deployment allow-lists).
    remote_auth: Option<GatewayRemoteAuth>,
    /// Opt-in decoded-response cache config (None = disabled).
    cache_config: Option<CacheConfig>,
    /// Cached non-streaming chat responses, keyed by model + request hash.
    cache_map: HashMap<String, CacheEntry>,
}

impl std::fmt::Debug for Gateway {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gateway")
            .field("breaker", &self.breaker)
            .field("rr", &self.rr)
            .field("usage", &self.usage)
            .field("sink", &"<sink>")
            .finish()
    }
}

impl Default for Gateway {
    fn default() -> Self {
        Self::new()
    }
}

impl Gateway {
    /// Gateway with the default circuit breaker (3 failures, 30s cooldown).
    pub fn new() -> Self {
        Self::with_breaker(CircuitBreaker::new(
            DEFAULT_BREAKER_THRESHOLD,
            DEFAULT_BREAKER_COOLDOWN,
        ))
    }

    /// Gateway with a custom circuit breaker (used by tests/config).
    pub fn with_breaker(breaker: CircuitBreaker) -> Self {
        Self::with_breaker_and_sink(breaker, Arc::new(NoopSink))
    }

    /// Gateway with a custom circuit breaker and completed-request sink.
    pub fn with_breaker_and_sink(breaker: CircuitBreaker, sink: Arc<dyn UsageSink>) -> Self {
        Self {
            breaker,
            rr: HashMap::new(),
            usage: Arc::new(Mutex::new(UsageStats::default())),
            sink,
            remote_auth: None,
            cache_config: None,
            cache_map: HashMap::new(),
        }
    }

    /// Enable the opt-in decoded-response cache for non-streaming chat.
    pub fn with_cache(mut self, config: CacheConfig) -> Self {
        self.cache_config = Some(config);
        self
    }

    /// Configure remote-access auth (bearer tokens required when `required`).
    pub fn with_remote_auth(mut self, auth: GatewayRemoteAuth) -> Self {
        self.remote_auth = Some(auth);
        self
    }

    /// Set/clear remote-access auth on an existing gateway.
    pub fn set_remote_auth(&mut self, auth: Option<GatewayRemoteAuth>) {
        self.remote_auth = auth;
    }

    /// Reject a request whose `Host` names a foreign domain (DNS rebinding), or
    /// whose mutating `Origin` is a foreign web origin (CSRF).
    fn request_rejected(&self, req: &HttpRequest) -> Option<HttpResponse> {
        if let Some(host) = header_value(req, "host") {
            if !remote_keys::host_header_allowed(host) {
                return Some(HttpResponse::error(
                    403,
                    "host header not allowed",
                    "permission_error",
                ));
            }
        }
        if !matches!(
            req.method.to_ascii_uppercase().as_str(),
            "GET" | "HEAD" | "OPTIONS"
        ) {
            if let Some(origin) = header_value(req, "origin") {
                if !remote_keys::origin_header_allowed(origin) {
                    return Some(HttpResponse::error(
                        403,
                        "origin not allowed",
                        "permission_error",
                    ));
                }
            }
        }
        None
    }

    /// Resolve the request's auth grant. Unrestricted when remote auth is not
    /// active; otherwise requires a valid bearer token from the key store.
    fn authorize(&self, req: &HttpRequest) -> Result<RequestGrant, HttpResponse> {
        let Some(auth) = &self.remote_auth else {
            return Ok(RequestGrant::unrestricted());
        };
        if !auth.required {
            return Ok(RequestGrant::unrestricted());
        }
        let unauthorized = || {
            HttpResponse::error(
                401,
                "missing or invalid API key (send Authorization: Bearer <token>)",
                "authentication_error",
            )
        };
        let Some(token) = bearer_token(req) else {
            return Err(unauthorized());
        };
        let Some(record) = remote_keys::authenticate_at(&auth.keys_path, &token) else {
            return Err(unauthorized());
        };
        let path = req.path.split('?').next().unwrap_or(req.path.as_str());
        if record.scope == KeyScope::Gateway
            && !(path == "/v1/models" || path == "/v1/chat/completions")
        {
            return Err(HttpResponse::error(
                403,
                "this API key is scoped to inference endpoints (/v1/models, /v1/chat/completions)",
                "permission_error",
            ));
        }
        Ok(RequestGrant {
            allowed: record.allow.clone(),
        })
    }

    /// Gateway with the default circuit breaker and a completed-request sink.
    pub fn with_sink(sink: Arc<dyn UsageSink>) -> Self {
        Self::with_breaker_and_sink(
            CircuitBreaker::new(DEFAULT_BREAKER_THRESHOLD, DEFAULT_BREAKER_COOLDOWN),
            sink,
        )
    }

    /// Replace the completed-request sink on an existing gateway.
    pub fn set_usage_sink(&mut self, sink: Arc<dyn UsageSink>) {
        self.sink = sink;
    }

    /// Shared handle to the gateway's current completed-request sink.
    pub fn usage_sink(&self) -> Arc<dyn UsageSink> {
        Arc::clone(&self.sink)
    }

    /// Read-only access to the circuit breaker (tests/diagnostics).
    pub fn breaker(&self) -> &CircuitBreaker {
        &self.breaker
    }

    /// Snapshot of the in-memory usage/cost/latency aggregate.
    pub fn usage_stats(&self) -> UsageStats {
        let guard = match self.usage.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.clone()
    }

    /// Handle one HTTP request against the read-only registry.
    ///
    /// Routes:
    /// * `GET /v1/models` — OpenAI model list of available deployments backed by
    ///   an enabled, existing provider (regardless of live health, design §5.3).
    /// * `POST /v1/chat/completions` — chat completions with protocol
    ///   translation, auth injection, ranked fallback and circuit breaking.
    ///   `"stream": true` returns an SSE streaming outcome for OpenAI-compatible
    ///   upstreams (501 JSON naming the protocol for other protocols).
    /// * `GET /v1/usage` — in-memory usage/cost/latency snapshot.
    pub fn handle(
        &mut self,
        req: &HttpRequest,
        registry: &Registry,
        transport: &dyn ChatTransport,
        secrets: &dyn SecretStoreBackend,
    ) -> GatewayResponse {
        if let Some(rejection) = self.request_rejected(req) {
            return rejection.into();
        }
        let grant = match self.authorize(req) {
            Ok(grant) => grant,
            Err(rejection) => return rejection.into(),
        };
        let allowed: Option<Vec<String>> = grant.allowed.clone();
        let allowed = allowed.as_deref();
        let path = req.path.split('?').next().unwrap_or(req.path.as_str());
        match path {
            "/v1/models" => {
                if req.method.eq_ignore_ascii_case("GET") {
                    self.handle_models(registry, allowed).into()
                } else {
                    method_not_allowed("GET").into()
                }
            }
            "/v1/chat/completions" => {
                if req.method.eq_ignore_ascii_case("POST") {
                    self.handle_chat(req, registry, transport, secrets, Instant::now(), allowed)
                } else {
                    method_not_allowed("POST").into()
                }
            }
            "/v1/usage" => {
                if req.method.eq_ignore_ascii_case("GET") {
                    let stats = self.usage_stats();
                    match serde_json::to_value(&stats) {
                        Ok(value) => HttpResponse::json(200, &value).into(),
                        Err(e) => HttpResponse::error(
                            500,
                            format!("failed to serialise usage stats: {e}"),
                            "server_error",
                        )
                        .into(),
                    }
                } else {
                    method_not_allowed("GET").into()
                }
            }
            other => {
                HttpResponse::error(404, format!("not found: {other}"), "invalid_request_error")
                    .into()
            }
        }
    }

    fn handle_models(&self, registry: &Registry, allowed: Option<&[String]>) -> HttpResponse {
        let mut data: Vec<Value> = Vec::new();
        for (key, deployment) in registry.deployments.iter() {
            if let Some(list) = allowed {
                if !list.iter().any(|a| a == key) {
                    continue;
                }
            }
            if !deployment.available {
                continue;
            }
            // Disabled models are hidden from /v1/models as well as routing.
            if registry
                .models
                .get(&deployment.model)
                .map(|m| !m.enabled)
                .unwrap_or(false)
            {
                continue;
            }
            let Some(provider) = registry.providers.get(&deployment.provider) else {
                continue;
            };
            if !provider.enabled {
                continue;
            }
            data.push(json!({
                "id": deployment.model_id,
                "object": "model",
                "owned_by": deployment.provider,
            }));
        }
        HttpResponse::json(200, &json!({ "object": "list", "data": data }))
    }

    fn handle_chat(
        &mut self,
        req: &HttpRequest,
        registry: &Registry,
        transport: &dyn ChatTransport,
        secrets: &dyn SecretStoreBackend,
        now: Instant,
        allowed: Option<&[String]>,
    ) -> GatewayResponse {
        let mut chat_req: ChatRequest = match serde_json::from_slice(&req.body) {
            Ok(r) => r,
            Err(e) => {
                return HttpResponse::error(
                    400,
                    format!("invalid request body: {e}"),
                    "invalid_request_error",
                )
                .into();
            }
        };

        // Apply registry default generation settings to fields the client
        // omitted. Client-supplied values always win. Done once per request so
        // every candidate (and streaming) sees the same effective request.
        apply_default_generation(&mut chat_req, &registry.settings.default_generation);

        // Opt-in response cache (non-streaming chat only).
        let cache_key: Option<String> = if chat_req.stream || self.cache_config.is_none() {
            None
        } else {
            let serialized = serde_json::to_string(&chat_req).unwrap_or_default();
            Some(format!(
                "chat:{}:{}",
                chat_req.model,
                remote_keys::sha256_hex(serialized.as_bytes())
            ))
        };
        if let (Some(key), Some(cfg)) = (cache_key.as_deref(), self.cache_config.as_ref()) {
            let ttl = cfg.ttl;
            let hit = self
                .cache_map
                .get(key)
                .filter(|entry| entry.stored_at.elapsed() < ttl)
                .cloned();
            if let Some(entry) = hit {
                let resp = HttpResponse {
                    status: entry.status,
                    headers: entry.headers,
                    body: entry.body,
                }
                .with_header("x-umr-cache", "hit");
                return GatewayResponse::from_http(resp);
            }
            self.cache_map.remove(key);
        }

        let caller = parse_caller_headers(&req.headers);
        let streaming = chat_req.stream;
        let template_for = |model_id: Option<&str>,
                            provider: Option<&str>,
                            protocol: Option<&str>,
                            attempts: usize|
         -> CompletedRequest {
            CompletedRequest {
                requested_model: chat_req.model.clone(),
                model_id: model_id.map(str::to_string),
                provider: provider.map(str::to_string),
                protocol: protocol.map(str::to_string),
                streaming,
                status: CompletionStatus::Success,
                completeness: Completeness::Complete,
                usage: None,
                duration_ms: 0,
                ttft_ms: None,
                tokens_per_second: None,
                attempts: attempts.min(u32::MAX as usize) as u32,
                fallback_used: attempts > 1,
                session_id: caller.session_id.clone(),
                agent_id: caller.agent_id.clone(),
                generation_id: None,
                response_model: None,
                finish_reason: None,
                upstream_provider: None,
                occurred_at: String::new(),
                error: None,
            }
        };
        let mut candidates = resolve_candidates(&chat_req.model, registry, streaming);
        if let Some(list) = allowed {
            let before = candidates.len();
            candidates.retain(|cand| list.iter().any(|a| a == &cand.key));
            if before > 0 && candidates.is_empty() {
                return HttpResponse::error(
                    403,
                    format!("model {} is not allowed for this API key", chat_req.model),
                    "permission_error",
                )
                .into();
            }
        }
        if candidates.is_empty() {
            let message = format!("no deployment for {}", chat_req.model);
            record_upstream_error(
                &self.sink,
                template_for(None, None, None, 0),
                now,
                message.clone(),
            );
            return HttpResponse::error(404, message, "invalid_request_error").into();
        }

        // Deterministic ranked order: Local > Network > Hosted (stable), then
        // rotate the starting point per model for round-robin.
        let mut ranked = candidates;
        ranked.sort_by_key(|c| kind_rank(c.provider.kind));
        let ordered: Vec<&Candidate> = {
            let counter = self.rr.entry(chat_req.model.clone()).or_insert(0);
            let start = *counter;
            *counter = counter.wrapping_add(1);
            rotate_ranking(&ranked, start)
        };

        let mut attempts: usize = 0;
        let mut last_error = String::new();
        let mut unsupported_stream_protocol: Option<String> = None;
        let mut last_model_id: Option<String> = None;
        let mut last_provider: Option<String> = None;
        let mut last_protocol: Option<String> = None;
        let mut last_identity = ResponseIdentity::default();

        for cand in ordered {
            let provider_key = cand.deployment.provider.as_str();
            if !self.breaker.allow(provider_key, now) {
                last_error = format!("provider `{provider_key}` circuit is open");
                continue;
            }

            if streaming
                && !is_openai_stream_protocol(cand.protocol())
                && StreamProtocol::from_protocol_id(cand.protocol()).is_none()
            {
                let protocol = cand.protocol().to_string();
                last_error = format!(
                    "streaming is not supported for protocol `{protocol}` (provider `{provider_key}`)"
                );
                unsupported_stream_protocol = Some(protocol);
                continue;
            }

            attempts += 1;
            last_model_id = Some(cand.deployment.model_id.clone());
            last_provider = Some(provider_key.to_string());
            last_protocol = Some(cand.protocol().to_string());

            let Some(codec) = codec_for(cand.protocol()) else {
                self.breaker.record_failure(provider_key, now);
                last_error = format!(
                    "unsupported protocol `{}` for provider `{provider_key}`",
                    cand.protocol()
                );
                continue;
            };

            let mut upstream_req = chat_req.clone();
            upstream_req.model = cand.deployment.model_id.clone();
            if streaming {
                upstream_req.stream = true;
            }
            let encoded = match codec.encode_request(&upstream_req) {
                Ok(e) => e,
                Err(e) => {
                    // Local encode failure: not a provider availability signal.
                    last_error = format!("provider `{provider_key}` encode error: {e}");
                    continue;
                }
            };

            let resolved_secret = match &cand.provider.authentication {
                Authentication::Bearer { secret_ref } | Authentication::Basic { secret_ref } => {
                    match resolve_secret(secrets, secret_ref) {
                        Ok(secret) => Some(secret),
                        Err(e) => {
                            // Missing/unreadable local credential is a config
                            // issue, not a provider fault: do not trip the
                            // circuit breaker for it.
                            last_error =
                                format!("provider `{provider_key}` secret resolution failed: {e}");
                            continue;
                        }
                    }
                }
                Authentication::None | Authentication::Other(_) => None,
            };

            let mut headers: Vec<AuthHeader> =
                auth_headers(&cand.provider.authentication, resolved_secret.as_deref());
            if is_opencode_hosted(provider_key, &cand.provider.base_url) {
                headers.push(AuthHeader {
                    name: "x-opencode-session".to_string(),
                    value: opencode_session_id(),
                });
            }
            let url = if streaming {
                route_url_stream(cand)
            } else {
                route_url(cand)
            };

            if streaming {
                let TransportStream {
                    status,
                    mut body,
                    headers: resp_headers,
                } = match transport.post_stream(&url, &headers, &encoded.payload) {
                    Ok(s) => s,
                    Err(e) => {
                        self.breaker.record_failure(provider_key, now);
                        last_error = format!("provider `{provider_key}` transport error: {e}");
                        continue;
                    }
                };

                if (200..300).contains(&status) {
                    self.breaker.record_success(provider_key);
                    // Non-OpenAI upstream streams are translated into OpenAI
                    // `chat.completion.chunk` SSE events; the usage-tracking
                    // reader sits outside the translator and sees the emitted
                    // OpenAI-shaped usage chunk.
                    let body: Box<dyn Read + Send> = if is_openai_stream_protocol(cand.protocol()) {
                        body
                    } else {
                        let stream_protocol = StreamProtocol::from_protocol_id(cand.protocol())
                            .unwrap_or(StreamProtocol::Anthropic);
                        Box::new(TranslatedStreamReader::new(
                            body,
                            stream_protocol,
                            chat_req.model.clone(),
                        ))
                    };
                    let tracked = UsageTrackingReader::new(
                        body,
                        Arc::clone(&self.usage),
                        provider_key,
                        cand.deployment.pricing.clone(),
                        now,
                    )
                    .with_model(cand.deployment.model_id.clone());
                    let mut headers = vec![
                        ("Content-Type".to_string(), "text/event-stream".to_string()),
                        ("Cache-Control".to_string(), "no-cache".to_string()),
                        ("x-umr-attempts".to_string(), attempts.to_string()),
                    ];
                    if !encoded.report.unsupported.is_empty() {
                        let list = encoded
                            .report
                            .unsupported
                            .iter()
                            .map(feature_label)
                            .collect::<Vec<_>>()
                            .join(",");
                        headers.push(("x-umr-unsupported".to_string(), list));
                    }
                    let mut template = template_for(
                        last_model_id.as_deref(),
                        last_provider.as_deref(),
                        last_protocol.as_deref(),
                        attempts,
                    );
                    ResponseIdentity::from_response(&resp_headers, None).apply_to(&mut template);
                    let sink = Arc::clone(&self.sink);
                    let body: Box<dyn Read + Send> = Box::new(SinkStreamReader::new(
                        Box::new(tracked),
                        sink,
                        template,
                        now,
                    ));
                    return GatewayResponse::stream(200, headers, body);
                } else if (400..500).contains(&status) && status != 429 {
                    // Client error before streaming starts: do not retry and do
                    // not trip the provider circuit breaker (a malformed client
                    // request is not a provider fault).
                    let body_text = read_body_limited(&mut *body, 64 * 1024);
                    let body_value = serde_json::from_str::<Value>(&body_text).ok();
                    let identity =
                        ResponseIdentity::from_response(&resp_headers, body_value.as_ref());
                    let mut template = template_for(
                        last_model_id.as_deref(),
                        last_provider.as_deref(),
                        last_protocol.as_deref(),
                        attempts,
                    );
                    identity.apply_to(&mut template);
                    record_upstream_error(
                        &self.sink,
                        template,
                        now,
                        format!("upstream returned status {status}"),
                    );
                    return GatewayResponse::from_http(upstream_error_response(
                        status, &body_text, attempts,
                    ));
                } else {
                    // 5xx, 429, or any other non-2xx: retry the next candidate.
                    // 429 (rate limit / quota) is not a provider fault: it does
                    // not trip the circuit breaker.
                    if status != 429 {
                        self.breaker.record_failure(provider_key, now);
                    }
                    let body_text = read_body_limited(&mut *body, 64 * 1024);
                    last_identity = ResponseIdentity::from_response(&resp_headers, None);
                    last_error = upstream_failure_message(provider_key, status, &body_text);
                    continue;
                }
            }

            let upstream = match transport.post_json(&url, &headers, &encoded.payload) {
                Ok(r) => r,
                Err(e) => {
                    self.breaker.record_failure(provider_key, now);
                    last_error = format!("provider `{provider_key}` transport error: {e}");
                    continue;
                }
            };

            let status = upstream.status;
            if (200..300).contains(&status) {
                let parsed: Result<Value, _> = serde_json::from_str(&upstream.body);
                let Ok(value) = parsed else {
                    self.breaker.record_failure(provider_key, now);
                    last_identity = ResponseIdentity::from_response(&upstream.headers, None);
                    last_error = format!("provider `{provider_key}` returned non-JSON 2xx body");
                    continue;
                };
                let identity = ResponseIdentity::from_response(&upstream.headers, Some(&value));
                match codec.decode_response(&value) {
                    Ok(chat_response) => {
                        self.breaker.record_success(provider_key);
                        {
                            let mut guard = match self.usage.lock() {
                                Ok(g) => g,
                                Err(poisoned) => poisoned.into_inner(),
                            };
                            guard.record_with_model(
                                Some(cand.deployment.model_id.as_str()),
                                provider_key,
                                chat_response.usage.as_ref(),
                                cand.deployment.pricing.as_ref(),
                                now.elapsed(),
                            );
                        }
                        let usage = chat_response.usage.clone();
                        let completeness = if usage.is_some() {
                            Completeness::Complete
                        } else {
                            Completeness::Partial
                        };
                        let mut template = template_for(
                            last_model_id.as_deref(),
                            last_provider.as_deref(),
                            last_protocol.as_deref(),
                            attempts,
                        );
                        identity.apply_to(&mut template);
                        let event = finalize_event(
                            template,
                            now,
                            CompletionStatus::Success,
                            completeness,
                            usage,
                            None,
                            None,
                        );
                        self.sink.record(&event);
                        let mut body = serde_json::to_value(&chat_response)
                            .unwrap_or_else(|_| json!({ "choices": [] }));
                        if let Some(obj) = body.as_object_mut() {
                            obj.entry("object".to_string())
                                .or_insert_with(|| json!("chat.completion"));
                        }
                        let mut response = HttpResponse::json(200, &body)
                            .with_header("x-umr-attempts", attempts.to_string());
                        if !encoded.report.unsupported.is_empty() {
                            let list = encoded
                                .report
                                .unsupported
                                .iter()
                                .map(feature_label)
                                .collect::<Vec<_>>()
                                .join(",");
                            response = response.with_header("x-umr-unsupported", list);
                        }
                        if let (Some(key), Some(cfg)) =
                            (cache_key.clone(), self.cache_config.clone())
                        {
                            if self.cache_map.len() >= cfg.max_entries {
                                if let Some(oldest) = self
                                    .cache_map
                                    .iter()
                                    .min_by_key(|(_, e)| e.stored_at)
                                    .map(|(k, _)| k.clone())
                                {
                                    self.cache_map.remove(&oldest);
                                }
                            }
                            let mut stored = response.clone();
                            stored
                                .headers
                                .retain(|(k, _)| !k.eq_ignore_ascii_case("x-umr-cache"));
                            self.cache_map.insert(
                                key,
                                CacheEntry {
                                    status: stored.status,
                                    headers: stored.headers,
                                    body: stored.body,
                                    stored_at: Instant::now(),
                                },
                            );
                            response = response.with_header("x-umr-cache", "miss");
                        }
                        return GatewayResponse::from_http(response);
                    }
                    Err(e) => {
                        self.breaker.record_failure(provider_key, now);
                        last_identity = identity;
                        last_error = format!("provider `{provider_key}` decode error: {e}");
                        continue;
                    }
                }
            } else if (400..500).contains(&status) && status != 429 {
                // Client error: do not retry further candidates and do not trip
                // the provider circuit breaker (not a provider fault).
                let body_value = serde_json::from_str::<Value>(&upstream.body).ok();
                let identity =
                    ResponseIdentity::from_response(&upstream.headers, body_value.as_ref());
                let mut template = template_for(
                    last_model_id.as_deref(),
                    last_provider.as_deref(),
                    last_protocol.as_deref(),
                    attempts,
                );
                identity.apply_to(&mut template);
                record_upstream_error(
                    &self.sink,
                    template,
                    now,
                    format!("upstream returned status {status}"),
                );
                return GatewayResponse::from_http(upstream_error_response(
                    status,
                    &upstream.body,
                    attempts,
                ));
            } else {
                // 5xx, 429, or any other non-2xx: retry the next candidate.
                // 429 (rate limit / quota) does not trip the circuit breaker.
                if status != 429 {
                    self.breaker.record_failure(provider_key, now);
                }
                let body_value = serde_json::from_str::<Value>(&upstream.body).ok();
                last_identity =
                    ResponseIdentity::from_response(&upstream.headers, body_value.as_ref());
                last_error = upstream_failure_message(provider_key, status, &upstream.body);
                continue;
            }
        }

        if attempts == 0 {
            if let Some(protocol) = unsupported_stream_protocol {
                record_upstream_error(
                    &self.sink,
                    template_for(None, None, None, attempts),
                    now,
                    format!("streaming is not supported for protocol `{protocol}`"),
                );
                return GatewayResponse::from_http(
                    HttpResponse::error(
                        501,
                        format!("streaming is not supported for protocol `{protocol}`"),
                        "invalid_request_error",
                    )
                    .with_header("x-umr-attempts", "0"),
                );
            }
        }

        let status = if attempts == 0 { 503 } else { 502 };
        let mut message = format!("all candidates failed after {attempts} attempt(s)");
        if !last_error.is_empty() {
            message.push_str(": ");
            message.push_str(&last_error);
        }
        let event_error = if last_error.is_empty() {
            format!("all candidates failed after {attempts} attempt(s)")
        } else {
            last_error
        };
        let mut template = template_for(
            last_model_id.as_deref(),
            last_provider.as_deref(),
            last_protocol.as_deref(),
            attempts,
        );
        last_identity.apply_to(&mut template);
        record_upstream_error(&self.sink, template, now, event_error);
        GatewayResponse::from_http(
            HttpResponse::error(status, message, "upstream_error")
                .with_header("x-umr-attempts", attempts.to_string()),
        )
    }
}

/// Emit one `UpstreamError` completed-request event with no usage data.
fn record_upstream_error(
    sink: &Arc<dyn UsageSink>,
    template: CompletedRequest,
    started: Instant,
    error: String,
) {
    let event = finalize_event(
        template,
        started,
        CompletionStatus::UpstreamError,
        Completeness::Partial,
        None,
        None,
        Some(sanitize_error(&error)),
    );
    sink.record(&event);
}

/// Fill any unset sampling/generation fields on `req` from registry defaults.
/// Client-supplied values are never overwritten.
fn apply_default_generation(
    req: &mut ChatRequest,
    defaults: &umr_core::registry::DefaultGeneration,
) {
    if req.temperature.is_none() {
        req.temperature = defaults.temperature.map(|v| v as f32);
    }
    if req.top_p.is_none() {
        req.top_p = defaults.top_p.map(|v| v as f32);
    }
    if req.top_k.is_none() {
        req.top_k = defaults.top_k;
    }
    if req.repetition_penalty.is_none() {
        req.repetition_penalty = defaults.repetition_penalty.map(|v| v as f32);
    }
    if req.max_tokens.is_none() {
        req.max_tokens = defaults.max_tokens;
    }
}

/// Streaming passthrough is implemented only for OpenAI-compatible upstream
/// protocols; other protocols must not silently ignore `stream: true`.
fn is_openai_stream_protocol(protocol: &umr_core::protocol::ProtocolId) -> bool {
    protocol == &umr_core::protocol::ProtocolId::openai_chat()
        || protocol == &umr_core::protocol::ProtocolId::openai_compatible()
}

/// Read a bounded prefix of an upstream body (used to surface a 4xx error body
/// received before streaming begins). Stops on EOF, error or `limit` bytes;
/// never panics.
fn read_body_limited(reader: &mut dyn Read, limit: usize) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    while buf.len() < limit {
        let remaining = limit - buf.len();
        let to_read = remaining.min(chunk.len());
        match reader.read(&mut chunk[..to_read]) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn kind_rank(kind: ProviderKind) -> u8 {
    match kind {
        ProviderKind::Local => 0,
        ProviderKind::Network => 1,
        ProviderKind::Hosted => 2,
    }
}

/// OpenCode-hosted inference (`opencode-go` / `opencode` / any `opencode.ai`
/// endpoint) requires a per-conversation `x-opencode-session` routing header.
fn is_opencode_hosted(provider_key: &str, base_url: &str) -> bool {
    provider_key == "opencode-go" || provider_key == "opencode" || base_url.contains("opencode.ai")
}

/// Human-readable upstream error text from an error response body
/// (OpenAI-style `error.message`, a plain `message`, an `error` string, or a
/// short raw excerpt). Never includes headers or credentials.
fn upstream_error_text(body: &str) -> Option<String> {
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        if let Some(m) = v
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
        {
            return Some(m.to_string());
        }
        if let Some(m) = v.get("message").and_then(Value::as_str) {
            return Some(m.to_string());
        }
        if let Some(m) = v.get("error").and_then(Value::as_str) {
            return Some(m.to_string());
        }
    }
    Some(trimmed.chars().take(200).collect())
}

/// `last_error` text for a failed upstream call, including the upstream message.
fn upstream_failure_message(provider_key: &str, status: u16, body: &str) -> String {
    match upstream_error_text(body) {
        Some(msg) => format!("provider `{provider_key}` returned status {status}: {msg}"),
        None => format!("provider `{provider_key}` returned status {status}"),
    }
}

/// Unique session id for the `x-opencode-session` routing header.
fn opencode_session_id() -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("umr-{t:x}-{n:x}")
}

/// Case-insensitive header lookup on an [`HttpRequest`].
fn header_value<'a>(req: &'a HttpRequest, name: &str) -> Option<&'a str> {
    req.headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// Extract the bearer token from `Authorization: Bearer <token>`.
fn bearer_token(req: &HttpRequest) -> Option<String> {
    let raw = header_value(req, "authorization")?.trim();
    let (scheme, rest) = raw.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = rest.trim();
    if token.is_empty() {
        None
    } else {
        Some(token.to_string())
    }
}

fn method_not_allowed(allow: &str) -> HttpResponse {
    HttpResponse::error(405, "method not allowed", "invalid_request_error")
        .with_header("Allow", allow)
}

fn feature_label(feature: &Feature) -> String {
    match feature {
        Feature::Tools => "tools".to_string(),
        Feature::ToolChoice => "tool-choice".to_string(),
        Feature::Reasoning => "reasoning".to_string(),
        Feature::Vision => "vision".to_string(),
        Feature::Audio => "audio".to_string(),
        Feature::Streaming => "streaming".to_string(),
        Feature::StructuredOutput => "structured-output".to_string(),
        Feature::Other(other) => other.clone(),
    }
}

fn upstream_error_response(status: u16, body: &str, attempts: usize) -> HttpResponse {
    let mut response = match serde_json::from_str::<Value>(body) {
        Ok(value) if value.is_object() => HttpResponse::json(status, &value),
        _ => {
            let snippet: String = body.chars().take(500).collect();
            HttpResponse::error(
                status,
                format!("upstream returned {status}: {snippet}"),
                "upstream_error",
            )
        }
    };
    response
        .headers
        .push(("x-umr-attempts".to_string(), attempts.to_string()));
    response
}

// ---------------------------------------------------------------------------
// Blocking accept loop + in-process start/stop control handle
// ---------------------------------------------------------------------------

/// Poll interval used while the accept loop waits for a new connection or a
/// stop request.
const ACCEPT_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Run the blocking HTTP server on `listener` until the process exits or the
/// listener fails.
///
/// Each connection is handled on its own thread with the shared [`Gateway`]
/// behind a mutex. Read/write timeouts are set so a slow client cannot hang a
/// worker forever; malformed requests receive a JSON error rather than a panic.
/// The registry is only read — the gateway never writes it.
///
/// For an in-process server that can be stopped again (e.g. from `umr-api`)
/// use [`spawn`], which returns a [`GatewayHandle`].
pub fn serve(
    listener: TcpListener,
    registry: Registry,
    transport: Arc<dyn ChatTransport>,
    secrets: Arc<dyn SecretStoreBackend>,
) -> io::Result<()> {
    serve_with_sink(listener, registry, transport, secrets, Arc::new(NoopSink))
}

/// Like [`serve`], but installs a completed-request [`UsageSink`].
///
/// Existing callers of [`serve`] are unchanged and use the no-op sink.
pub fn serve_with_sink(
    listener: TcpListener,
    registry: Registry,
    transport: Arc<dyn ChatTransport>,
    secrets: Arc<dyn SecretStoreBackend>,
    sink: Arc<dyn UsageSink>,
) -> io::Result<()> {
    serve_with_sink_and_auth(listener, registry, transport, secrets, sink, None)
}

/// Like [`serve_with_sink`], but with optional remote-access auth
/// (bearer tokens + per-key deployment allow-lists).
pub fn serve_with_sink_and_auth(
    listener: TcpListener,
    registry: Registry,
    transport: Arc<dyn ChatTransport>,
    secrets: Arc<dyn SecretStoreBackend>,
    sink: Arc<dyn UsageSink>,
    auth: Option<GatewayRemoteAuth>,
) -> io::Result<()> {
    serve_with_options(
        listener,
        registry,
        transport,
        secrets,
        sink,
        GatewayOptions {
            remote_auth: auth,
            ..GatewayOptions::default()
        },
    )
}

/// Serve with opt-in gateway features (remote auth, response cache, batching).
pub fn serve_with_options(
    listener: TcpListener,
    registry: Registry,
    transport: Arc<dyn ChatTransport>,
    secrets: Arc<dyn SecretStoreBackend>,
    sink: Arc<dyn UsageSink>,
    options: GatewayOptions,
) -> io::Result<()> {
    // A never-set stop flag keeps `serve_with_sink` running until an accept error.
    let stop = Arc::new(AtomicBool::new(false));
    let mut gateway = Gateway::with_sink(sink);
    gateway.set_remote_auth(options.remote_auth);
    if let Some(cache) = options.cache {
        gateway = gateway.with_cache(cache);
    }
    let gateway = Arc::new(Mutex::new(gateway));
    let batch = if options.batch {
        Some(Arc::new(BatchCoalescer::new()))
    } else {
        None
    };
    accept_loop(
        listener, &stop, registry, transport, secrets, gateway, batch,
    )
}

/// Like [`serve`], but with optional remote-access auth.
pub fn serve_with_auth(
    listener: TcpListener,
    registry: Registry,
    transport: Arc<dyn ChatTransport>,
    secrets: Arc<dyn SecretStoreBackend>,
    auth: Option<GatewayRemoteAuth>,
) -> io::Result<()> {
    serve_with_sink_and_auth(
        listener,
        registry,
        transport,
        secrets,
        Arc::new(NoopSink),
        auth,
    )
}

/// Handle to a gateway server started with [`spawn`].
///
/// The caller holds the handle to query the bound address ([`local_addr`],
/// [`url`]), check whether the accept loop is still alive ([`is_running`]) and
/// shut the gateway down again with [`stop`]. `stop(&mut self)` is idempotent
/// and joins the accept thread; dropping the handle without calling `stop`
/// only signals the accept thread to exit (it is not joined).
///
/// [`local_addr`]: GatewayHandle::local_addr
/// [`url`]: GatewayHandle::url
/// [`is_running`]: GatewayHandle::is_running
/// [`stop`]: GatewayHandle::stop
#[derive(Debug)]
pub struct GatewayHandle {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    /// Shared in-memory usage aggregate, cloned from the live [`Gateway`] so
    /// the handle can expose live stats without locking the gateway itself.
    usage: Arc<Mutex<UsageStats>>,
}

impl GatewayHandle {
    /// Socket address the gateway listener is bound to (e.g. `127.0.0.1:PORT`).
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Base URL of the gateway (e.g. `http://127.0.0.1:PORT`).
    pub fn url(&self) -> String {
        match self.addr {
            SocketAddr::V4(v4) => format!("http://{}", v4),
            SocketAddr::V6(v6) => format!("http://[{}]", v6),
        }
    }

    /// Whether the gateway accept loop is still running. Returns `false` once
    /// [`GatewayHandle::stop`] has been called or the accept thread has exited.
    pub fn is_running(&self) -> bool {
        if self.stop.load(Ordering::SeqCst) {
            return false;
        }
        match self.join.as_ref() {
            Some(join) => !join.is_finished(),
            None => false,
        }
    }

    /// Snapshot of the live in-memory usage/cost/latency aggregate collected by
    /// the running gateway. Same semantics as [`Gateway::usage_stats`]: clones
    /// under the mutex and recovers from a poisoned lock without panicking.
    pub fn usage_stats(&self) -> UsageStats {
        let guard = match self.usage.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.clone()
    }

    /// Signal the accept loop to stop and wait for its thread to finish.
    ///
    /// Idempotent: a second call is a no-op. In-flight connection threads are
    /// not force-killed; they finish their current request (bounded by the
    /// per-connection read/write timeouts).
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for GatewayHandle {
    fn drop(&mut self) {
        // Signal the accept loop; do not block on joining in drop.
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// Bind an already-created `listener` to a background accept thread and return
/// a [`GatewayHandle`] that controls it.
///
/// The listener is switched to non-blocking mode; the accept loop polls every
/// [`ACCEPT_POLL_INTERVAL`] and exits promptly once [`GatewayHandle::stop`] is
/// called. Accepted connections are switched back to blocking mode and served
/// exactly like [`serve`]. Errors from the accept loop after the handle is
/// returned simply end the loop.
///
pub fn spawn(
    listener: TcpListener,
    registry: Registry,
    transport: Arc<dyn ChatTransport>,
    secrets: Arc<dyn SecretStoreBackend>,
) -> io::Result<GatewayHandle> {
    spawn_with_sink(listener, registry, transport, secrets, Arc::new(NoopSink))
}

/// Like [`spawn`], but installs a completed-request [`UsageSink`].
///
/// Existing callers of [`spawn`] are unchanged and use the no-op sink.
pub fn spawn_with_sink(
    listener: TcpListener,
    registry: Registry,
    transport: Arc<dyn ChatTransport>,
    secrets: Arc<dyn SecretStoreBackend>,
    sink: Arc<dyn UsageSink>,
) -> io::Result<GatewayHandle> {
    spawn_with_sink_and_auth(listener, registry, transport, secrets, sink, None)
}

/// Like [`spawn_with_sink`], but with optional remote-access auth.
pub fn spawn_with_sink_and_auth(
    listener: TcpListener,
    registry: Registry,
    transport: Arc<dyn ChatTransport>,
    secrets: Arc<dyn SecretStoreBackend>,
    sink: Arc<dyn UsageSink>,
    auth: Option<GatewayRemoteAuth>,
) -> io::Result<GatewayHandle> {
    spawn_with_sink_and_options(
        listener,
        registry,
        transport,
        secrets,
        sink,
        GatewayOptions {
            remote_auth: auth,
            ..GatewayOptions::default()
        },
    )
}

/// Spawn with opt-in gateway features (remote auth, response cache, batching).
pub fn spawn_with_sink_and_options(
    listener: TcpListener,
    registry: Registry,
    transport: Arc<dyn ChatTransport>,
    secrets: Arc<dyn SecretStoreBackend>,
    sink: Arc<dyn UsageSink>,
    options: GatewayOptions,
) -> io::Result<GatewayHandle> {
    let addr = listener.local_addr()?;
    listener.set_nonblocking(true)?;
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = Arc::clone(&stop);
    let mut gateway = Gateway::with_sink(sink);
    gateway.set_remote_auth(options.remote_auth);
    if let Some(cache) = options.cache {
        gateway = gateway.with_cache(cache);
    }
    let usage = Arc::clone(&gateway.usage);
    let gateway = Arc::new(Mutex::new(gateway));
    let batch = if options.batch {
        Some(Arc::new(BatchCoalescer::new()))
    } else {
        None
    };
    let join = std::thread::Builder::new()
        .name("umr-gateway".to_string())
        .spawn(move || {
            let _ = accept_loop(
                listener,
                &thread_stop,
                registry,
                transport,
                secrets,
                gateway,
                batch,
            );
        })?;
    Ok(GatewayHandle {
        addr,
        stop,
        join: Some(join),
        usage,
    })
}

/// Like [`spawn`], but with optional remote-access auth.
pub fn spawn_with_auth(
    listener: TcpListener,
    registry: Registry,
    transport: Arc<dyn ChatTransport>,
    secrets: Arc<dyn SecretStoreBackend>,
    auth: Option<GatewayRemoteAuth>,
) -> io::Result<GatewayHandle> {
    spawn_with_sink_and_auth(
        listener,
        registry,
        transport,
        secrets,
        Arc::new(NoopSink),
        auth,
    )
}

fn accept_loop(
    listener: TcpListener,
    stop: &AtomicBool,
    registry: Registry,
    transport: Arc<dyn ChatTransport>,
    secrets: Arc<dyn SecretStoreBackend>,
    gateway: Arc<Mutex<Gateway>>,
    batch: Option<Arc<BatchCoalescer>>,
) -> io::Result<()> {
    listener.set_nonblocking(true)?;
    let registry = Arc::new(registry);
    while !stop.load(Ordering::SeqCst) {
        let stream = match listener.accept() {
            Ok((stream, _peer)) => stream,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(ACCEPT_POLL_INTERVAL);
                continue;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        // Accepted sockets are blocking independently of the listener on most
        // platforms, but set it explicitly so per-connection handling always
        // uses blocking reads/writes with timeouts.
        let _ = stream.set_nonblocking(false);
        let registry = Arc::clone(&registry);
        let transport = Arc::clone(&transport);
        let secrets = Arc::clone(&secrets);
        let gateway = Arc::clone(&gateway);
        let batch = batch.clone();
        let _ = std::thread::Builder::new()
            .name("umr-gateway-conn".to_string())
            .spawn(move || {
                let _ = handle_connection(
                    stream,
                    &registry,
                    transport.as_ref(),
                    secrets.as_ref(),
                    &gateway,
                    batch.as_ref(),
                );
            });
    }
    Ok(())
}

fn handle_connection(
    mut stream: TcpStream,
    registry: &Registry,
    transport: &dyn ChatTransport,
    secrets: &dyn SecretStoreBackend,
    gateway: &Mutex<Gateway>,
    batch: Option<&Arc<BatchCoalescer>>,
) -> io::Result<()> {
    let _ = stream.set_read_timeout(Some(CONNECTION_TIMEOUT));
    let _ = stream.set_write_timeout(Some(CONNECTION_TIMEOUT));
    let outcome = match parse_http_request(&mut stream) {
        Ok(req) => dispatch_request(&req, registry, transport, secrets, gateway, batch),
        Err(err) => GatewayResponse::from_http(HttpResponse::error(
            err.status,
            err.message,
            "invalid_request_error",
        )),
    };
    match outcome.stream {
        Some(mut body) => {
            write_stream_response(&mut stream, outcome.status, &outcome.headers, &mut *body)
        }
        None => {
            let response = HttpResponse {
                status: outcome.status,
                headers: outcome.headers,
                body: outcome.body,
            };
            write_http_response(&mut stream, &response)
        }
    }
}

/// Execute one parsed request, optionally through the request-batching
/// coalescer (singleflight for identical concurrent non-streaming chat calls).
fn dispatch_request(
    req: &HttpRequest,
    registry: &Registry,
    transport: &dyn ChatTransport,
    secrets: &dyn SecretStoreBackend,
    gateway: &Mutex<Gateway>,
    batch: Option<&Arc<BatchCoalescer>>,
) -> GatewayResponse {
    let begin = batch.and_then(|coalescer| {
        BatchCoalescer::key_for(req).map(|key| (Arc::clone(coalescer), coalescer.begin(key)))
    });
    match begin {
        Some((_, BatchBegin::Wait(slot))) => {
            let stored = BatchCoalescer::wait(&slot);
            let resp = HttpResponse {
                status: stored.status,
                headers: stored.headers,
                body: stored.body,
            }
            .with_header("x-umr-batch", "coalesced");
            GatewayResponse::from_http(resp)
        }
        Some((coalescer, BatchBegin::Lead { key, slot })) => {
            let out = {
                let mut guard = match gateway.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                guard.handle(req, registry, transport, secrets)
            };
            coalescer.finish(&key, &slot, &out);
            out
        }
        None => {
            let mut guard = match gateway.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard.handle(req, registry, transport, secrets)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::VecDeque;
    use std::io::Cursor;
    use std::sync::Mutex;

    use umr_core::deployment::{Deployment, Pricing};
    use umr_core::model::Model;
    use umr_core::protocol::ProtocolId;
    use umr_core::provider::Provider;
    use umr_core::secret::SecretRef;
    use umr_secrets::InMemorySecretStore;

    use crate::transport::{TransportError, TransportStream, UpstreamResponse};

    // -- HTTP codec tests ---------------------------------------------------

    fn parse(raw: &[u8]) -> Result<HttpRequest, HttpParseError> {
        let mut cursor = Cursor::new(raw);
        parse_http_request(&mut cursor)
    }

    #[test]
    fn parses_simple_get_request() {
        let req = parse(b"GET /v1/models HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
        assert_eq!(req.method, "GET");
        assert_eq!(req.path, "/v1/models");
        assert_eq!(req.header("host"), Some("localhost"));
        assert_eq!(req.header("HOST"), Some("localhost"));
        assert!(req.body.is_empty());
    }

    #[test]
    fn parses_post_with_content_length_body() {
        let raw = b"POST /v1/chat/completions HTTP/1.1\r\nContent-Type: application/json\r\nContent-Length: 14\r\n\r\n{\"hello\":true}";
        let req = parse(raw).unwrap();
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/v1/chat/completions");
        assert_eq!(req.header("content-type"), Some("application/json"));
        assert_eq!(req.body, b"{\"hello\":true}");
    }

    #[test]
    fn rejects_malformed_request_line() {
        let err = parse(b"NOPE\r\n\r\n").unwrap_err();
        assert_eq!(err.status, 400);
        let err = parse(b"GET /v1/models WHAT\r\n\r\n").unwrap_err();
        assert_eq!(err.status, 400);
    }

    #[test]
    fn rejects_incomplete_headers_and_body() {
        let err = parse(b"GET /v1/models HTTP/1.1\r\nHost: x\r\n").unwrap_err();
        assert_eq!(err.status, 400);
        let err = parse(b"POST /v1/chat/completions HTTP/1.1\r\nContent-Length: 5\r\n\r\nab")
            .unwrap_err();
        assert_eq!(err.status, 400);
    }

    #[test]
    fn rejects_malformed_header_line() {
        let err = parse(b"GET / HTTP/1.1\r\nnot-a-header\r\n\r\n").unwrap_err();
        assert_eq!(err.status, 400);
    }

    #[test]
    fn rejects_invalid_content_length() {
        let err = parse(b"POST / HTTP/1.1\r\nContent-Length: abc\r\n\r\n").unwrap_err();
        assert_eq!(err.status, 400);
    }

    #[test]
    fn rejects_oversized_content_length_with_413() {
        let raw = format!(
            "POST / HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY_BYTES + 1
        );
        let err = parse(raw.as_bytes()).unwrap_err();
        assert_eq!(err.status, 413);
    }

    #[test]
    fn rejects_chunked_transfer_encoding() {
        let err =
            parse(b"POST /v1/chat/completions HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n")
                .unwrap_err();
        assert_eq!(err.status, 400);
        assert!(err.message.to_ascii_lowercase().contains("chunked"));
    }

    #[test]
    fn writes_response_with_content_length_and_connection_close() {
        let mut out = Vec::new();
        let resp = HttpResponse::json(200, &json!({"ok": true}));
        write_http_response(&mut out, &resp).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(text.contains("Content-Type: application/json\r\n"));
        let body_bytes = serde_json::to_vec(&json!({"ok": true})).unwrap().len();
        assert!(text.contains(&format!("Content-Length: {body_bytes}\r\n")));
        assert!(text.contains("Connection: close\r\n\r\n"));
        assert!(text.ends_with("{\"ok\":true}"));
    }

    #[test]
    fn response_helpers_set_headers_and_errors() {
        let resp = HttpResponse::error(400, "bad", "invalid_request_error");
        assert_eq!(resp.status, 400);
        assert_eq!(resp.header("content-type"), Some("application/json"));
        let v: Value = serde_json::from_slice(&resp.body).unwrap();
        assert_eq!(v["error"]["message"], "bad");
        assert_eq!(v["error"]["type"], "invalid_request_error");
        let resp = resp.with_header("x-umr-attempts", "2");
        assert_eq!(resp.header("X-UMR-ATTEMPTS"), Some("2"));
    }

    // -- Gateway handler tests ---------------------------------------------

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct RecordedCall {
        url: String,
        headers: Vec<(String, String)>,
        body: Value,
    }

    struct FakeTransport {
        responses: Mutex<VecDeque<Result<UpstreamResponse, TransportError>>>,
        streams: Mutex<VecDeque<Result<TransportStream, TransportError>>>,
        calls: Mutex<Vec<RecordedCall>>,
    }

    impl FakeTransport {
        fn new(responses: Vec<Result<UpstreamResponse, TransportError>>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
                streams: Mutex::new(VecDeque::new()),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn streaming(streams: Vec<Result<TransportStream, TransportError>>) -> Self {
            Self {
                responses: Mutex::new(VecDeque::new()),
                streams: Mutex::new(streams.into()),
                calls: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<RecordedCall> {
            self.calls.lock().unwrap().clone()
        }

        fn record_call(&self, url: &str, headers: &[AuthHeader], body: &Value) {
            self.calls.lock().unwrap().push(RecordedCall {
                url: url.to_string(),
                headers: headers
                    .iter()
                    .map(|h| (h.name.clone(), h.value.clone()))
                    .collect(),
                body: body.clone(),
            });
        }
    }

    impl ChatTransport for FakeTransport {
        fn post_json(
            &self,
            url: &str,
            headers: &[AuthHeader],
            body: &Value,
        ) -> Result<UpstreamResponse, TransportError> {
            self.record_call(url, headers, body);
            self.responses
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(TransportError::Other("no queued response".to_string())))
        }

        fn post_stream(
            &self,
            url: &str,
            headers: &[AuthHeader],
            body: &Value,
        ) -> Result<TransportStream, TransportError> {
            self.record_call(url, headers, body);
            self.streams
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| Err(TransportError::Other("no queued stream".to_string())))
        }
    }

    fn ok_response(body: &Value) -> Result<UpstreamResponse, TransportError> {
        Ok(UpstreamResponse {
            status: 200,
            body: body.to_string(),
            headers: vec![],
        })
    }

    fn openai_body() -> Value {
        json!({
            "id": "chatcmpl-1",
            "model": "prov/model-a",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "hi there"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 1, "completion_tokens": 2, "total_tokens": 3}
        })
    }

    /// Registry with a single hosted openai-chat provider `p1` serving model
    /// `m1` via deployment `d1` (`p1/m1`).
    fn single_registry() -> Registry {
        let mut r = Registry::new();
        r.providers.insert(
            "p1".into(),
            Provider::hosted(
                "P1",
                ProtocolId::openai_chat(),
                "http://p1.example/v1",
                Authentication::None,
            ),
        );
        r.models.insert("m1".into(), Model::new("M1", ["misc"]));
        r.deployments
            .insert("d1".into(), Deployment::new("m1", "p1", "p1/m1"));
        r
    }

    /// Registry with two providers `p1` and `p2` (both hosted, openai-chat)
    /// serving `m1` via `d1` and `d2`.
    fn two_provider_registry() -> Registry {
        let mut r = Registry::new();
        for (id, name) in [("p1", "P1"), ("p2", "P2")] {
            r.providers.insert(
                id.into(),
                Provider::hosted(
                    name,
                    ProtocolId::openai_chat(),
                    format!("http://{id}.example/v1"),
                    Authentication::None,
                ),
            );
        }
        r.models.insert("m1".into(), Model::new("M1", ["misc"]));
        r.deployments
            .insert("d1".into(), Deployment::new("m1", "p1", "p1/m1"));
        r.deployments
            .insert("d2".into(), Deployment::new("m1", "p2", "p2/m1"));
        r
    }

    fn chat_request(model: &str) -> HttpRequest {
        let body = json!({
            "model": model,
            "messages": [{"role": "user", "content": "hello"}]
        });
        HttpRequest {
            method: "POST".to_string(),
            path: "/v1/chat/completions".to_string(),
            headers: vec![("content-type".into(), "application/json".into())],
            body: serde_json::to_vec(&body).unwrap(),
        }
    }

    fn get_models() -> HttpRequest {
        HttpRequest {
            method: "GET".to_string(),
            path: "/v1/models".to_string(),
            headers: vec![],
            body: vec![],
        }
    }

    fn body_json(resp: &GatewayResponse) -> Value {
        serde_json::from_slice(&resp.body).expect("response body is JSON")
    }

    fn get_usage() -> HttpRequest {
        HttpRequest {
            method: "GET".to_string(),
            path: "/v1/usage".to_string(),
            headers: vec![],
            body: vec![],
        }
    }

    fn stream_chat_request(model: &str) -> HttpRequest {
        let body = json!({
            "model": model,
            "messages": [{"role": "user", "content": "hello"}],
            "stream": true
        });
        HttpRequest {
            method: "POST".to_string(),
            path: "/v1/chat/completions".to_string(),
            headers: vec![("content-type".into(), "application/json".into())],
            body: serde_json::to_vec(&body).unwrap(),
        }
    }

    #[test]
    fn models_lists_available_enabled_deployments_only() {
        let mut r = single_registry();
        // Disabled provider deployment
        let mut disabled = Provider::hosted(
            "Disabled",
            ProtocolId::openai_chat(),
            "http://d.example/v1",
            Authentication::None,
        );
        disabled.enabled = false;
        r.providers.insert("p2".into(), disabled);
        r.deployments
            .insert("d2".into(), Deployment::new("m1", "p2", "p2/m1"));
        // Unavailable deployment
        let mut unavailable = Deployment::new("m1", "p1", "p1/m1-unavail");
        unavailable.available = false;
        r.deployments.insert("d3".into(), unavailable);
        // Deployment referencing unknown provider
        r.deployments
            .insert("d4".into(), Deployment::new("m1", "ghost", "ghost/m1"));

        let mut gw = Gateway::new();
        let transport = FakeTransport::new(vec![]);
        let secrets = InMemorySecretStore::new();
        let resp = gw.handle(&get_models(), &r, &transport, &secrets);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.header("content-type"), Some("application/json"));
        let v = body_json(&resp);
        assert_eq!(v["object"], "list");
        let data = v["data"].as_array().unwrap();
        assert_eq!(data.len(), 1);
        assert_eq!(data[0]["id"], "p1/m1");
        assert_eq!(data[0]["object"], "model");
        assert_eq!(data[0]["owned_by"], "p1");
    }

    fn registry_with_default_generation() -> Registry {
        let mut r = single_registry();
        r.settings.default_generation = umr_core::DefaultGeneration {
            temperature: Some(0.75),
            top_p: Some(0.5),
            top_k: Some(40),
            repetition_penalty: Some(1.25),
            max_tokens: Some(256),
        };
        r
    }

    #[test]
    fn chat_applies_default_generation_when_fields_are_absent() {
        let r = registry_with_default_generation();
        let transport = FakeTransport::new(vec![ok_response(&openai_body())]);
        let secrets = InMemorySecretStore::new();
        let mut gw = Gateway::new();
        let resp = gw.handle(&chat_request("m1"), &r, &transport, &secrets);
        assert_eq!(resp.status, 200);

        let calls = transport.calls();
        assert_eq!(calls.len(), 1);
        let body = &calls[0].body;
        assert_eq!(body["temperature"], 0.75);
        assert_eq!(body["top_p"], 0.5);
        assert_eq!(body["top_k"], 40);
        assert_eq!(body["repetition_penalty"], 1.25);
        assert_eq!(body["max_tokens"], 256);
    }

    #[test]
    fn chat_client_generation_fields_override_defaults() {
        let r = registry_with_default_generation();
        let transport = FakeTransport::new(vec![ok_response(&openai_body())]);
        let secrets = InMemorySecretStore::new();
        let mut gw = Gateway::new();
        let body = json!({
            "model": "m1",
            "messages": [{"role": "user", "content": "hello"}],
            "temperature": 0.25,
            "top_p": 0.5,
            "top_k": 5,
            "repetition_penalty": 1.5,
            "max_tokens": 64
        });
        let req = HttpRequest {
            method: "POST".to_string(),
            path: "/v1/chat/completions".to_string(),
            headers: vec![("content-type".into(), "application/json".into())],
            body: serde_json::to_vec(&body).unwrap(),
        };
        let resp = gw.handle(&req, &r, &transport, &secrets);
        assert_eq!(resp.status, 200);

        let calls = transport.calls();
        assert_eq!(calls.len(), 1);
        let body = &calls[0].body;
        assert_eq!(body["temperature"], 0.25);
        assert_eq!(body["top_p"], 0.5);
        assert_eq!(body["top_k"], 5);
        assert_eq!(body["repetition_penalty"], 1.5);
        assert_eq!(body["max_tokens"], 64);
    }

    #[test]
    fn chat_streaming_applies_default_generation() {
        let r = registry_with_default_generation();
        let stream = std::io::Cursor::new(
            b"data: {\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\ndata: [DONE]\n\n".to_vec(),
        );
        let transport = FakeTransport::streaming(vec![Ok(TransportStream {
            status: 200,
            body: Box::new(stream),
            headers: vec![],
        })]);
        let secrets = InMemorySecretStore::new();
        let mut gw = Gateway::new();
        let body = json!({
            "model": "m1",
            "messages": [{"role": "user", "content": "hello"}],
            "stream": true,
            "temperature": 0.25
        });
        let req = HttpRequest {
            method: "POST".to_string(),
            path: "/v1/chat/completions".to_string(),
            headers: vec![("content-type".into(), "application/json".into())],
            body: serde_json::to_vec(&body).unwrap(),
        };
        let resp = gw.handle(&req, &r, &transport, &secrets);
        assert_eq!(resp.status, 200);

        let calls = transport.calls();
        assert_eq!(calls.len(), 1);
        let body = &calls[0].body;
        assert_eq!(body["temperature"], 0.25);
        assert_eq!(body["top_p"], 0.5);
        assert_eq!(body["top_k"], 40);
        assert_eq!(body["repetition_penalty"], 1.25);
        assert_eq!(body["max_tokens"], 256);
    }

    #[test]
    fn chat_happy_path_uses_codec_and_reports_attempts() {
        let r = single_registry();
        let transport = FakeTransport::new(vec![ok_response(&openai_body())]);
        let secrets = InMemorySecretStore::new();
        let mut gw = Gateway::new();
        let resp = gw.handle(&chat_request("m1"), &r, &transport, &secrets);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.header("x-umr-attempts"), Some("1"));
        assert!(resp.header("x-umr-unsupported").is_none());
        let v = body_json(&resp);
        assert_eq!(v["object"], "chat.completion");
        assert_eq!(v["choices"][0]["message"]["content"], "hi there");

        let calls = transport.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].url, "http://p1.example/v1/chat/completions");
        // Upstream request model is the deployment's provider-specific model id.
        assert_eq!(calls[0].body["model"], "p1/m1");
    }

    #[test]
    fn chat_injects_bearer_secret_header_without_leaking_it() {
        let mut r = single_registry();
        r.providers.get_mut("p1").unwrap().authentication = Authentication::Bearer {
            secret_ref: SecretRef::keychain("p1"),
        };
        let secrets = InMemorySecretStore::new();
        let secret_ref = SecretRef::keychain("p1");
        secrets
            .write(secret_ref.store, &secret_ref.key, "super-secret-token")
            .unwrap();
        let transport = FakeTransport::new(vec![ok_response(&openai_body())]);
        let mut gw = Gateway::new();
        let resp = gw.handle(&chat_request("m1"), &r, &transport, &secrets);
        assert_eq!(resp.status, 200);
        let calls = transport.calls();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].headers.contains(&(
            "Authorization".to_string(),
            "Bearer super-secret-token".to_string()
        )));
        // Response body/headers never echo the token.
        let text = String::from_utf8_lossy(&resp.body);
        assert!(!text.contains("super-secret-token"));
    }

    #[test]
    fn chat_missing_secret_skips_candidate_and_fails_gracefully() {
        let mut r = single_registry();
        r.providers.get_mut("p1").unwrap().authentication = Authentication::Bearer {
            secret_ref: SecretRef::keychain("missing"),
        };
        let secrets = InMemorySecretStore::new();
        let transport = FakeTransport::new(vec![ok_response(&openai_body())]);
        let mut gw = Gateway::new();
        let resp = gw.handle(&chat_request("m1"), &r, &transport, &secrets);
        assert_eq!(resp.status, 502);
        assert_eq!(resp.header("x-umr-attempts"), Some("1"));
        assert!(transport.calls().is_empty());
        let text = String::from_utf8_lossy(&resp.body);
        assert!(!text.contains("super-secret"));
    }

    #[test]
    fn chat_falls_back_to_second_candidate_when_first_fails() {
        let r = two_provider_registry();
        let transport = FakeTransport::new(vec![
            Ok(UpstreamResponse {
                status: 500,
                body: "server error".to_string(),
                headers: vec![],
            }),
            ok_response(&openai_body()),
        ]);
        let secrets = InMemorySecretStore::new();
        let mut gw = Gateway::new();
        let resp = gw.handle(&chat_request("m1"), &r, &transport, &secrets);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.header("x-umr-attempts"), Some("2"));
        let calls = transport.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].url, "http://p1.example/v1/chat/completions");
        assert_eq!(calls[1].url, "http://p2.example/v1/chat/completions");
    }

    #[test]
    fn chat_all_candidates_fail_returns_502_with_attempts() {
        let r = two_provider_registry();
        let transport = FakeTransport::new(vec![
            Err(TransportError::Timeout),
            Ok(UpstreamResponse {
                status: 503,
                body: "unavailable".to_string(),
                headers: vec![],
            }),
        ]);
        let secrets = InMemorySecretStore::new();
        let mut gw = Gateway::new();
        let resp = gw.handle(&chat_request("m1"), &r, &transport, &secrets);
        assert_eq!(resp.status, 502);
        assert_eq!(resp.header("x-umr-attempts"), Some("2"));
        let v = body_json(&resp);
        assert_eq!(v["error"]["type"], "upstream_error");
        assert!(v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("2 attempt(s)"));
    }

    #[test]
    fn chat_unknown_model_returns_404() {
        let r = single_registry();
        let transport = FakeTransport::new(vec![]);
        let secrets = InMemorySecretStore::new();
        let mut gw = Gateway::new();
        let resp = gw.handle(&chat_request("no-such-model"), &r, &transport, &secrets);
        assert_eq!(resp.status, 404);
        let v = body_json(&resp);
        assert!(v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("no deployment for no-such-model"));
        assert!(transport.calls().is_empty());
    }

    #[test]
    fn chat_invalid_json_returns_400() {
        let r = single_registry();
        let transport = FakeTransport::new(vec![]);
        let secrets = InMemorySecretStore::new();
        let mut gw = Gateway::new();
        let req = HttpRequest {
            method: "POST".to_string(),
            path: "/v1/chat/completions".to_string(),
            headers: vec![],
            body: b"{not json".to_vec(),
        };
        let resp = gw.handle(&req, &r, &transport, &secrets);
        assert_eq!(resp.status, 400);
        let v = body_json(&resp);
        assert_eq!(v["error"]["type"], "invalid_request_error");
    }

    #[test]
    fn stream_true_openai_returns_sse_passthrough_and_tracks_usage() {
        let r = single_registry();
        let sse = b"data: {\"id\":\"chatcmpl-1\",\"choices\":[]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}\n\ndata: [DONE]\n\n".to_vec();
        let transport = FakeTransport::streaming(vec![Ok(TransportStream {
            status: 200,
            body: Box::new(Cursor::new(sse.clone())),
            headers: vec![],
        })]);
        let secrets = InMemorySecretStore::new();
        let mut gw = Gateway::new();
        let resp = gw.handle(&stream_chat_request("m1"), &r, &transport, &secrets);
        assert_eq!(resp.status, 200);
        assert!(resp.is_streaming());
        assert_eq!(resp.header("content-type"), Some("text/event-stream"));
        assert_eq!(resp.header("cache-control"), Some("no-cache"));
        assert_eq!(resp.header("x-umr-attempts"), Some("1"));
        assert!(resp.body.is_empty());

        // Upstream request carried stream:true and the deployment model id.
        let calls = transport.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].url, "http://p1.example/v1/chat/completions");
        assert_eq!(calls[0].body["model"], "p1/m1");
        assert_eq!(calls[0].body["stream"], true);

        let mut body = resp.stream.expect("stream body");
        let mut got = Vec::new();
        body.read_to_end(&mut got).unwrap();
        assert_eq!(got, sse);
        drop(body);

        let usage = gw.handle(&get_usage(), &r, &transport, &secrets);
        assert_eq!(usage.status, 200);
        let v = body_json(&usage);
        assert_eq!(v["requests"], 1);
        assert_eq!(v["prompt_tokens"], 10);
        assert_eq!(v["completion_tokens"], 5);
        assert_eq!(v["total_tokens"], 15);
        assert_eq!(v["providers"]["p1"]["requests"], 1);
        assert_eq!(v["models"]["p1/m1"]["requests"], 1);
        assert_eq!(v["models"]["p1/m1"]["prompt_tokens"], 10);
        assert_eq!(v["models"]["p1/m1"]["completion_tokens"], 5);
        assert_eq!(v["models"]["p1/m1"]["total_tokens"], 15);
    }

    #[test]
    fn stream_true_counts_request_without_usage_and_falls_back_on_status() {
        let r = two_provider_registry();
        let transport = FakeTransport {
            responses: Mutex::new(VecDeque::new()),
            streams: Mutex::new(
                vec![
                    Ok(TransportStream {
                        status: 503,
                        body: Box::new(Cursor::new(b"unavailable".to_vec())),
                        headers: vec![],
                    }),
                    Ok(TransportStream {
                        status: 200,
                        body: Box::new(Cursor::new(
                            b"data: {\"choices\":[]}\n\ndata: [DONE]\n\n".to_vec(),
                        )),
                        headers: vec![],
                    }),
                ]
                .into(),
            ),
            calls: Mutex::new(Vec::new()),
        };
        let secrets = InMemorySecretStore::new();
        let mut gw = Gateway::new();
        let resp = gw.handle(&stream_chat_request("m1"), &r, &transport, &secrets);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.header("x-umr-attempts"), Some("2"));
        assert_eq!(transport.calls().len(), 2);
        let mut body = resp.stream.expect("stream body");
        let mut got = Vec::new();
        body.read_to_end(&mut got).unwrap();
        drop(body);
        let usage = gw.handle(&get_usage(), &r, &transport, &secrets);
        let v = body_json(&usage);
        assert_eq!(v["requests"], 1);
        assert_eq!(v["prompt_tokens"], 0);
        assert_eq!(v["providers"]["p2"]["requests"], 1);
        assert_eq!(v["models"]["p2/m1"]["requests"], 1);
        assert!(v["models"].get("p1/m1").is_none());
    }

    fn stream_outcome(body: &'static str) -> Result<TransportStream, TransportError> {
        Ok(TransportStream {
            status: 200,
            body: Box::new(Cursor::new(body.as_bytes().to_vec())),
            headers: vec![],
        })
    }

    #[test]
    fn stream_true_translates_non_openai_protocols() {
        let secrets = InMemorySecretStore::new();
        let cases = [
            (
                ProtocolId::anthropic_messages(),
                "http://p1.example/v1/messages",
                "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\"}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n",
                "hi",
            ),
            (
                ProtocolId::gemini(),
                "http://p1.example/v1beta/models/p1/m1:streamGenerateContent?alt=sse",
                "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"hi\"}]},\"finishReason\":\"STOP\"}]}\n\n",
                "hi",
            ),
            (
                ProtocolId::openai_responses(),
                "http://p1.example/v1/responses",
                "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\"}}\n\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\"}}\n\n",
                "hi",
            ),
        ];
        for (protocol, expected_url, upstream_sse, expected_text) in cases {
            let mut r = Registry::new();
            r.providers.insert(
                "p1".into(),
                Provider::hosted(
                    "P1",
                    protocol.clone(),
                    "http://p1.example",
                    Authentication::None,
                ),
            );
            r.models.insert("m1".into(), Model::new("M1", ["misc"]));
            r.deployments
                .insert("d1".into(), Deployment::new("m1", "p1", "p1/m1"));
            let transport = FakeTransport::streaming(vec![stream_outcome(upstream_sse)]);
            let mut gw = Gateway::new();
            let resp = gw.handle(&stream_chat_request("m1"), &r, &transport, &secrets);
            assert_eq!(resp.status, 200, "protocol {protocol}");
            assert!(resp.is_streaming());
            let calls = transport.calls();
            assert_eq!(calls.len(), 1);
            assert_eq!(calls[0].url, expected_url, "protocol {protocol}");
            if protocol != ProtocolId::gemini() {
                assert_eq!(calls[0].body["stream"], true, "protocol {protocol}");
            }
            let mut body = resp.stream.expect("stream body");
            let mut got = String::new();
            body.read_to_string(&mut got).unwrap();
            assert!(
                got.contains("chat.completion.chunk"),
                "protocol {protocol}: {got}"
            );
            assert!(got.contains(expected_text), "protocol {protocol}: {got}");
            assert!(
                got.ends_with("data: [DONE]\n\n"),
                "protocol {protocol}: {got}"
            );
        }
    }

    #[test]
    fn stream_true_unknown_protocol_returns_501_naming_protocol() {
        let secrets = InMemorySecretStore::new();
        let protocol = ProtocolId("custom-proto".to_string());
        let mut r = Registry::new();
        r.providers.insert(
            "p1".into(),
            Provider::hosted(
                "P1",
                protocol.clone(),
                "http://p1.example",
                Authentication::None,
            ),
        );
        r.models.insert("m1".into(), Model::new("M1", ["misc"]));
        r.deployments
            .insert("d1".into(), Deployment::new("m1", "p1", "p1/m1"));
        let transport = FakeTransport::streaming(vec![]);
        let mut gw = Gateway::new();
        let resp = gw.handle(&stream_chat_request("m1"), &r, &transport, &secrets);
        assert_eq!(resp.status, 501);
        assert!(!resp.is_streaming());
        let v = body_json(&resp);
        let message = v["error"]["message"].as_str().unwrap();
        assert!(message.contains("custom-proto"), "{message}");
        assert!(message.contains("streaming is not supported"));
        assert!(transport.calls().is_empty());
    }

    #[test]
    fn usage_endpoint_tracks_non_streaming_tokens_and_cost() {
        let mut r = single_registry();
        r.deployments.get_mut("d1").unwrap().pricing = Some(Pricing {
            input_per_million: Some(2.0),
            output_per_million: Some(6.0),
            cache_read_per_million: None,
            currency: Some("USD".to_string()),
        });
        let body = json!({
            "id": "chatcmpl-1",
            "model": "p1/m1",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "hi"},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 1000, "completion_tokens": 500, "total_tokens": 1500}
        });
        let transport = FakeTransport::new(vec![ok_response(&body)]);
        let secrets = InMemorySecretStore::new();
        let mut gw = Gateway::new();
        let resp = gw.handle(&chat_request("m1"), &r, &transport, &secrets);
        assert_eq!(resp.status, 200);

        let usage = gw.handle(&get_usage(), &r, &transport, &secrets);
        assert_eq!(usage.status, 200);
        let v = body_json(&usage);
        assert_eq!(v["requests"], 1);
        assert_eq!(v["prompt_tokens"], 1000);
        assert_eq!(v["completion_tokens"], 500);
        assert_eq!(v["total_tokens"], 1500);
        assert!((v["estimated_cost"].as_f64().unwrap() - 0.005).abs() < 1e-12);
        assert_eq!(v["currency"], "USD");
        assert!(v["last_latency_ms"].as_f64().unwrap() >= 0.0);
        let p = &v["providers"]["p1"];
        assert_eq!(p["requests"], 1);
        assert_eq!(p["prompt_tokens"], 1000);
        assert_eq!(p["completion_tokens"], 500);
        assert_eq!(p["total_tokens"], 1500);
        assert!((p["estimated_cost"].as_f64().unwrap() - 0.005).abs() < 1e-12);
        let m = &v["models"]["p1/m1"];
        assert_eq!(m["requests"], 1);
        assert_eq!(m["prompt_tokens"], 1000);
        assert_eq!(m["completion_tokens"], 500);
        assert_eq!(m["total_tokens"], 1500);
        assert!((m["estimated_cost"].as_f64().unwrap() - 0.005).abs() < 1e-12);
    }

    #[test]
    fn usage_route_method_not_allowed() {
        let r = single_registry();
        let transport = FakeTransport::new(vec![]);
        let secrets = InMemorySecretStore::new();
        let mut gw = Gateway::new();
        let req = HttpRequest {
            method: "POST".to_string(),
            path: "/v1/usage".to_string(),
            headers: vec![],
            body: vec![],
        };
        let resp = gw.handle(&req, &r, &transport, &secrets);
        assert_eq!(resp.status, 405);
        assert_eq!(resp.header("allow"), Some("GET"));
    }

    #[test]
    fn writes_stream_response_without_content_length() {
        let mut out = Vec::new();
        let headers = vec![
            ("Content-Type".to_string(), "text/event-stream".to_string()),
            ("Cache-Control".to_string(), "no-cache".to_string()),
        ];
        let mut body = Cursor::new(b"data: {}\n\n".to_vec());
        write_stream_response(&mut out, 200, &headers, &mut body).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(text.contains("Content-Type: text/event-stream\r\n"));
        assert!(text.contains("Cache-Control: no-cache\r\n"));
        assert!(!text.contains("Content-Length:"));
        assert!(text.contains("Connection: close\r\n\r\n"));
        assert!(text.ends_with("data: {}\n\n"));
    }

    #[test]
    fn chat_upstream_4xx_is_returned_without_further_retries() {
        let r = two_provider_registry();
        let transport = FakeTransport::new(vec![Ok(UpstreamResponse {
            status: 400,
            body: json!({"error": {"message": "bad foo"}}).to_string(),
            headers: vec![],
        })]);
        let secrets = InMemorySecretStore::new();
        let mut gw = Gateway::new();
        let resp = gw.handle(&chat_request("m1"), &r, &transport, &secrets);
        assert_eq!(resp.status, 400);
        assert_eq!(resp.header("x-umr-attempts"), Some("1"));
        assert_eq!(transport.calls().len(), 1);
        let v = body_json(&resp);
        assert_eq!(v["error"]["message"], "bad foo");
    }

    #[test]
    fn chat_429_is_retried_on_next_candidate() {
        let r = two_provider_registry();
        let transport = FakeTransport::new(vec![
            Ok(UpstreamResponse {
                status: 429,
                body: "rate limited".to_string(),
                headers: vec![],
            }),
            ok_response(&openai_body()),
        ]);
        let secrets = InMemorySecretStore::new();
        let mut gw = Gateway::new();
        let resp = gw.handle(&chat_request("m1"), &r, &transport, &secrets);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.header("x-umr-attempts"), Some("2"));
    }

    #[test]
    fn chat_429_error_includes_upstream_message_and_does_not_open_breaker() {
        let r = single_registry();
        let limited = || {
            Ok(UpstreamResponse {
                status: 429,
                body: r#"{"error":{"message":"Free usage limit reached"}}"#.to_string(),
                headers: vec![],
            })
        };
        let transport = FakeTransport::new(vec![limited(), limited()]);
        let secrets = InMemorySecretStore::new();
        // threshold 1: if 429 tripped the breaker the second call would be 503 / 0 attempts.
        let mut gw = Gateway::with_breaker(CircuitBreaker::new(1, Duration::from_secs(60)));
        let first = gw.handle(&chat_request("m1"), &r, &transport, &secrets);
        assert_eq!(first.status, 502);
        assert_eq!(first.header("x-umr-attempts"), Some("1"));
        let v = body_json(&first);
        let msg = v["error"]["message"].as_str().unwrap();
        assert!(
            msg.contains("Free usage limit reached"),
            "upstream message should be surfaced: {msg}"
        );
        assert!(msg.contains("429"), "status should be in message: {msg}");

        let second = gw.handle(&chat_request("m1"), &r, &transport, &secrets);
        assert_eq!(second.status, 502);
        assert_eq!(second.header("x-umr-attempts"), Some("1"));
        assert_eq!(transport.calls().len(), 2);
    }

    #[test]
    fn remote_auth_requires_token_and_respects_scope_and_allowlist() {
        let dir = std::env::temp_dir().join(format!("umr-gw-auth-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let keys_path = dir.join("remote-keys.json");
        let mut store = umr_secrets::remote_keys::RemoteKeyStore::default();
        let gw_scoped = store.create(
            "laptop",
            umr_secrets::remote_keys::KeyScope::Gateway,
            Some(vec!["d1".into()]),
        );
        let gw_denied = store.create(
            "locked",
            umr_secrets::remote_keys::KeyScope::Gateway,
            Some(vec!["other".into()]),
        );
        let admin = store.create("admin", umr_secrets::remote_keys::KeyScope::Admin, None);
        store.save(&keys_path).unwrap();

        let r = single_registry();
        let transport = FakeTransport::new(vec![
            ok_response(&openai_body()),
            ok_response(&openai_body()),
        ]);
        let secrets = InMemorySecretStore::new();
        let auth = GatewayRemoteAuth {
            keys_path: keys_path.clone(),
            required: true,
        };
        let mut gw = Gateway::new().with_remote_auth(auth);

        // no token -> 401
        let resp = gw.handle(&chat_request("m1"), &r, &transport, &secrets);
        assert_eq!(resp.status, 401);

        // invalid token -> 401
        let mut req = get_models();
        req.headers
            .push(("Authorization".into(), "Bearer nonsense".into()));
        assert_eq!(gw.handle(&req, &r, &transport, &secrets).status, 401);

        // gateway key scoped to d1 sees only d1 in /v1/models
        let mut req = get_models();
        req.headers.push((
            "Authorization".into(),
            format!("Bearer {}", gw_scoped.token),
        ));
        let resp = gw.handle(&req, &r, &transport, &secrets);
        assert_eq!(resp.status, 200);
        let v = body_json(&resp);
        assert_eq!(v["data"].as_array().unwrap().len(), 1);

        // chat allowed for d1
        let mut req = chat_request("m1");
        req.headers.push((
            "Authorization".into(),
            format!("Bearer {}", gw_scoped.token),
        ));
        let resp = gw.handle(&req, &r, &transport, &secrets);
        assert_eq!(resp.status, 200);

        // gateway-scoped key cannot read /v1/usage
        let mut req = get_usage();
        req.headers.push((
            "Authorization".into(),
            format!("Bearer {}", gw_scoped.token),
        ));
        assert_eq!(gw.handle(&req, &r, &transport, &secrets).status, 403);

        // allow-list excluding d1 -> chat 403
        let mut req = chat_request("m1");
        req.headers.push((
            "Authorization".into(),
            format!("Bearer {}", gw_denied.token),
        ));
        assert_eq!(gw.handle(&req, &r, &transport, &secrets).status, 403);

        // admin key can read /v1/usage
        let mut req = get_usage();
        req.headers
            .push(("Authorization".into(), format!("Bearer {}", admin.token)));
        assert_eq!(gw.handle(&req, &r, &transport, &secrets).status, 200);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cache_serves_second_identical_nonstreaming_request() {
        let r = single_registry();
        let transport = FakeTransport::new(vec![ok_response(&openai_body())]);
        let secrets = InMemorySecretStore::new();
        let mut gw = Gateway::new().with_cache(CacheConfig::default());
        let first = gw.handle(&chat_request("m1"), &r, &transport, &secrets);
        assert_eq!(first.status, 200);
        assert_eq!(first.header("x-umr-cache"), Some("miss"));
        assert_eq!(transport.calls().len(), 1);
        let second = gw.handle(&chat_request("m1"), &r, &transport, &secrets);
        assert_eq!(second.status, 200);
        assert_eq!(second.header("x-umr-cache"), Some("hit"));
        assert_eq!(
            transport.calls().len(),
            1,
            "second request served from cache"
        );
    }

    #[test]
    fn batch_coalescer_singleflights_identical_requests() {
        let coalescer = Arc::new(BatchCoalescer::new());
        let req = chat_request("m1");
        let key = BatchCoalescer::key_for(&req).expect("key for chat request");
        let mut stream = chat_request("m1");
        stream.body = br#"{"model":"m1","stream":true,"messages":[]}"#.to_vec();
        assert!(BatchCoalescer::key_for(&stream).is_none());

        match coalescer.begin(key.clone()) {
            BatchBegin::Lead { key: k, slot } => {
                let c2 = Arc::clone(&coalescer);
                let waiter = std::thread::spawn(move || match c2.begin(k) {
                    BatchBegin::Wait(slot2) => BatchCoalescer::wait(&slot2),
                    _ => panic!("expected follower"),
                });
                std::thread::sleep(Duration::from_millis(30));
                let resp = GatewayResponse {
                    status: 200,
                    headers: vec![("x-test".into(), "1".into())],
                    body: b"{\"ok\":true}".to_vec(),
                    stream: None,
                };
                coalescer.finish(&key, &slot, &resp);
                let stored = waiter.join().unwrap();
                assert_eq!(stored.status, 200);
                assert_eq!(stored.body, b"{\"ok\":true}".to_vec());
                assert_eq!(stored.headers[0].0, "x-test");
            }
            _ => panic!("expected leader"),
        }
        let key2 = BatchCoalescer::key_for(&req).unwrap();
        assert!(matches!(coalescer.begin(key2), BatchBegin::Lead { .. }));
    }

    #[test]
    fn host_and_origin_headers_are_checked() {
        let r = single_registry();
        let transport = FakeTransport::new(vec![ok_response(&openai_body())]);
        let secrets = InMemorySecretStore::new();
        let mut gw = Gateway::new();

        let mut req = get_models();
        req.headers.push(("Host".into(), "evil.example.com".into()));
        assert_eq!(gw.handle(&req, &r, &transport, &secrets).status, 403);

        let mut req = chat_request("m1");
        req.headers
            .push(("Origin".into(), "https://evil.example.com".into()));
        assert_eq!(gw.handle(&req, &r, &transport, &secrets).status, 403);

        // loopback origin is allowed
        let mut req = chat_request("m1");
        req.headers
            .push(("Origin".into(), "http://127.0.0.1:8787".into()));
        assert_eq!(gw.handle(&req, &r, &transport, &secrets).status, 200);

        // IP-literal host is allowed
        let mut req = get_models();
        req.headers.push(("Host".into(), "192.168.1.5:8765".into()));
        assert_eq!(gw.handle(&req, &r, &transport, &secrets).status, 200);
    }

    #[test]
    fn circuit_breaker_opens_and_skips_provider() {
        let r = single_registry();
        let failing = || {
            Ok(UpstreamResponse {
                status: 500,
                body: "boom".to_string(),
                headers: vec![],
            })
        };
        let transport = FakeTransport::new(vec![failing()]);
        let secrets = InMemorySecretStore::new();
        // threshold 1 => opens on the first failure.
        let mut gw = Gateway::with_breaker(CircuitBreaker::new(1, Duration::from_secs(60)));
        let first = gw.handle(&chat_request("m1"), &r, &transport, &secrets);
        assert_eq!(first.status, 502);
        assert_eq!(first.header("x-umr-attempts"), Some("1"));
        assert_eq!(transport.calls().len(), 1);

        // Second request skips p1 because its circuit is open -> 503, 0 attempts.
        let second = gw.handle(&chat_request("m1"), &r, &transport, &secrets);
        assert_eq!(second.status, 503);
        assert_eq!(second.header("x-umr-attempts"), Some("0"));
        assert_eq!(transport.calls().len(), 1);
    }

    #[test]
    fn client_4xx_errors_do_not_open_circuit_breaker() {
        let r = single_registry();
        let bad_body =
            "{\"error\":{\"message\":\"invalid reasoning\",\"type\":\"invalid_request_error\"}}";
        let transport = FakeTransport::new(vec![
            Ok(UpstreamResponse {
                status: 400,
                body: bad_body.to_string(),
                headers: vec![],
            }),
            ok_response(&openai_body()),
        ]);
        let secrets = InMemorySecretStore::new();
        // threshold 1: if 4xx tripped the breaker, the second call would 503.
        let mut gw = Gateway::with_breaker(CircuitBreaker::new(1, Duration::from_secs(60)));
        let first = gw.handle(&chat_request("m1"), &r, &transport, &secrets);
        assert_eq!(first.status, 400);
        assert_eq!(first.header("x-umr-attempts"), Some("1"));
        assert_eq!(
            gw.breaker().state("p1"),
            crate::circuit::CircuitState::Closed
        );
        let second = gw.handle(&chat_request("m1"), &r, &transport, &secrets);
        assert_eq!(second.status, 200);
        assert_eq!(transport.calls().len(), 2);

        // Same for streaming: a 400 before streaming starts leaves the breaker closed.
        let stream_transport = FakeTransport::streaming(vec![Ok(TransportStream {
            status: 400,
            body: Box::new(Cursor::new(bad_body.as_bytes().to_vec())),
            headers: vec![],
        })]);
        let mut gw = Gateway::with_breaker(CircuitBreaker::new(1, Duration::from_secs(60)));
        let first = gw.handle(&stream_chat_request("m1"), &r, &stream_transport, &secrets);
        assert_eq!(first.status, 400);
        assert_eq!(
            gw.breaker().state("p1"),
            crate::circuit::CircuitState::Closed
        );
    }

    #[test]
    fn missing_secret_does_not_open_circuit_breaker() {
        let mut r = single_registry();
        r.providers.get_mut("p1").unwrap().authentication = Authentication::Bearer {
            secret_ref: umr_core::secret::SecretRef::keychain("umr/missing-test-key"),
        };
        let transport = FakeTransport::new(vec![]);
        // Empty in-memory store: secret resolution fails.
        let secrets = InMemorySecretStore::new();
        let mut gw = Gateway::with_breaker(CircuitBreaker::new(1, Duration::from_secs(60)));

        let first = gw.handle(&chat_request("m1"), &r, &transport, &secrets);
        assert_eq!(first.status, 502);
        assert_eq!(first.header("x-umr-attempts"), Some("1"));
        let message = body_json(&first)["error"]["message"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        assert!(message.contains("secret resolution failed"), "{message}");
        assert_eq!(
            gw.breaker().state("p1"),
            crate::circuit::CircuitState::Closed
        );

        let second = gw.handle(&chat_request("m1"), &r, &transport, &secrets);
        assert_eq!(second.status, 502);
        assert_eq!(second.header("x-umr-attempts"), Some("1"));
        assert!(transport.calls().is_empty());
    }

    #[test]
    fn unsupported_feature_adds_x_umr_unsupported_header() {
        let mut r = Registry::new();
        r.providers.insert(
            "anth".into(),
            Provider::hosted(
                "Anthropic",
                ProtocolId::anthropic_messages(),
                "http://anth.example",
                Authentication::None,
            ),
        );
        r.models.insert("m1".into(), Model::new("M1", ["misc"]));
        r.deployments
            .insert("d1".into(), Deployment::new("m1", "anth", "claude-x"));
        let anth_body = json!({
            "id": "msg_1",
            "model": "claude-x",
            "content": [{"type": "text", "text": "hello"}]
        });
        let transport = FakeTransport::new(vec![ok_response(&anth_body)]);
        let secrets = InMemorySecretStore::new();
        let mut gw = Gateway::new();
        let body = json!({
            "model": "m1",
            "messages": [{"role": "user", "content": "hello"}],
            "tool_choice": "auto"
        });
        let req = HttpRequest {
            method: "POST".to_string(),
            path: "/v1/chat/completions".to_string(),
            headers: vec![],
            body: serde_json::to_vec(&body).unwrap(),
        };
        let resp = gw.handle(&req, &r, &transport, &secrets);
        assert_eq!(resp.status, 200);
        assert_eq!(resp.header("x-umr-attempts"), Some("1"));
        let unsupported = resp.header("x-umr-unsupported").expect("header present");
        assert!(unsupported.contains("tool-choice"));
        assert_eq!(transport.calls()[0].url, "http://anth.example/v1/messages");
        let v = body_json(&resp);
        assert_eq!(v["choices"][0]["message"]["content"], "hello");
    }

    #[test]
    fn unknown_route_404_and_wrong_method_405() {
        let r = single_registry();
        let transport = FakeTransport::new(vec![]);
        let secrets = InMemorySecretStore::new();
        let mut gw = Gateway::new();

        let unknown = HttpRequest {
            method: "GET".to_string(),
            path: "/nope".to_string(),
            headers: vec![],
            body: vec![],
        };
        let resp = gw.handle(&unknown, &r, &transport, &secrets);
        assert_eq!(resp.status, 404);

        let wrong = HttpRequest {
            method: "GET".to_string(),
            path: "/v1/chat/completions".to_string(),
            headers: vec![],
            body: vec![],
        };
        let resp = gw.handle(&wrong, &r, &transport, &secrets);
        assert_eq!(resp.status, 405);
        assert_eq!(resp.header("allow"), Some("POST"));

        let wrong_models = HttpRequest {
            method: "POST".to_string(),
            path: "/v1/models".to_string(),
            headers: vec![],
            body: vec![],
        };
        let resp = gw.handle(&wrong_models, &r, &transport, &secrets);
        assert_eq!(resp.status, 405);
        assert_eq!(resp.header("allow"), Some("GET"));
    }

    #[test]
    fn spawn_serves_requests_and_stops_cleanly() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let transport = Arc::new(FakeTransport::new(vec![]));
        let secrets = Arc::new(InMemorySecretStore::new());
        let mut handle = spawn(listener, single_registry(), transport, secrets).unwrap();

        assert_eq!(handle.local_addr(), addr);
        assert_eq!(handle.url(), format!("http://{addr}"));
        assert!(handle.is_running());

        let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        stream
            .write_all(b"GET /v1/models HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 200"), "response: {response}");
        let body_start = response.find("\r\n\r\n").unwrap() + 4;
        let body: Value = serde_json::from_str(&response[body_start..]).unwrap();
        assert_eq!(body["object"], "list");
        assert!(body["data"].is_array());

        handle.stop();
        assert!(!handle.is_running());
        // `stop` is idempotent.
        handle.stop();
        assert!(!handle.is_running());
        // The listener is gone once the accept thread has joined.
        assert!(TcpStream::connect_timeout(&addr, Duration::from_millis(200)).is_err());
    }

    fn http_json(addr: &SocketAddr, method: &str, path: &str, body: Option<&Value>) -> Value {
        let mut stream = TcpStream::connect_timeout(addr, Duration::from_secs(2)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let body_bytes = body.map(|b| b.to_string()).unwrap_or_default();
        let mut request =
            format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
        if body.is_some() {
            request.push_str("Content-Type: application/json\r\n");
            request.push_str(&format!("Content-Length: {}\r\n", body_bytes.len()));
        }
        request.push_str("\r\n");
        request.push_str(&body_bytes);
        stream.write_all(request.as_bytes()).unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).unwrap();
        let status_line = response.lines().next().unwrap_or_default();
        assert!(
            status_line.starts_with("HTTP/1.1 200"),
            "response: {response}"
        );
        let body_start = response.find("\r\n\r\n").unwrap() + 4;
        serde_json::from_str(&response[body_start..]).unwrap()
    }

    #[test]
    fn spawn_exposes_live_usage_stats_with_model_breakdown() {
        let mut r = two_provider_registry();
        for (id, input, output) in [("d1", 2.0, 6.0), ("d2", 4.0, 8.0)] {
            r.deployments.get_mut(id).unwrap().pricing = Some(Pricing {
                input_per_million: Some(input),
                output_per_million: Some(output),
                cache_read_per_million: None,
                currency: Some("USD".to_string()),
            });
        }
        let resp_body = |prompt: u64, completion: u64, total: u64| {
            json!({
                "id": "chatcmpl-1",
                "model": "m",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "hi"},
                    "finish_reason": "stop"
                }],
                "usage": {
                    "prompt_tokens": prompt,
                    "completion_tokens": completion,
                    "total_tokens": total
                }
            })
        };
        let transport = Arc::new(FakeTransport::new(vec![
            ok_response(&resp_body(1000, 500, 1500)),
            ok_response(&resp_body(200, 100, 300)),
        ]));
        let secrets = Arc::new(InMemorySecretStore::new());
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut handle = spawn(listener, r, transport, secrets).unwrap();

        let initial = handle.usage_stats();
        assert_eq!(initial.requests, 0);
        assert!(initial.models.is_empty());

        let req = json!({
            "model": "m1",
            "messages": [{"role": "user", "content": "hello"}]
        });
        let first = http_json(&addr, "POST", "/v1/chat/completions", Some(&req));
        assert_eq!(first["choices"][0]["message"]["content"], "hi");
        let second = http_json(&addr, "POST", "/v1/chat/completions", Some(&req));
        assert_eq!(second["choices"][0]["message"]["content"], "hi");

        let stats = handle.usage_stats();
        assert_eq!(stats.requests, 2);
        assert_eq!(stats.prompt_tokens, 1200);
        assert_eq!(stats.completion_tokens, 600);
        assert_eq!(stats.total_tokens, 1800);
        let expected_cost = (1000.0 * 2.0 + 500.0 * 6.0 + 200.0 * 4.0 + 100.0 * 8.0) / 1e6;
        assert!((stats.estimated_cost - expected_cost).abs() < 1e-12);
        assert_eq!(stats.currency, "USD");
        assert_eq!(stats.providers.len(), 2);
        assert_eq!(stats.providers["p1"].requests, 1);
        assert_eq!(stats.providers["p1"].prompt_tokens, 1000);
        assert!((stats.providers["p1"].estimated_cost - 0.005).abs() < 1e-12);
        assert_eq!(stats.providers["p2"].requests, 1);
        assert_eq!(stats.providers["p2"].prompt_tokens, 200);
        assert!((stats.providers["p2"].estimated_cost - 0.0016).abs() < 1e-12);
        assert_eq!(stats.models.len(), 2);
        assert_eq!(stats.models["p1/m1"].requests, 1);
        assert_eq!(stats.models["p1/m1"].prompt_tokens, 1000);
        assert_eq!(stats.models["p1/m1"].completion_tokens, 500);
        assert_eq!(stats.models["p1/m1"].total_tokens, 1500);
        assert!((stats.models["p1/m1"].estimated_cost - 0.005).abs() < 1e-12);
        assert_eq!(stats.models["p2/m1"].requests, 1);
        assert_eq!(stats.models["p2/m1"].prompt_tokens, 200);
        assert_eq!(stats.models["p2/m1"].completion_tokens, 100);
        assert_eq!(stats.models["p2/m1"].total_tokens, 300);
        assert!((stats.models["p2/m1"].estimated_cost - 0.0016).abs() < 1e-12);

        // The HTTP endpoint reflects the same snapshot, including `models`.
        let usage = http_json(&addr, "GET", "/v1/usage", None);
        assert_eq!(usage["requests"], 2);
        assert_eq!(usage["prompt_tokens"], 1200);
        assert_eq!(usage["completion_tokens"], 600);
        assert_eq!(usage["total_tokens"], 1800);
        assert!((usage["estimated_cost"].as_f64().unwrap() - expected_cost).abs() < 1e-12);
        assert_eq!(usage["providers"]["p1"]["requests"], 1);
        assert_eq!(usage["providers"]["p2"]["requests"], 1);
        assert_eq!(usage["models"]["p1/m1"]["requests"], 1);
        assert_eq!(usage["models"]["p1/m1"]["prompt_tokens"], 1000);
        assert_eq!(usage["models"]["p2/m1"]["completion_tokens"], 100);
        assert_eq!(usage["models"]["p2/m1"]["total_tokens"], 300);

        handle.stop();
        assert!(!handle.is_running());
    }

    // -- UsageSink tests ----------------------------------------------------

    #[derive(Default)]
    struct RecordingUsageSink {
        events: Mutex<Vec<CompletedRequest>>,
    }

    impl RecordingUsageSink {
        fn events(&self) -> Vec<CompletedRequest> {
            self.events.lock().unwrap().clone()
        }
    }

    impl UsageSink for RecordingUsageSink {
        fn record(&self, event: &CompletedRequest) {
            self.events.lock().unwrap().push(event.clone());
        }
    }

    fn recording_gateway() -> (Gateway, Arc<RecordingUsageSink>) {
        let sink = Arc::new(RecordingUsageSink::default());
        let gw = Gateway::with_sink(Arc::clone(&sink) as Arc<dyn UsageSink>);
        (gw, sink)
    }

    struct DelayedTransport {
        sleep: Duration,
        body: Value,
    }

    impl ChatTransport for DelayedTransport {
        fn post_json(
            &self,
            _url: &str,
            _headers: &[AuthHeader],
            _body: &Value,
        ) -> Result<UpstreamResponse, TransportError> {
            std::thread::sleep(self.sleep);
            Ok(UpstreamResponse {
                status: 200,
                body: self.body.to_string(),
                headers: vec![],
            })
        }
    }

    struct ErrorAfterChunk {
        chunk: Vec<u8>,
        sent: bool,
    }

    impl Read for ErrorAfterChunk {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if !self.sent {
                self.sent = true;
                let n = self.chunk.len().min(buf.len());
                buf[..n].copy_from_slice(&self.chunk[..n]);
                return Ok(n);
            }
            Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "upstream stream reset",
            ))
        }
    }

    #[test]
    fn usage_sink_emits_non_streaming_success_with_details_and_timing() {
        let r = single_registry();
        let body = json!({
            "id": "chatcmpl-1",
            "model": "p1/m1",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "hi"},
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 5,
                "total_tokens": 15,
                "completion_tokens_details": {"reasoning_tokens": 3},
                "prompt_tokens_details": {"cached_tokens": 2},
                "cost": 0.01
            }
        });
        let transport = DelayedTransport {
            sleep: Duration::from_millis(5),
            body,
        };
        let secrets = InMemorySecretStore::new();
        let (mut gw, sink) = recording_gateway();
        let resp = gw.handle(&chat_request("m1"), &r, &transport, &secrets);
        assert_eq!(resp.status, 200);

        let events = sink.events();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.requested_model, "m1");
        assert_eq!(event.model_id.as_deref(), Some("p1/m1"));
        assert_eq!(event.provider.as_deref(), Some("p1"));
        assert_eq!(event.protocol.as_deref(), Some("openai-chat-completions"));
        assert!(!event.streaming);
        assert_eq!(event.status, CompletionStatus::Success);
        assert_eq!(event.completeness, Completeness::Complete);
        let usage = event.usage.as_ref().expect("usage captured");
        assert_eq!(usage.prompt_tokens, 10);
        assert_eq!(usage.completion_tokens, 5);
        assert_eq!(usage.total_tokens, 15);
        assert_eq!(usage.reasoning_tokens, Some(3));
        assert_eq!(usage.cache_read_tokens, Some(2));
        assert_eq!(usage.extra.get("cost"), Some(&json!(0.01)));
        assert!(event.duration_ms >= 4, "duration {:?}", event.duration_ms);
        assert!(event.ttft_ms.is_none());
        assert!(event.tokens_per_second.is_some());
        assert_eq!(event.attempts, 1);
        assert!(!event.fallback_used);
        assert!(event.session_id.is_none());
        assert!(event.agent_id.is_none());
        assert!(event.occurred_at.ends_with('Z'));
        assert!(event.error.is_none());
    }

    #[test]
    fn usage_sink_emits_streaming_success_with_ttft_and_assembled_usage() {
        let r = single_registry();
        let sse = b"data: {\"id\":\"chatcmpl-1\",\"choices\":[]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15,\"cost\":0.02}}\n\ndata: [DONE]\n\n".to_vec();
        let transport = FakeTransport::streaming(vec![Ok(TransportStream {
            status: 200,
            body: Box::new(Cursor::new(sse)),
            headers: vec![],
        })]);
        let secrets = InMemorySecretStore::new();
        let (mut gw, sink) = recording_gateway();
        let resp = gw.handle(&stream_chat_request("m1"), &r, &transport, &secrets);
        assert_eq!(resp.status, 200);
        assert!(
            sink.events().is_empty(),
            "event emitted at stream completion"
        );
        let mut body = resp.stream.expect("stream body");
        let mut got = Vec::new();
        body.read_to_end(&mut got).unwrap();
        drop(body);

        let events = sink.events();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert!(event.streaming);
        assert_eq!(event.status, CompletionStatus::Success);
        assert_eq!(event.completeness, Completeness::Complete);
        assert!(event.ttft_ms.is_some());
        let usage = event.usage.as_ref().expect("usage captured");
        assert_eq!(usage.prompt_tokens, 10);
        assert_eq!(usage.completion_tokens, 5);
        assert_eq!(usage.total_tokens, 15);
        assert_eq!(usage.extra.get("cost"), Some(&json!(0.02)));
        assert_eq!(event.attempts, 1);
        assert!(!event.fallback_used);
        assert_eq!(event.provider.as_deref(), Some("p1"));
        assert_eq!(event.model_id.as_deref(), Some("p1/m1"));
        assert!(event.error.is_none());
    }

    #[test]
    fn usage_sink_stream_without_usage_is_none_and_partial() {
        let r = two_provider_registry();
        let transport = FakeTransport::streaming(vec![Ok(TransportStream {
            status: 200,
            body: Box::new(Cursor::new(
                b"data: {\"choices\":[]}\n\ndata: [DONE]\n\n".to_vec(),
            )),
            headers: vec![],
        })]);
        let secrets = InMemorySecretStore::new();
        let (mut gw, sink) = recording_gateway();
        let resp = gw.handle(&stream_chat_request("m1"), &r, &transport, &secrets);
        assert_eq!(resp.status, 200);
        let mut body = resp.stream.expect("stream body");
        let mut got = Vec::new();
        body.read_to_end(&mut got).unwrap();
        drop(body);
        let events = sink.events();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.status, CompletionStatus::Success);
        assert_eq!(event.completeness, Completeness::Partial);
        assert!(
            event.usage.is_none(),
            "unknown usage must not be zero-filled"
        );
        assert!(event.ttft_ms.is_some());
    }

    #[test]
    fn usage_sink_emits_aborted_and_interrupted_streams() {
        // Client abort: read one chunk then drop before EOF.
        let r = single_registry();
        let transport = FakeTransport::streaming(vec![Ok(TransportStream {
            status: 200,
            body: Box::new(Cursor::new(
                b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":2,\"total_tokens\":3}}\n\nremaining".to_vec(),
            )),
            headers: vec![],
        })]);
        let secrets = InMemorySecretStore::new();
        let (mut gw, sink) = recording_gateway();
        let resp = gw.handle(&stream_chat_request("m1"), &r, &transport, &secrets);
        let mut body = resp.stream.expect("stream body");
        let mut buf = [0u8; 16];
        assert!(body.read(&mut buf).unwrap() > 0);
        drop(body);
        let events = sink.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].status, CompletionStatus::Aborted);
        assert_eq!(events[0].usage, None, "usage chunk was not fully scanned");
        assert!(events[0].ttft_ms.is_some());
        assert!(events[0].error.is_some());

        // Upstream interruption: reader returns an error after the first chunk.
        let transport = FakeTransport::streaming(vec![Ok(TransportStream {
            status: 200,
            body: Box::new(ErrorAfterChunk {
                chunk: b"data: {\"choices\":[]}\n".to_vec(),
                sent: false,
            }),
            headers: vec![],
        })]);
        let (mut gw, sink) = recording_gateway();
        let resp = gw.handle(&stream_chat_request("m1"), &r, &transport, &secrets);
        let mut body = resp.stream.expect("stream body");
        let mut buf = [0u8; 64];
        assert!(body.read(&mut buf).is_ok());
        assert!(body.read(&mut buf).is_err());
        drop(body);
        let events = sink.events();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.status, CompletionStatus::Interrupted);
        assert_eq!(event.completeness, Completeness::Interrupted);
        assert!(event.usage.is_none());
        assert!(event.error.is_some());
    }

    #[test]
    fn usage_sink_fallback_success_reports_two_attempts() {
        let r = two_provider_registry();
        let transport = FakeTransport::new(vec![
            Ok(UpstreamResponse {
                status: 500,
                body: "server error".to_string(),
                headers: vec![],
            }),
            ok_response(&openai_body()),
        ]);
        let secrets = InMemorySecretStore::new();
        let (mut gw, sink) = recording_gateway();
        let resp = gw.handle(&chat_request("m1"), &r, &transport, &secrets);
        assert_eq!(resp.status, 200);
        let events = sink.events();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.status, CompletionStatus::Success);
        assert_eq!(event.attempts, 2);
        assert!(event.fallback_used);
        assert_eq!(event.provider.as_deref(), Some("p2"));
        assert_eq!(event.model_id.as_deref(), Some("p2/m1"));
    }

    #[test]
    fn usage_sink_emits_upstream_error_after_all_candidates_fail() {
        let r = two_provider_registry();
        let transport = FakeTransport::new(vec![
            Err(TransportError::Timeout),
            Err(TransportError::Timeout),
        ]);
        let secrets = InMemorySecretStore::new();
        let (mut gw, sink) = recording_gateway();
        let resp = gw.handle(&chat_request("m1"), &r, &transport, &secrets);
        assert_eq!(resp.status, 502);
        let events = sink.events();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.status, CompletionStatus::UpstreamError);
        assert_eq!(event.completeness, Completeness::Partial);
        assert!(event.usage.is_none());
        assert_eq!(event.attempts, 2);
        assert!(event.fallback_used);
        assert!(event.error.as_deref().unwrap().contains("timed out"));
    }

    #[test]
    fn usage_sink_reads_only_allow_listed_caller_headers() {
        let r = single_registry();
        let transport = FakeTransport::new(vec![ok_response(&openai_body())]);
        let secrets = InMemorySecretStore::new();
        let (mut gw, sink) = recording_gateway();
        let body = json!({
            "model": "m1",
            "messages": [{"role": "user", "content": "hello"}]
        });
        let req = HttpRequest {
            method: "POST".to_string(),
            path: "/v1/chat/completions".to_string(),
            headers: vec![
                ("Content-Type".to_string(), "application/json".to_string()),
                ("X-UMR-Session-ID".to_string(), "sess-42".to_string()),
                ("x-umr-agent".to_string(), "agent-7".to_string()),
                (
                    "Authorization".to_string(),
                    "Bearer super-secret-token".to_string(),
                ),
                ("Cookie".to_string(), "sid=cookie-secret".to_string()),
            ],
            body: serde_json::to_vec(&body).unwrap(),
        };
        let resp = gw.handle(&req, &r, &transport, &secrets);
        assert_eq!(resp.status, 200);
        let events = sink.events();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.session_id.as_deref(), Some("sess-42"));
        assert_eq!(event.agent_id.as_deref(), Some("agent-7"));
        let encoded = serde_json::to_string(event).unwrap();
        assert!(!encoded.contains("super-secret-token"));
        assert!(!encoded.contains("cookie-secret"));
        assert!(!encoded.contains("Authorization"));
    }

    #[test]
    fn spawn_with_sink_emits_events_over_http() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let body = openai_body();
        let transport = Arc::new(DelayedTransport {
            sleep: Duration::from_millis(1),
            body,
        });
        let secrets = Arc::new(InMemorySecretStore::new());
        let sink = Arc::new(RecordingUsageSink::default());
        let mut handle = spawn_with_sink(
            listener,
            single_registry(),
            transport,
            secrets,
            Arc::clone(&sink) as Arc<dyn UsageSink>,
        )
        .unwrap();
        let req = json!({
            "model": "m1",
            "messages": [{"role": "user", "content": "hello"}]
        });
        let response = http_json(&addr, "POST", "/v1/chat/completions", Some(&req));
        assert_eq!(response["choices"][0]["message"]["content"], "hi there");
        let events = sink.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].status, CompletionStatus::Success);
        handle.stop();
        assert!(!handle.is_running());
    }

    #[test]
    fn path_query_string_is_ignored_for_routing() {
        let r = single_registry();
        let transport = FakeTransport::new(vec![]);
        let secrets = InMemorySecretStore::new();
        let mut gw = Gateway::new();
        let req = HttpRequest {
            method: "GET".to_string(),
            path: "/v1/models?x=1".to_string(),
            headers: vec![],
            body: vec![],
        };
        let resp = gw.handle(&req, &r, &transport, &secrets);
        assert_eq!(resp.status, 200);
    }

    #[test]
    fn usage_sink_captures_openrouter_non_streaming_identity_and_metadata() {
        let r = single_registry();
        let body = json!({
            "id": "gen-body",
            "model": "openai/gpt-4o",
            "provider": "OpenAI",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "hi"},
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 5,
                "total_tokens": 15,
                "prompt_tokens_details": {"cached_tokens": 4, "cache_write_tokens": 3},
                "completion_tokens_details": {"reasoning_tokens": 2},
                "cost": 0.0123,
                "cost_details": {"upstream_inference_cost": 0.004},
                "is_byok": true,
                "deferred_tools_details": {
                    "turns": 2,
                    "prompt_tokens": 8,
                    "completion_tokens": 4,
                    "total_tokens": 12
                }
            }
        });
        let transport = FakeTransport::new(vec![Ok(UpstreamResponse {
            status: 200,
            body: body.to_string(),
            headers: vec![("X-Generation-Id".to_string(), "gen-header".to_string())],
        })]);
        let secrets = InMemorySecretStore::new();
        let (mut gw, sink) = recording_gateway();
        let resp = gw.handle(&chat_request("m1"), &r, &transport, &secrets);
        assert_eq!(resp.status, 200);
        let events = sink.events();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.status, CompletionStatus::Success);
        assert_eq!(event.completeness, Completeness::Complete);
        // Header generation id wins over the response body id.
        assert_eq!(event.generation_id.as_deref(), Some("gen-header"));
        assert_eq!(event.response_model.as_deref(), Some("openai/gpt-4o"));
        assert_eq!(event.finish_reason.as_deref(), Some("stop"));
        assert_eq!(event.upstream_provider.as_deref(), Some("OpenAI"));
        let usage = event.usage.as_ref().expect("usage");
        assert_eq!(usage.prompt_tokens, 10);
        assert_eq!(usage.completion_tokens, 5);
        assert_eq!(usage.total_tokens, 15);
        assert_eq!(usage.cache_read_tokens, Some(4));
        assert_eq!(usage.cache_write_tokens, Some(3));
        assert_eq!(usage.reasoning_tokens, Some(2));
        assert_eq!(usage.extra.get("cost"), Some(&json!(0.0123)));
        assert_eq!(
            usage.extra.get("cost_details"),
            Some(&json!({"upstream_inference_cost": 0.004}))
        );
        assert_eq!(usage.extra.get("is_byok"), Some(&json!(true)));
        assert_eq!(
            usage.extra.get("deferred_tools_details"),
            Some(&json!({
                "turns": 2,
                "prompt_tokens": 8,
                "completion_tokens": 4,
                "total_tokens": 12
            }))
        );
        // Detail objects are preserved verbatim alongside canonical fields.
        assert_eq!(
            usage.extra.get("prompt_tokens_details"),
            Some(&json!({"cached_tokens": 4, "cache_write_tokens": 3}))
        );
        assert_eq!(
            usage.extra.get("completion_tokens_details"),
            Some(&json!({"reasoning_tokens": 2}))
        );
    }

    fn openrouter_response(id: Option<&str>, headers: Vec<(String, String)>) -> FakeTransport {
        let mut value = json!({
            "model": "openai/gpt-4o",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "hi"},
                "finish_reason": "stop"
            }]
        });
        if let Some(id) = id {
            value["id"] = json!(id);
        }
        FakeTransport::new(vec![Ok(UpstreamResponse {
            status: 200,
            body: value.to_string(),
            headers,
        })])
    }

    #[test]
    fn usage_sink_generation_id_sources_header_body_both_absent() {
        let secrets = InMemorySecretStore::new();

        // Header only.
        let transport =
            openrouter_response(None, vec![("x-generation-id".into(), "gen-head".into())]);
        let (mut gw, sink) = recording_gateway();
        let resp = gw.handle(
            &chat_request("m1"),
            &single_registry(),
            &transport,
            &secrets,
        );
        assert_eq!(resp.status, 200);
        assert_eq!(sink.events()[0].generation_id.as_deref(), Some("gen-head"));

        // Body only.
        let transport = openrouter_response(Some("gen-body"), vec![]);
        let (mut gw, sink) = recording_gateway();
        let resp = gw.handle(
            &chat_request("m1"),
            &single_registry(),
            &transport,
            &secrets,
        );
        assert_eq!(resp.status, 200);
        assert_eq!(sink.events()[0].generation_id.as_deref(), Some("gen-body"));

        // Both -> header wins.
        let transport = openrouter_response(
            Some("gen-body"),
            vec![("X-GENERATION-ID".into(), "gen-head".into())],
        );
        let (mut gw, sink) = recording_gateway();
        let resp = gw.handle(
            &chat_request("m1"),
            &single_registry(),
            &transport,
            &secrets,
        );
        assert_eq!(resp.status, 200);
        assert_eq!(sink.events()[0].generation_id.as_deref(), Some("gen-head"));

        // Absent -> None (never fabricated).
        let transport = openrouter_response(None, vec![]);
        let (mut gw, sink) = recording_gateway();
        let resp = gw.handle(
            &chat_request("m1"),
            &single_registry(),
            &transport,
            &secrets,
        );
        assert_eq!(resp.status, 200);
        assert_eq!(sink.events()[0].generation_id, None);
    }

    #[test]
    fn usage_sink_captures_streaming_header_terminal_chunk_and_extras() {
        let r = single_registry();
        let sse = b"data: {\"id\":\"gen-body\",\"model\":\"openai/gpt-4o\",\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\ndata: {\"id\":\"gen-body\",\"model\":\"openai/gpt-4o\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15,\"prompt_tokens_details\":{\"cached_tokens\":4,\"cache_write_tokens\":3},\"completion_tokens_details\":{\"reasoning_tokens\":2},\"cost\":0,\"cost_details\":{\"upstream_inference_cost\":0.0},\"is_byok\":false,\"deferred_tools_details\":{\"turns\":1,\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}}\n\ndata: [DONE]\n\n".to_vec();
        let transport = FakeTransport::streaming(vec![Ok(TransportStream {
            status: 200,
            body: Box::new(Cursor::new(sse)),
            headers: vec![("x-generation-id".into(), "gen-header".into())],
        })]);
        let secrets = InMemorySecretStore::new();
        let (mut gw, sink) = recording_gateway();
        let resp = gw.handle(&stream_chat_request("m1"), &r, &transport, &secrets);
        assert_eq!(resp.status, 200);
        let mut body = resp.stream.expect("stream body");
        let mut got = Vec::new();
        body.read_to_end(&mut got).unwrap();
        drop(body);
        // Upstream response headers are not leaked to the client.
        assert!(resp
            .headers
            .iter()
            .all(|(k, _)| !k.eq_ignore_ascii_case("x-generation-id")));

        let events = sink.events();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.status, CompletionStatus::Success);
        assert_eq!(event.completeness, Completeness::Complete);
        assert_eq!(event.generation_id.as_deref(), Some("gen-header"));
        assert_eq!(event.response_model.as_deref(), Some("openai/gpt-4o"));
        assert_eq!(event.finish_reason.as_deref(), Some("stop"));
        assert!(event.ttft_ms.is_some());
        let usage = event.usage.as_ref().expect("usage");
        assert_eq!(usage.cache_read_tokens, Some(4));
        assert_eq!(usage.cache_write_tokens, Some(3));
        assert_eq!(usage.reasoning_tokens, Some(2));
        // Explicit zero cost remains Some(0), not absent.
        assert_eq!(usage.extra.get("cost"), Some(&json!(0)));
        assert_eq!(
            usage.extra.get("cost_details"),
            Some(&json!({"upstream_inference_cost": 0.0}))
        );
        assert_eq!(usage.extra.get("is_byok"), Some(&json!(false)));
        assert_eq!(
            usage.extra.get("deferred_tools_details"),
            Some(&json!({
                "turns": 1,
                "prompt_tokens": 10,
                "completion_tokens": 5,
                "total_tokens": 15
            }))
        );
    }

    #[test]
    fn usage_sink_streaming_without_header_or_usage_keeps_absent_fields() {
        let r = single_registry();
        let sse = b"data: {\"choices\":[]}\n\ndata: [DONE]\n\n".to_vec();
        let transport = FakeTransport::streaming(vec![Ok(TransportStream {
            status: 200,
            body: Box::new(Cursor::new(sse)),
            headers: vec![],
        })]);
        let secrets = InMemorySecretStore::new();
        let (mut gw, sink) = recording_gateway();
        let resp = gw.handle(&stream_chat_request("m1"), &r, &transport, &secrets);
        assert_eq!(resp.status, 200);
        let mut body = resp.stream.expect("stream body");
        let mut got = Vec::new();
        body.read_to_end(&mut got).unwrap();
        drop(body);
        let events = sink.events();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.status, CompletionStatus::Success);
        assert_eq!(event.completeness, Completeness::Partial);
        assert!(event.usage.is_none());
        assert_eq!(event.generation_id, None);
        assert_eq!(event.response_model, None);
        assert_eq!(event.finish_reason, None);
    }

    #[test]
    fn usage_sink_aborted_and_upstream_error_keep_identity_when_known() {
        let secrets = InMemorySecretStore::new();

        // Client abort after a chunk carrying identity metadata.
        let r = single_registry();
        let sse = b"data: {\"id\":\"gen-abort\",\"model\":\"openai/gpt-4o\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: {\"choices\":[]\n".to_vec();
        let transport = FakeTransport::streaming(vec![Ok(TransportStream {
            status: 200,
            body: Box::new(Cursor::new(sse)),
            headers: vec![],
        })]);
        let (mut gw, sink) = recording_gateway();
        let resp = gw.handle(&stream_chat_request("m1"), &r, &transport, &secrets);
        assert_eq!(resp.status, 200);
        let mut body = resp.stream.expect("stream body");
        let mut buf = [0u8; 4096];
        assert!(body.read(&mut buf).unwrap() > 0);
        drop(body);
        let events = sink.events();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.status, CompletionStatus::Aborted);
        assert!(event.usage.is_none());
        assert_eq!(event.generation_id.as_deref(), Some("gen-abort"));
        assert_eq!(event.response_model.as_deref(), Some("openai/gpt-4o"));
        assert_eq!(event.finish_reason.as_deref(), Some("stop"));

        // Upstream 4xx error event carries extractable response identity.
        let error_body = json!({
            "id": "gen-error-body",
            "model": "openai/gpt-4o",
            "choices": [{"finish_reason": "error"}],
            "error": {"message": "bad foo"}
        });
        let transport = FakeTransport::new(vec![Ok(UpstreamResponse {
            status: 400,
            body: error_body.to_string(),
            headers: vec![("x-generation-id".into(), "gen-error-header".into())],
        })]);
        let (mut gw, sink) = recording_gateway();
        let resp = gw.handle(
            &chat_request("m1"),
            &single_registry(),
            &transport,
            &secrets,
        );
        assert_eq!(resp.status, 400);
        let events = sink.events();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.status, CompletionStatus::UpstreamError);
        assert!(event.usage.is_none());
        assert!(event.error.is_some());
        assert_eq!(event.generation_id.as_deref(), Some("gen-error-header"));
        assert_eq!(event.response_model.as_deref(), Some("openai/gpt-4o"));
        assert_eq!(event.finish_reason.as_deref(), Some("error"));
    }
}
