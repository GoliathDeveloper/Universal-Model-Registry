//! In-memory usage, cost and latency tracking (design §6, audit A.7).
//!
//! The gateway keeps an ephemeral [`UsageStats`] aggregate in memory for the
//! lifetime of the process — it is **never** written to the registry (design
//! §5.4 / A.11). `GET /v1/usage` exposes a snapshot.
//!
//! ## Cost model
//!
//! For the winning candidate's [`Pricing`]:
//!
//! ```text
//! cost = (prompt_tokens * input_per_million
//!       + completion_tokens * output_per_million) / 1_000_000.0
//! ```
//!
//! A missing per-million field contributes `0.0`; a deployment with no pricing
//! contributes `0.0`.
//!
//! ## Currency simplification
//!
//! Costs are not currency-converted. `currency` defaults to `"USD"`; when the
//! first recorded response carries an explicit non-empty
//! `pricing.currency`, that code is adopted for the aggregate. If later
//! responses use a different currency, the aggregate keeps the first-seen code
//! and simply sums the raw numeric costs (no FX conversion). This is documented
//! as an intentional simplification for the in-memory counters.
//!
//! ## Streaming usage
//!
//! For SSE responses the gateway cannot decode a single JSON body. Instead
//! [`UsageTrackingReader`] wraps the upstream byte stream, passes bytes through
//! unmodified, and best-effort scans `data:` lines for a JSON `usage` object
//! (e.g. the final OpenAI chunk). When the stream ends (EOF, error or drop) the
//! request is recorded: tokens parsed from the stream if present, otherwise
//! `0` tokens, but the request itself is always counted.

use std::collections::BTreeMap;
use std::io::{self, Read};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use umr_core::deployment::Pricing;

use crate::canonical::Usage;

/// Per-provider (and per-model) usage aggregate.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ProviderUsage {
    /// Completed requests attributed to this provider.
    pub requests: u64,
    /// Sum of prompt (input) tokens.
    pub prompt_tokens: u64,
    /// Sum of completion (output) tokens.
    pub completion_tokens: u64,
    /// Sum of total tokens.
    pub total_tokens: u64,
    /// Estimated cost in the aggregate currency (see module docs).
    pub estimated_cost: f64,
}

/// Aggregate in-memory usage/cost/latency counters for the gateway process.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageStats {
    /// Number of completed responses (streaming and non-streaming).
    pub requests: u64,
    /// Sum of prompt (input) tokens.
    pub prompt_tokens: u64,
    /// Sum of completion (output) tokens.
    pub completion_tokens: u64,
    /// Sum of total tokens.
    pub total_tokens: u64,
    /// Estimated cost using each deployment's per-million pricing.
    pub estimated_cost: f64,
    /// Currency code for `estimated_cost` (defaults to `"USD"`).
    pub currency: String,
    /// Latency of the most recently completed response, in milliseconds.
    pub last_latency_ms: f64,
    /// Per-provider breakdown keyed by provider id.
    pub providers: BTreeMap<String, ProviderUsage>,
    /// Per-model breakdown keyed by the winning deployment's `model_id`
    /// (the provider-specific id that `GET /v1/models` lists).
    #[serde(default)]
    pub models: BTreeMap<String, ProviderUsage>,
}

impl Default for UsageStats {
    fn default() -> Self {
        Self {
            requests: 0,
            prompt_tokens: 0,
            completion_tokens: 0,
            total_tokens: 0,
            estimated_cost: 0.0,
            currency: "USD".to_string(),
            last_latency_ms: 0.0,
            providers: BTreeMap::new(),
            models: BTreeMap::new(),
        }
    }
}

/// Estimate the cost of one response from token counts and deployment pricing.
pub fn estimate_cost(prompt_tokens: u64, completion_tokens: u64, pricing: Option<&Pricing>) -> f64 {
    let Some(pricing) = pricing else {
        return 0.0;
    };
    let input = pricing.input_per_million.unwrap_or(0.0);
    let output = pricing.output_per_million.unwrap_or(0.0);
    (prompt_tokens as f64 * input + completion_tokens as f64 * output) / 1_000_000.0
}

