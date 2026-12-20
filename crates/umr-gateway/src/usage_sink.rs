//! Optional, pure completed-request telemetry sink for the inference gateway
//! (Usage Telemetry Inc-7.2 groundwork).
//!
//! The gateway itself stays independent of `umr-usage` and SQLite: callers may
//! install an [`UsageSink`] (for example a thin adapter that maps a
//! [`CompletedRequest`] into the canonical usage ledger). For every handled
//! `/v1/chat/completions` request — non-streaming success, streaming success,
//! upstream failure (including all-candidates-failed and early 4xx returns),
//! and client abort / upstream interruption — exactly one [`CompletedRequest`]
//! event is emitted. When no sink is installed the default [`NoopSink`] simply
//! drops the event; existing gateway behaviour is unchanged.
//!
//! ## Caller attribution headers (allow-list)
//!
//! Only two optional caller-supplied headers are copied into events, matched
//! case-insensitively:
//!
//! * `x-umr-session-id` — caller session identifier → [`CompletedRequest::session_id`]
//! * `x-umr-agent` — caller agent identifier → [`CompletedRequest::agent_id`]
//!
//! Values are trimmed, stripped of control characters and capped at 128
//! characters; empty values are ignored. Every other header (including
//! `authorization`, cookies, and request bodies) is deliberately ignored and
//! never enters an event.
//!
//! ## Unknown vs. zero
//!
//! [`CompletedRequest::usage`] is `None` when no provider usage was decoded —
//! never fabricated as zero tokens. [`CompletedRequest::ttft_ms`] is `None`
//! when it was not measured (always for non-streaming requests);
//! [`CompletedRequest::tokens_per_second`] is derived only when completion
//! tokens and a non-zero duration are known. Error strings are short, sanitized
//! descriptions (control characters removed, URL tokens redacted, capped at
//! 256 characters) and never include auth header values or secrets.

use std::io::{self, Read};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::canonical::Usage;
use crate::transport::response_header;
use crate::usage::{extract_usage_from_chunk, parse_sse_json_line};

/// Allow-listed header carrying the caller session identifier.
pub const CALLER_SESSION_ID_HEADER: &str = "x-umr-session-id";
/// Allow-listed header carrying the caller agent identifier.
pub const CALLER_AGENT_HEADER: &str = "x-umr-agent";
/// Upstream response header carrying the provider generation id (OpenRouter).
pub const UPSTREAM_GENERATION_ID_HEADER: &str = "x-generation-id";

/// Maximum characters kept from an allow-listed caller header value.
const MAX_CALLER_FIELD_CHARS: usize = 128;
/// Maximum characters kept from a response-identity value (generation id, model,
/// finish reason, provider hint).
const MAX_IDENTITY_FIELD_CHARS: usize = 256;
/// Maximum characters kept in a sanitized error string.
const MAX_ERROR_CHARS: usize = 256;
/// Cap on buffered SSE line bytes while scanning a stream for `usage`.
const MAX_STREAM_LINE_BYTES: usize = 1024 * 1024;

/// Outcome status of a completed gateway request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompletionStatus {
    /// The request completed (2xx response or normal SSE end-of-stream).
    Success,
    /// The request failed before/without a usable upstream response.
    UpstreamError,
    /// The client disconnected or the response writer failed mid-stream.
    Aborted,
    /// The upstream stream failed/errored mid-transfer.
    Interrupted,
}

/// How complete the recorded event's usage/detail data is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Completeness {
    /// The request finished and usage data was captured (or the event carries
    /// all the fields the gateway can ever know for this path).
    Complete,
    /// The request finished (or was interrupted) but some data — typically
    /// usage — is missing.
    Partial,
    /// The request was aborted/interrupted before it could complete.
    Interrupted,
}

/// Caller identity extracted from the allow-listed request headers.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CallerIdentity {
    /// Value of `x-umr-session-id`, sanitized, if present and non-empty.
    pub session_id: Option<String>,
    /// Value of `x-umr-agent`, sanitized, if present and non-empty.
    pub agent_id: Option<String>,
}