impl UsageStats {
    /// Record one completed response.
    ///
    /// Missing usage counts as zero tokens but still increments `requests`
    /// and updates `last_latency_ms`. `pricing` is the winning candidate's
    /// deployment pricing, if any.
    pub fn record(
        &mut self,
        provider: &str,
        usage: Option<&Usage>,
        pricing: Option<&Pricing>,
        latency: Duration,
    ) {
        self.record_with_model(None, provider, usage, pricing, latency);
    }

    /// Record one completed response including a per-model breakdown entry.
    ///
    /// `model` is the winning deployment's provider-specific `model_id` (what
    /// `GET /v1/models` lists). Passing `None` (or an empty string) updates the
    /// totals and provider breakdown but leaves `models` untouched.
    pub fn record_with_model(
        &mut self,
        model: Option<&str>,
        provider: &str,
        usage: Option<&Usage>,
        pricing: Option<&Pricing>,
        latency: Duration,
    ) {
        let prompt = u64::from(usage.map(|u| u.prompt_tokens).unwrap_or(0));
        let completion = u64::from(usage.map(|u| u.completion_tokens).unwrap_or(0));
        let total = match usage {
            Some(u) if u.total_tokens != 0 => u64::from(u.total_tokens),
            Some(_) => prompt + completion,
            None => 0,
        };
        let cost = estimate_cost(prompt, completion, pricing);

        // Adopt the first explicit pricing currency for the aggregate; never
        // convert between currencies (documented simplification).
        if self.requests == 0 {
            if let Some(code) = pricing
                .and_then(|p| p.currency.as_deref())
                .map(str::trim)
                .filter(|c| !c.is_empty())
            {
                self.currency = code.to_string();
            }
        }

        self.requests = self.requests.saturating_add(1);
        self.prompt_tokens = self.prompt_tokens.saturating_add(prompt);
        self.completion_tokens = self.completion_tokens.saturating_add(completion);
        self.total_tokens = self.total_tokens.saturating_add(total);
        self.estimated_cost += cost;
        self.last_latency_ms = latency.as_secs_f64() * 1000.0;

        accumulate_entry(
            self.providers.entry(provider.to_string()).or_default(),
            prompt,
            completion,
            total,
            cost,
        );
        if let Some(model) = model.filter(|m| !m.is_empty()) {
            accumulate_entry(
                self.models.entry(model.to_string()).or_default(),
                prompt,
                completion,
                total,
                cost,
            );
        }
    }
}

fn accumulate_entry(
    entry: &mut ProviderUsage,
    prompt: u64,
    completion: u64,
    total: u64,
    cost: f64,
) {
    entry.requests = entry.requests.saturating_add(1);
    entry.prompt_tokens = entry.prompt_tokens.saturating_add(prompt);
    entry.completion_tokens = entry.completion_tokens.saturating_add(completion);
    entry.total_tokens = entry.total_tokens.saturating_add(total);
    entry.estimated_cost += cost;
}

/// Extract the full canonical [`Usage`] (including reasoning/cache detail
/// counters and raw provider extras such as `cost`/`opencode`) from a parsed
/// SSE JSON chunk's `usage` object. Returns `None` when the chunk has no
/// non-null `usage` object or it cannot be decoded.
pub fn extract_usage_from_chunk(chunk: &Value) -> Option<Usage> {
    let usage_value = chunk.get("usage")?;
    if usage_value.is_null() {
        return None;
    }
    serde_json::from_value::<Usage>(usage_value.clone()).ok()
}

/// Extract the full canonical [`Usage`] from one SSE line. Non-`data:` lines,
/// blank lines, `[DONE]`, and chunks without a usable `usage` object yield
/// `None`. This is the same parser [`UsageTrackingReader`] uses, exposed so
/// downstream consumers and tests can inspect detailed usage without
/// scraping totals.
pub fn extract_usage_from_sse_line(line: &str) -> Option<Usage> {
    parse_sse_json_line(line).and_then(|value| extract_usage_from_chunk(&value))
}

/// Parse the JSON payload of one SSE `data:` line (ignoring non-`data:` lines,
/// blank payloads and the `[DONE]` sentinel). Exposed for streaming metadata
/// capture that needs fields beyond `usage` (response `id`, `model`,
/// `finish_reason`).
pub fn parse_sse_json_line(line: &str) -> Option<Value> {
    let rest = line.trim_start().strip_prefix("data:")?;
    let rest = rest.trim();
    if rest.is_empty() || rest == "[DONE]" {
        return None;
    }
    serde_json::from_str::<Value>(rest).ok()
}