/// One structured completed-request event emitted by the gateway.
///
/// Pure data: it contains no request bodies, prompts, completions, auth header
/// values, cookies, or secrets. Missing/unknown values are `None` instead of
/// fabricated zeros.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompletedRequest {
    /// Model id requested by the client (canonical/alias id).
    pub requested_model: String,
    /// Resolved deployment `model_id` (the provider-specific id sent upstream),
    /// when a candidate was selected.
    pub model_id: Option<String>,
    /// Registry provider key/id handling the request, when known.
    pub provider: Option<String>,
    /// Upstream protocol id (e.g. `openai-chat-completions`), when known.
    pub protocol: Option<String>,
    /// Whether the client asked for a streaming (SSE) response.
    pub streaming: bool,
    /// Completed status of the request.
    pub status: CompletionStatus,
    /// Completeness of the captured fields (especially `usage`).
    pub completeness: Completeness,
    /// Full extended canonical usage captured from the provider, including
    /// reasoning/cache detail counters and raw provider extras. `None` when
    /// unknown — never zero-filled.
    pub usage: Option<Usage>,
    /// Request duration from gateway handling start to completion/abort (ms).
    pub duration_ms: u64,
    /// Time to first streamed chunk/byte from request start (ms). Always `None`
    /// for non-streaming requests.
    pub ttft_ms: Option<u64>,
    /// Derived completion tokens per second; only present when usage completion
    /// tokens and a non-zero duration are known.
    pub tokens_per_second: Option<f64>,
    /// Number of candidates actually attempted (including fallback attempts).
    pub attempts: u32,
    /// Whether more than one candidate was attempted.
    pub fallback_used: bool,
    /// Caller session id from the allow-listed `x-umr-session-id` header.
    pub session_id: Option<String>,
    /// Caller agent id from the allow-listed `x-umr-agent` header.
    pub agent_id: Option<String>,
    /// Provider generation id when reported. Prefers the upstream response
    /// `X-Generation-Id` header (case-insensitive), falling back to the
    /// response body `id`, or the streaming chunk `id`. `None` when absent —
    /// never fabricated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_id: Option<String>,
    /// Response body `model` field (the provider-routed model), when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_model: Option<String>,
    /// First choice `finish_reason` from the response/stream terminal chunk,
    /// when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finish_reason: Option<String>,
    /// Explicit upstream provider hint from the response body `provider` field,
    /// when present. Never derived from caller attribution or configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upstream_provider: Option<String>,
    /// Event time (request completion/abort) as ISO-8601 UTC.
    pub occurred_at: String,
    /// Sanitized short error description for non-success events.
    pub error: Option<String>,
}

/// Optional completed-request sink installed on the gateway.
///
/// `record` is called synchronously once per handled request event, outside
/// the gateway's internal usage lock. Implementations must be cheap and must
/// not call back into the gateway (to avoid re-entrant deadlocks).
pub trait UsageSink: Send + Sync {
    /// Receive one completed-request event.
    fn record(&self, event: &CompletedRequest);
}

/// Default no-op sink (keeps existing gateway behaviour unchanged).
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopSink;

impl UsageSink for NoopSink {
    fn record(&self, _event: &CompletedRequest) {}
}

impl<T: UsageSink + ?Sized> UsageSink for Box<T> {
    fn record(&self, event: &CompletedRequest) {
        (**self).record(event);
    }
}

impl<T: UsageSink + ?Sized> UsageSink for Arc<T> {
    fn record(&self, event: &CompletedRequest) {
        (**self).record(event);
    }
}

/// Parse the allow-listed caller attribution headers from a request's header
/// pairs. Matches case-insensitively; ignores all other headers (never reads
/// `authorization`/cookies).
pub fn parse_caller_headers(headers: &[(String, String)]) -> CallerIdentity {
    let session_id =
        header_value(headers, CALLER_SESSION_ID_HEADER).and_then(sanitize_header_value);
    let agent_id = header_value(headers, CALLER_AGENT_HEADER).and_then(sanitize_header_value);
    CallerIdentity {
        session_id,
        agent_id,
    }
}

fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn sanitize_header_value(raw: &str) -> Option<String> {
    sanitize_bounded_value(raw, MAX_CALLER_FIELD_CHARS)
}

fn sanitize_bounded_value(raw: &str, max_chars: usize) -> Option<String> {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(max_chars)
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned.to_string())
    }
}

/// Sanitize a response-identity value (trim, strip control characters, cap
/// length); empty values become `None`.
pub fn sanitize_identity_value(raw: &str) -> Option<String> {
    sanitize_bounded_value(raw, MAX_IDENTITY_FIELD_CHARS)
}

/// Response identity fields extracted from upstream response headers and/or a
/// JSON response/chunk body. Every field is optional and never fabricated.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct ResponseIdentity {
    pub(crate) generation_id: Option<String>,
    pub(crate) response_model: Option<String>,
    pub(crate) finish_reason: Option<String>,
    pub(crate) upstream_provider: Option<String>,
}

impl ResponseIdentity {
    /// Merge identity fields from an upstream response. Generation id prefers
    /// the `X-Generation-Id` header (case-insensitive) over the body `id`.
    pub(crate) fn from_response(headers: &[(String, String)], value: Option<&Value>) -> Self {
        let header_generation_id = response_header(headers, UPSTREAM_GENERATION_ID_HEADER)
            .and_then(sanitize_identity_value);
        let body_generation_id = value
            .and_then(|v| v.get("id"))
            .and_then(Value::as_str)
            .and_then(sanitize_identity_value);
        Self {
            generation_id: header_generation_id.or(body_generation_id),
            response_model: json_string_field(value, "model"),
            finish_reason: value
                .and_then(|v| v.pointer("/choices/0/finish_reason"))
                .and_then(Value::as_str)
                .and_then(sanitize_identity_value),
            upstream_provider: json_string_field(value, "provider"),
        }
    }

    /// Merge identity fields from one streaming JSON chunk, filling only fields
    /// not yet known (header-derived values always win).
    pub(crate) fn observe_chunk(&mut self, chunk: &Value) {
        let chunk_identity = Self::from_response(&[], Some(chunk));
        self.fill_missing_from(chunk_identity);
    }

    /// Apply known identity fields onto a request event template, filling only
    /// fields still absent.
    pub(crate) fn apply_to(&self, template: &mut CompletedRequest) {
        if template.generation_id.is_none() {
            template.generation_id = self.generation_id.clone();
        }
        if template.response_model.is_none() {
            template.response_model = self.response_model.clone();
        }
        if template.finish_reason.is_none() {
            template.finish_reason = self.finish_reason.clone();
        }
        if template.upstream_provider.is_none() {
            template.upstream_provider = self.upstream_provider.clone();
        }
    }

    fn fill_missing_from(&mut self, other: Self) {
        if self.generation_id.is_none() {
            self.generation_id = other.generation_id;
        }
        if self.response_model.is_none() {
            self.response_model = other.response_model;
        }
        if self.finish_reason.is_none() {
            self.finish_reason = other.finish_reason;
        }
        if self.upstream_provider.is_none() {
            self.upstream_provider = other.upstream_provider;
        }
    }
}

fn json_string_field(value: Option<&Value>, key: &str) -> Option<String> {
    value
        .and_then(|v| v.get(key))
        .and_then(Value::as_str)
        .and_then(sanitize_identity_value)
}

/// Sanitize an error description for an event: control characters become
/// spaces, whitespace-delimited URL tokens (which could carry credentials) are
/// replaced with `[url]`, and the result is trimmed and capped at 256 chars.
pub fn sanitize_error(message: &str) -> String {
    let mut out = String::new();
    for token in message.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        if token.contains("://") {
            out.push_str("[url]");
        } else {
            for ch in token.chars() {
                if ch.is_control() {
                    out.push(' ');
                } else {
                    out.push(ch);
                }
            }
        }
    }
    let truncated: String = out.trim().chars().take(MAX_ERROR_CHARS).collect();
    truncated.trim().to_string()
}