/// Maximum bytes buffered for a single SSE line while scanning for `usage`.
/// Longer lines are discarded from the parser (bytes still pass through to the
/// client unchanged) so a malformed upstream cannot grow memory unboundedly.
const MAX_SSE_LINE_BYTES: usize = 1024 * 1024;

/// Read wrapper that passes an SSE byte stream through unchanged while
/// best-effort parsing `usage` from `data:` JSON lines and recording the
/// completed request into shared [`UsageStats`] on EOF/error/drop.
pub struct UsageTrackingReader {
    inner: Box<dyn Read + Send>,
    usage: Arc<Mutex<UsageStats>>,
    provider: String,
    model: Option<String>,
    pricing: Option<Pricing>,
    started: Instant,
    line: Vec<u8>,
    parsed: Option<Usage>,
    finished: bool,
}

impl UsageTrackingReader {
    /// Wrap `inner`, recording a completion into `usage` when the stream ends.
    pub fn new(
        inner: Box<dyn Read + Send>,
        usage: Arc<Mutex<UsageStats>>,
        provider: impl Into<String>,
        pricing: Option<Pricing>,
        started: Instant,
    ) -> Self {
        Self {
            inner,
            usage,
            provider: provider.into(),
            model: None,
            pricing,
            started,
            line: Vec::new(),
            parsed: None,
            finished: false,
        }
    }

    /// Attach the winning deployment's provider-specific `model_id` so the
    /// completed request is also counted in the per-model breakdown.
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        let model = model.into();
        self.model = if model.is_empty() { None } else { Some(model) };
        self
    }

    fn observe(&mut self, chunk: &[u8]) {
        self.line.extend_from_slice(chunk);
        while let Some(pos) = self.line.iter().position(|&b| b == b'\n') {
            let raw: Vec<u8> = self.line.drain(..=pos).collect();
            let line = &raw[..raw.len() - 1];
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            self.parse_line(line);
        }
        if self.line.len() > MAX_SSE_LINE_BYTES {
            self.line.clear();
        }
    }

    fn parse_line(&mut self, line: &[u8]) {
        let Ok(text) = std::str::from_utf8(line) else {
            return;
        };
        if let Some(parsed) = extract_usage_from_sse_line(text) {
            self.parsed = Some(parsed);
        }
    }

    fn finish(&mut self) {
        if self.finished {
            return;
        }
        if !self.line.is_empty() {
            let raw = std::mem::take(&mut self.line);
            let line = raw.strip_suffix(b"\r").unwrap_or(&raw);
            self.parse_line(line);
        }
        self.finished = true;
        let latency = self.started.elapsed();
        let mut guard = match self.usage.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.record_with_model(
            self.model.as_deref(),
            &self.provider,
            self.parsed.as_ref(),
            self.pricing.as_ref(),
            latency,
        );
    }
}

impl Read for UsageTrackingReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.inner.read(buf) {
            Ok(0) => {
                self.finish();
                Ok(0)
            }
            Ok(n) => {
                self.observe(&buf[..n]);
                Ok(n)
            }
            Err(e) => {
                if e.kind() != io::ErrorKind::Interrupted {
                    self.finish();
                }
                Err(e)
            }
        }
    }
}

impl Drop for UsageTrackingReader {
    fn drop(&mut self) {
        self.finish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::io::Cursor;

    #[test]
    fn cost_uses_per_million_pricing() {
        let pricing = Pricing {
            input_per_million: Some(2.0),
            output_per_million: Some(6.0),
            cache_read_per_million: None,
            currency: Some("USD".to_string()),
        };
        let cost = estimate_cost(1000, 500, Some(&pricing));
        assert!((cost - 0.005).abs() < 1e-12);
        assert_eq!(estimate_cost(1000, 500, None), 0.0);
        let missing = Pricing {
            input_per_million: None,
            output_per_million: None,
            cache_read_per_million: None,
            currency: None,
        };
        assert_eq!(estimate_cost(1000, 500, Some(&missing)), 0.0);
    }

    #[test]
    fn record_accumulates_totals_and_provider_breakdown() {
        let pricing = Pricing {
            input_per_million: Some(2.0),
            output_per_million: Some(6.0),
            cache_read_per_million: None,
            currency: Some("USD".to_string()),
        };
        let mut stats = UsageStats::default();
        stats.record(
            "p1",
            Some(&Usage {
                prompt_tokens: 1000,
                completion_tokens: 500,
                total_tokens: 1500,
                ..Default::default()
            }),
            Some(&pricing),
            Duration::from_millis(25),
        );
        assert_eq!(stats.requests, 1);
        assert_eq!(stats.prompt_tokens, 1000);
        assert_eq!(stats.completion_tokens, 500);
        assert_eq!(stats.total_tokens, 1500);
        assert!((stats.estimated_cost - 0.005).abs() < 1e-12);
        assert_eq!(stats.currency, "USD");
        assert!((stats.last_latency_ms - 25.0).abs() < 1.0);
        let p = &stats.providers["p1"];
        assert_eq!(p.requests, 1);
        assert_eq!(p.total_tokens, 1500);
        assert!((p.estimated_cost - 0.005).abs() < 1e-12);
        // Legacy `record` without a model does not populate the model map.
        assert!(stats.models.is_empty());
    }

    #[test]
    fn record_with_model_accumulates_model_and_provider_breakdowns() {
        let pricing = Pricing {
            input_per_million: Some(2.0),
            output_per_million: Some(6.0),
            cache_read_per_million: None,
            currency: Some("USD".to_string()),
        };
        let mut stats = UsageStats::default();
        stats.record_with_model(
            Some("p1/m1"),
            "p1",
            Some(&Usage {
                prompt_tokens: 1000,
                completion_tokens: 500,
                total_tokens: 1500,
                ..Default::default()
            }),
            Some(&pricing),
            Duration::from_millis(10),
        );
        stats.record_with_model(
            Some("p1/m1"),
            "p1",
            Some(&Usage {
                prompt_tokens: 200,
                completion_tokens: 100,
                total_tokens: 300,
                ..Default::default()
            }),
            Some(&pricing),
            Duration::from_millis(5),
        );
        let m = &stats.models["p1/m1"];
        assert_eq!(m.requests, 2);
        assert_eq!(m.prompt_tokens, 1200);
        assert_eq!(m.completion_tokens, 600);
        assert_eq!(m.total_tokens, 1800);
        assert!((m.estimated_cost - 0.006).abs() < 1e-12);
        assert_eq!(stats.providers["p1"], *m);
        assert_eq!(stats.requests, 2);
        assert_eq!(stats.total_tokens, 1800);
    }

    #[test]
    fn tracking_reader_parses_sse_usage_and_passes_bytes_through() {
        let sse = b"data: {\"choices\":[]}\n\ndata: {\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}\n\ndata: [DONE]\n\n";
        let usage = Arc::new(Mutex::new(UsageStats::default()));
        let reader = UsageTrackingReader::new(
            Box::new(Cursor::new(sse.to_vec())),
            Arc::clone(&usage),
            "p1",
            None,
            Instant::now(),
        );
        let mut out = Vec::new();
        let mut reader = reader;
        reader.read_to_end(&mut out).unwrap();
        assert_eq!(out, sse);
        drop(reader);
        let stats = usage.lock().unwrap();
        assert_eq!(stats.requests, 1);
        assert_eq!(stats.prompt_tokens, 10);
        assert_eq!(stats.completion_tokens, 5);
        assert_eq!(stats.total_tokens, 15);
        assert_eq!(stats.providers["p1"].requests, 1);
        assert!(stats.models.is_empty());
    }

    #[test]
    fn tracking_reader_with_model_records_model_breakdown() {
        let sse = b"data: {\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}\n\n";
        let usage = Arc::new(Mutex::new(UsageStats::default()));
        let mut reader = UsageTrackingReader::new(
            Box::new(Cursor::new(sse.to_vec())),
            Arc::clone(&usage),
            "p1",
            None,
            Instant::now(),
        )
        .with_model("p1/m1");
        let mut out = Vec::new();
        reader.read_to_end(&mut out).unwrap();
        drop(reader);
        let stats = usage.lock().unwrap();
        assert_eq!(stats.models["p1/m1"].requests, 1);
        assert_eq!(stats.models["p1/m1"].prompt_tokens, 10);
        assert_eq!(stats.models["p1/m1"].completion_tokens, 5);
        assert_eq!(stats.models["p1/m1"].total_tokens, 15);
    }

    #[test]
    fn extract_usage_from_sse_line_returns_details_and_extras() {
        let line = "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15,\"prompt_tokens_details\":{\"cached_tokens\":4},\"completion_tokens_details\":{\"reasoning_tokens\":2},\"cost\":0.0012,\"opencode\":{\"billing_source\":\"subscription\",\"list_cost\":0.002,\"estimated\":false}}}";
        let usage = extract_usage_from_sse_line(line).expect("usage");
        assert_eq!(usage.prompt_tokens, 10);
        assert_eq!(usage.completion_tokens, 5);
        assert_eq!(usage.total_tokens, 15);
        assert_eq!(usage.cache_read_tokens, Some(4));
        assert_eq!(usage.reasoning_tokens, Some(2));
        assert_eq!(usage.cache_write_tokens, None);
        assert_eq!(usage.extra.get("cost"), Some(&serde_json::json!(0.0012)));
        assert_eq!(
            usage.extra.get("opencode"),
            Some(&serde_json::json!({
                "billing_source": "subscription",
                "list_cost": 0.002,
                "estimated": false
            }))
        );

        assert!(extract_usage_from_sse_line("data: [DONE]").is_none());
        assert!(extract_usage_from_sse_line("data: {\"choices\":[]}").is_none());
        assert!(extract_usage_from_sse_line("event: ping").is_none());

        let chunk = serde_json::json!({
            "usage": {"prompt_tokens": 3, "completion_tokens": 4, "total_tokens": 7,
                      "cost": 0.5}
        });
        let extracted = extract_usage_from_chunk(&chunk).expect("chunk usage");
        assert_eq!(extracted.total_tokens, 7);
        assert_eq!(extracted.extra.get("cost"), Some(&serde_json::json!(0.5)));
    }

    #[test]
    fn extract_usage_streaming_preserves_openrouter_metadata_and_zero_cost() {
        let line = "data: {\"id\":\"gen-1\",\"model\":\"openai/gpt-4o\",\"choices\":[{\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15,\"prompt_tokens_details\":{\"cached_tokens\":4,\"cache_write_tokens\":3},\"completion_tokens_details\":{\"reasoning_tokens\":2},\"cost\":0,\"cost_details\":{\"upstream_inference_cost\":0.0},\"is_byok\":false,\"deferred_tools_details\":{\"turns\":1,\"prompt_tokens\":10,\"completion_tokens\":5,\"total_tokens\":15}}}";
        let usage = extract_usage_from_sse_line(line).expect("usage");
        assert_eq!(usage.cache_read_tokens, Some(4));
        assert_eq!(usage.cache_write_tokens, Some(3));
        assert_eq!(usage.reasoning_tokens, Some(2));
        assert_eq!(usage.extra.get("cost"), Some(&serde_json::json!(0)));
        assert_eq!(
            usage.extra.get("cost_details"),
            Some(&serde_json::json!({"upstream_inference_cost": 0.0}))
        );
        assert_eq!(usage.extra.get("is_byok"), Some(&serde_json::json!(false)));
        assert_eq!(
            usage.extra.get("deferred_tools_details"),
            Some(&serde_json::json!({
                "turns": 1,
                "prompt_tokens": 10,
                "completion_tokens": 5,
                "total_tokens": 15
            }))
        );
        let chunk = parse_sse_json_line(line).expect("json chunk");
        assert_eq!(chunk["id"], "gen-1");
        assert_eq!(chunk["model"], "openai/gpt-4o");
        assert_eq!(chunk["choices"][0]["finish_reason"], "stop");
    }

    #[test]
    fn extract_usage_absent_cost_stays_absent() {
        let line =
            "data: {\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1,\"total_tokens\":2}}";
        let usage = extract_usage_from_sse_line(line).expect("usage");
        assert!(!usage.extra.contains_key("cost"));
    }

    #[test]
    fn tracking_reader_counts_request_without_usage() {
        let usage = Arc::new(Mutex::new(UsageStats::default()));
        let reader = UsageTrackingReader::new(
            Box::new(Cursor::new(b"data: {\"choices\":[]}\n\n".to_vec())),
            Arc::clone(&usage),
            "p1",
            None,
            Instant::now(),
        );
        drop(reader);
        let stats = usage.lock().unwrap();
        assert_eq!(stats.requests, 1);
        assert_eq!(stats.prompt_tokens, 0);
        assert_eq!(stats.completion_tokens, 0);
        assert_eq!(stats.total_tokens, 0);
    }
}