/// Format a `SystemTime` as an ISO-8601 UTC timestamp with millisecond
/// precision (`YYYY-MM-DDTHH:MM:SS.mmmZ`), without a chrono dependency.
pub fn format_utc_iso8601(time: SystemTime) -> String {
    let duration = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = duration.as_secs();
    let millis = duration.subsec_millis();
    let days = (secs / 86_400) as i64;
    let sec_of_day = secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = sec_of_day / 3600;
    let minute = (sec_of_day % 3600) / 60;
    let second = sec_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// Convert days since the Unix epoch to a proleptic Gregorian `(year, month,
/// day)` using Howard Hinnant's civil-from-days algorithm.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

fn tokens_per_second(usage: Option<&Usage>, duration_ms: u64) -> Option<f64> {
    let usage = usage?;
    if duration_ms == 0 {
        return None;
    }
    Some(usage.completion_tokens as f64 / (duration_ms as f64 / 1000.0))
}

/// Stamp completion fields onto a template and produce the final event.
pub(crate) fn finalize_event(
    mut template: CompletedRequest,
    started: Instant,
    status: CompletionStatus,
    completeness: Completeness,
    usage: Option<Usage>,
    ttft_ms: Option<u64>,
    error: Option<String>,
) -> CompletedRequest {
    let duration_ms = elapsed_ms(started);
    template.status = status;
    template.completeness = completeness;
    template.tokens_per_second = tokens_per_second(usage.as_ref(), duration_ms);
    template.usage = usage;
    template.duration_ms = duration_ms;
    template.ttft_ms = ttft_ms;
    template.error = error.map(|message| sanitize_error(&message));
    template.occurred_at = format_utc_iso8601(SystemTime::now());
    template
}

enum StreamEnd {
    Eof,
    ReadError(String),
    Aborted,
}

/// Streaming reader adapter that copies bytes through unchanged, tracks TTFT
/// from request start to the first chunk, scans SSE `data:` lines for a full
/// [`Usage`] object, and emits exactly one [`CompletedRequest`] when the stream
/// ends (EOF, read error, or drop/client abort).
pub(crate) struct SinkStreamReader {
    inner: Box<dyn Read + Send>,
    sink: Arc<dyn UsageSink>,
    template: CompletedRequest,
    started: Instant,
    ttft_ms: Option<u64>,
    line: Vec<u8>,
    usage: Option<Usage>,
    identity: ResponseIdentity,
    finished: bool,
}

impl SinkStreamReader {
    pub(crate) fn new(
        inner: Box<dyn Read + Send>,
        sink: Arc<dyn UsageSink>,
        template: CompletedRequest,
        started: Instant,
    ) -> Self {
        let identity = ResponseIdentity {
            generation_id: template.generation_id.clone(),
            response_model: template.response_model.clone(),
            finish_reason: template.finish_reason.clone(),
            upstream_provider: template.upstream_provider.clone(),
        };
        Self {
            inner,
            sink,
            template,
            started,
            ttft_ms: None,
            line: Vec::new(),
            usage: None,
            identity,
            finished: false,
        }
    }

    fn observe_line(&mut self, text: &str) {
        let Some(value) = parse_sse_json_line(text) else {
            return;
        };
        if let Some(parsed) = extract_usage_from_chunk(&value) {
            self.usage = Some(parsed);
        }
        self.identity.observe_chunk(&value);
    }

    fn observe(&mut self, chunk: &[u8]) {
        self.line.extend_from_slice(chunk);
        while let Some(pos) = self.line.iter().position(|&b| b == b'\n') {
            let raw: Vec<u8> = self.line.drain(..=pos).collect();
            let line = &raw[..raw.len() - 1];
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if let Ok(text) = std::str::from_utf8(line) {
                self.observe_line(text);
            }
        }
        if self.line.len() > MAX_STREAM_LINE_BYTES {
            self.line.clear();
        }
    }

    fn finish(&mut self, end: StreamEnd) {
        if self.finished {
            return;
        }
        if !self.line.is_empty() {
            let raw = std::mem::take(&mut self.line);
            let line = raw.strip_suffix(b"\r").unwrap_or(&raw);
            if let Ok(text) = std::str::from_utf8(line) {
                self.observe_line(text);
            }
        }
        self.finished = true;
        let (status, completeness, error) = match end {
            StreamEnd::Eof => (
                CompletionStatus::Success,
                if self.usage.is_some() {
                    Completeness::Complete
                } else {
                    Completeness::Partial
                },
                None,
            ),
            StreamEnd::ReadError(message) => (
                CompletionStatus::Interrupted,
                Completeness::Interrupted,
                Some(message),
            ),
            StreamEnd::Aborted => (
                CompletionStatus::Aborted,
                if self.usage.is_some() {
                    Completeness::Partial
                } else {
                    Completeness::Interrupted
                },
                Some("client disconnected before stream completed".to_string()),
            ),
        };
        let mut template = self.template.clone();
        self.identity.apply_to(&mut template);
        let event = finalize_event(
            template,
            self.started,
            status,
            completeness,
            self.usage.clone(),
            self.ttft_ms,
            error,
        );
        self.sink.record(&event);
    }
}

impl Read for SinkStreamReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.inner.read(buf) {
            Ok(0) => {
                self.finish(StreamEnd::Eof);
                Ok(0)
            }
            Ok(n) => {
                if self.ttft_ms.is_none() {
                    self.ttft_ms = Some(elapsed_ms(self.started));
                }
                self.observe(&buf[..n]);
                Ok(n)
            }
            Err(e) => {
                if e.kind() != io::ErrorKind::Interrupted {
                    self.finish(StreamEnd::ReadError(e.to_string()));
                }
                Err(e)
            }
        }
    }
}

impl Drop for SinkStreamReader {
    fn drop(&mut self) {
        if !self.finished {
            self.finish(StreamEnd::Aborted);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Mutex;
    use std::time::Duration;

    use serde_json::json;

    #[derive(Default)]
    struct RecordingSink {
        events: Mutex<Vec<CompletedRequest>>,
    }

    impl RecordingSink {
        fn events(&self) -> Vec<CompletedRequest> {
            self.events.lock().unwrap().clone()
        }
    }

    impl UsageSink for RecordingSink {
        fn record(&self, event: &CompletedRequest) {
            self.events.lock().unwrap().push(event.clone());
        }
    }

    fn template(streaming: bool) -> CompletedRequest {
        CompletedRequest {
            requested_model: "m1".to_string(),
            model_id: Some("p1/m1".to_string()),
            provider: Some("p1".to_string()),
            protocol: Some("openai-chat-completions".to_string()),
            streaming,
            status: CompletionStatus::Success,
            completeness: Completeness::Complete,
            usage: None,
            duration_ms: 0,
            ttft_ms: None,
            tokens_per_second: None,
            attempts: 1,
            fallback_used: false,
            session_id: None,
            agent_id: None,
            generation_id: None,
            response_model: None,
            finish_reason: None,
            upstream_provider: None,
            occurred_at: String::new(),
            error: None,
        }
    }

    struct FailingReader {
        chunk: Vec<u8>,
        sent: bool,
        fail_with: io::ErrorKind,
    }

    impl Read for FailingReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if !self.sent {
                self.sent = true;
                let n = self.chunk.len().min(buf.len());
                buf[..n].copy_from_slice(&self.chunk[..n]);
                return Ok(n);
            }
            Err(io::Error::new(self.fail_with, "stream broke"))
        }
    }

    #[test]
    fn enums_serialize_snake_case() {
        assert_eq!(
            serde_json::to_value(CompletionStatus::Success).unwrap(),
            json!("success")
        );
        assert_eq!(
            serde_json::to_value(CompletionStatus::UpstreamError).unwrap(),
            json!("upstream_error")
        );
        assert_eq!(
            serde_json::to_value(CompletionStatus::Aborted).unwrap(),
            json!("aborted")
        );

        assert_eq!(
            serde_json::to_value(CompletionStatus::Interrupted).unwrap(),
            json!("interrupted")
        );
        assert_eq!(
            serde_json::to_value(Completeness::Complete).unwrap(),
            json!("complete")
        );
        assert_eq!(
            serde_json::to_value(Completeness::Partial).unwrap(),
            json!("partial")
        );
        assert_eq!(
            serde_json::to_value(Completeness::Interrupted).unwrap(),
            json!("interrupted")
        );
    }

    #[test]
    fn completed_request_round_trips_through_json() {
        let mut event = template(false);
        event.occurred_at = format_utc_iso8601(UNIX_EPOCH);
        event.usage = Some(Usage {
            prompt_tokens: 3,
            completion_tokens: 4,
            total_tokens: 7,
            reasoning_tokens: Some(1),
            cache_read_tokens: Some(2),
            cache_write_tokens: Some(0),
            extra: [("cost".to_string(), json!(0.01))].into_iter().collect(),
        });
        let encoded = serde_json::to_string(&event).unwrap();
        assert!(!encoded.contains("authorization"));
        let decoded: CompletedRequest = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, event);
    }

    #[test]
    fn format_utc_iso8601_formats_epoch_and_day_boundary() {
        assert_eq!(format_utc_iso8601(UNIX_EPOCH), "1970-01-01T00:00:00.000Z");
        let next_day = UNIX_EPOCH + Duration::from_millis(86_400_000 + 3_661_004);
        assert_eq!(format_utc_iso8601(next_day), "1970-01-02T01:01:01.004Z");
        // 2024-02-29 (leap day) 12:00:00 UTC = 1709208000 seconds.
        let leap = UNIX_EPOCH + Duration::from_secs(1_709_208_000);
        assert_eq!(format_utc_iso8601(leap), "2024-02-29T12:00:00.000Z");
    }

    #[test]
    fn parse_caller_headers_uses_only_allow_list_and_sanitizes() {
        let headers = vec![
            ("X-UMR-Session-ID".to_string(), "  sess-1\t ".to_string()),
            ("x-umr-agent".to_string(), "agent\nname".to_string()),
            ("authorization".to_string(), "Bearer top-secret".to_string()),
            ("cookie".to_string(), "sid=secret".to_string()),
            ("x-other".to_string(), "ignored".to_string()),
        ];
        let identity = parse_caller_headers(&headers);
        assert_eq!(identity.session_id.as_deref(), Some("sess-1"));
        assert_eq!(identity.agent_id.as_deref(), Some("agentname"));

        let long = "a".repeat(400);
        let identity = parse_caller_headers(&[
            ("x-umr-session-id".to_string(), "   ".to_string()),
            ("x-umr-agent".to_string(), long),
        ]);
        assert_eq!(identity.session_id, None);
        assert_eq!(identity.agent_id.unwrap().chars().count(), 128);
    }

    #[test]
    fn sanitize_error_redacts_urls_controls_and_caps_length() {
        let cleaned = sanitize_error(
            "connection failed to https://user:pass@example.test/v1?key=secret\r\nboom",
        );
        assert!(!cleaned.contains("user:pass"));
        assert!(!cleaned.contains("secret"));
        assert!(cleaned.contains("[url]"));
        assert!(!cleaned.contains('\n'));

        let cleaned = sanitize_error(&"x".repeat(1000));
        assert_eq!(cleaned.chars().count(), 256);
    }

    #[test]
    fn tokens_per_second_requires_usage_and_non_zero_duration() {
        let usage = Usage {
            prompt_tokens: 1,
            completion_tokens: 50,
            total_tokens: 51,
            ..Default::default()
        };
        assert_eq!(tokens_per_second(None, 100), None);
        assert_eq!(tokens_per_second(Some(&usage), 0), None);
        let tps = tokens_per_second(Some(&usage), 2000).unwrap();
        assert!((tps - 25.0).abs() < 1e-12);
    }

    #[test]
    fn sink_stream_reader_emits_success_with_usage_and_ttft() {
        let sink = Arc::new(RecordingSink::default());
        let sse = b"data: {\"choices\":[]}\n\ndata: {\"choices\":[],\"usage\":{\"prompt_tokens\":4,\"completion_tokens\":6,\"total_tokens\":10,\"cost\":0.5}}\n\ndata: [DONE]\n\n".to_vec();
        let started = Instant::now();
        let mut reader = SinkStreamReader::new(
            Box::new(io::Cursor::new(sse.clone())),
            Arc::clone(&sink) as Arc<dyn UsageSink>,
            template(true),
            started,
        );
        let mut got = Vec::new();
        reader.read_to_end(&mut got).unwrap();
        assert_eq!(got, sse);
        drop(reader);
        let events = sink.events();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.status, CompletionStatus::Success);
        assert_eq!(event.completeness, Completeness::Complete);
        assert!(event.streaming);
        assert!(event.ttft_ms.is_some());
        let usage = event.usage.as_ref().unwrap();
        assert_eq!(usage.total_tokens, 10);
        assert_eq!(usage.extra.get("cost"), Some(&json!(0.5)));
        assert!(!event.occurred_at.is_empty());
    }

    #[test]
    fn sink_stream_reader_no_usage_is_partial_and_none() {
        let sink = Arc::new(RecordingSink::default());
        let mut reader = SinkStreamReader::new(
            Box::new(io::Cursor::new(
                b"data: {\"choices\":[]}\n\ndata: [DONE]\n\n".to_vec(),
            )),
            Arc::clone(&sink) as Arc<dyn UsageSink>,
            template(true),
            Instant::now(),
        );
        let mut got = Vec::new();
        reader.read_to_end(&mut got).unwrap();
        drop(reader);
        let events = sink.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].status, CompletionStatus::Success);
        assert_eq!(events[0].completeness, Completeness::Partial);
        assert!(events[0].usage.is_none());
    }

    #[test]
    fn sink_stream_reader_read_error_emits_interrupted_once() {
        let sink = Arc::new(RecordingSink::default());
        let mut reader = SinkStreamReader::new(
            Box::new(FailingReader {
                chunk: b"data: {\"choices\":[]}\n".to_vec(),
                sent: false,
                fail_with: io::ErrorKind::ConnectionReset,
            }),
            Arc::clone(&sink) as Arc<dyn UsageSink>,
            template(true),
            Instant::now(),
        );
        let mut buf = [0u8; 8];
        assert!(reader.read(&mut buf).is_ok());
        assert!(reader.read(&mut buf).is_err());
        drop(reader);
        let events = sink.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].status, CompletionStatus::Interrupted);
        assert_eq!(events[0].completeness, Completeness::Interrupted);
        assert!(events[0].usage.is_none());
        assert!(events[0].ttft_ms.is_some());
        assert!(events[0].error.is_some());
    }

    #[test]
    fn sink_stream_reader_drop_before_eof_emits_aborted_once() {
        let sink = Arc::new(RecordingSink::default());
        let sse = b"data: {\"choices\":[],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":2,\"total_tokens\":3}}\n\n".to_vec();
        let mut reader = SinkStreamReader::new(
            Box::new(io::Cursor::new(sse)),
            Arc::clone(&sink) as Arc<dyn UsageSink>,
            template(true),
            Instant::now(),
        );
        let mut buf = [0u8; 1024];
        assert!(reader.read(&mut buf).unwrap() > 0);
        drop(reader);
        let events = sink.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].status, CompletionStatus::Aborted);
        assert_eq!(events[0].completeness, Completeness::Partial);
        assert_eq!(events[0].usage.as_ref().unwrap().total_tokens, 3);
    }

    #[test]
    fn completed_request_identity_fields_round_trip_and_skip_absent() {
        let mut event = template(false);
        event.occurred_at = format_utc_iso8601(UNIX_EPOCH);
        let encoded = serde_json::to_string(&event).unwrap();
        assert!(!encoded.contains("generation_id"));
        assert!(!encoded.contains("response_model"));
        assert!(!encoded.contains("finish_reason"));
        assert!(!encoded.contains("upstream_provider"));

        event.generation_id = Some("gen-abc".to_string());
        event.response_model = Some("openai/gpt-4o".to_string());
        event.finish_reason = Some("stop".to_string());
        event.upstream_provider = Some("OpenAI".to_string());
        let encoded = serde_json::to_string(&event).unwrap();
        let decoded: CompletedRequest = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, event);
        assert_eq!(decoded.generation_id.as_deref(), Some("gen-abc"));
        assert_eq!(decoded.response_model.as_deref(), Some("openai/gpt-4o"));
        assert_eq!(decoded.finish_reason.as_deref(), Some("stop"));
        assert_eq!(decoded.upstream_provider.as_deref(), Some("OpenAI"));

        // Older events without the additive fields still deserialize.
        let legacy = json!({
            "requested_model": "m1",
            "model_id": null,
            "provider": null,
            "protocol": null,
            "streaming": false,
            "status": "success",
            "completeness": "complete",
            "usage": null,
            "duration_ms": 1,
            "ttft_ms": null,
            "tokens_per_second": null,
            "attempts": 1,
            "fallback_used": false,
            "session_id": null,
            "agent_id": null,
            "occurred_at": "1970-01-01T00:00:00.000Z",
            "error": null
        });
        let decoded: CompletedRequest = serde_json::from_value(legacy).unwrap();
        assert_eq!(decoded.generation_id, None);
        assert_eq!(decoded.response_model, None);
        assert_eq!(decoded.finish_reason, None);
        assert_eq!(decoded.upstream_provider, None);
    }

    #[test]
    fn sink_stream_reader_captures_terminal_chunk_identity_and_usage_extras() {
        let sink = Arc::new(RecordingSink::default());
        let sse = b"data: {\"id\":\"gen-body\",\"model\":\"openai/gpt-4o\",\"choices\":[{\"delta\":{\"content\":\"hi\"}}]}\n\ndata: {\"id\":\"gen-body\",\"model\":\"openai/gpt-4o\",\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15,\"prompt_tokens_details\":{\"cached_tokens\":4,\"cache_write_tokens\":3},\"completion_tokens_details\":{\"reasoning_tokens\":2},\"cost\":0,\"cost_details\":{\"upstream_inference_cost\":0.0},\"is_byok\":false,\"deferred_tools_details\":{\"turns\":1,\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}}\n\ndata: [DONE]\n\n".to_vec();
        let mut template = template(true);
        template.generation_id = Some("gen-header".to_string());
        let mut reader = SinkStreamReader::new(
            Box::new(io::Cursor::new(sse)),
            Arc::clone(&sink) as Arc<dyn UsageSink>,
            template,
            Instant::now(),
        );
        let mut got = Vec::new();
        reader.read_to_end(&mut got).unwrap();
        drop(reader);
        let events = sink.events();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.status, CompletionStatus::Success);
        assert_eq!(event.completeness, Completeness::Complete);
        // Header generation id wins over the streamed body id.
        assert_eq!(event.generation_id.as_deref(), Some("gen-header"));
        assert_eq!(event.response_model.as_deref(), Some("openai/gpt-4o"));
        assert_eq!(event.finish_reason.as_deref(), Some("stop"));
        assert!(event.ttft_ms.is_some());
        let usage = event.usage.as_ref().expect("usage");
        assert_eq!(usage.cache_read_tokens, Some(4));
        assert_eq!(usage.cache_write_tokens, Some(3));
        assert_eq!(usage.reasoning_tokens, Some(2));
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
    fn sink_stream_reader_body_only_identity_and_no_usage_stays_none() {
        let sink = Arc::new(RecordingSink::default());
        let sse = b"data: {\"id\":\"gen-body\",\"model\":\"openai/gpt-4o\",\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n".to_vec();
        let mut reader = SinkStreamReader::new(
            Box::new(io::Cursor::new(sse)),
            Arc::clone(&sink) as Arc<dyn UsageSink>,
            template(true),
            Instant::now(),
        );
        let mut got = Vec::new();
        reader.read_to_end(&mut got).unwrap();
        drop(reader);
        let events = sink.events();
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.generation_id.as_deref(), Some("gen-body"));
        assert_eq!(event.response_model.as_deref(), Some("openai/gpt-4o"));
        assert_eq!(event.finish_reason.as_deref(), Some("length"));
        assert_eq!(event.completeness, Completeness::Partial);
        assert!(event.usage.is_none());
    }

    #[test]
    fn response_identity_prefers_header_and_sanitizes_values() {
        let headers = vec![(
            "X-Generation-ID".to_string(),
            "  gen-\u{0007}header  ".to_string(),
        )];
        let body = json!({
            "id": "gen-body",
            "model": "openai/gpt-4o",
            "provider": "OpenAI",
            "choices": [{"finish_reason": "stop"}]
        });
        let identity = ResponseIdentity::from_response(&headers, Some(&body));
        assert_eq!(identity.generation_id.as_deref(), Some("gen-header"));
        assert_eq!(identity.response_model.as_deref(), Some("openai/gpt-4o"));
        assert_eq!(identity.finish_reason.as_deref(), Some("stop"));
        assert_eq!(identity.upstream_provider.as_deref(), Some("OpenAI"));

        let body_only = ResponseIdentity::from_response(&[], Some(&body));
        assert_eq!(body_only.generation_id.as_deref(), Some("gen-body"));

        let absent = ResponseIdentity::from_response(&[], Some(&json!({"choices": []})));
        assert_eq!(absent.generation_id, None);
        assert_eq!(absent.response_model, None);
        assert_eq!(absent.finish_reason, None);
        assert_eq!(absent.upstream_provider, None);

        let long = "x".repeat(400);
        assert_eq!(
            sanitize_identity_value(&long).unwrap().chars().count(),
            MAX_IDENTITY_FIELD_CHARS
        );
    }
}
