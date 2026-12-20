//! Usage telemetry agent adapters (spec doc 14 §8, doc 19 §1).
//!
//! This module is the **shared importer scaffolding** for every agent usage
//! adapter in `umr-adapters`. Each agent lives in its own file and follows the
//! same small convention so later adapter agents can fill one file at a time
//! without touching shared code:
//!
//! ```text
//! usage/
//!   mod.rs        shared helpers, ParseOutcome, registry (this file)
//!   pi.rs         Pi v3 session JSONL importer (Inc-3a, implemented)
//!   opencode.rs   OpenCode session export / SQLite rows (Inc-4, stub)
//!   claude.rs     Claude Code transcripts
//!   codex.rs      Codex rollout JSONL
//!   gemini.rs     Gemini CLI session JSON
//!   aider.rs      Aider analytics JSONL
//!   copilot_cli.rs GitHub Copilot CLI hooks (research)
//!   antigravity.rs Google Antigravity hooks (research)
//! ```
//!
//! ## Per-agent module contract
//!
//! Every `usage/<agent>.rs` module must expose, with stable names:
//!
//! * `pub const ADAPTER_ID: &str;`
//! * `pub fn adapter_id() -> &'static str;`
//! * `pub struct <Agent>UsageAdapter;` implementing
//!   [`umr_usage::adapter::IntegrationAdapter`],
//!   [`umr_usage::adapter::AgentUsageAdapter`] and
//!   [`umr_usage::adapter::SessionLogImporter`].
//! * `pub fn parse_text(text: &str) -> ParseOutcome;` — pure parser over
//!   source text, no filesystem/env access, never panics on malformed input.
//! * `pub fn detect_in(home: &Path) -> AdapterDetection;` — read-only
//!   detection over an explicit home (never ambient `$HOME`); absent data →
//!   `AdapterDetection::no_data(..)`, zero events, declared capabilities.
//! * `pub fn import_from_path(path: &Path) -> Result<ImportBatch, UsageError>;`
//!   and `pub fn import_in(home: &Path) -> Result<ImportBatch, UsageError>;`
//!   — thin filesystem wrappers around the pure parser.
//!
//! The module is registered in [`all_importers`] / [`importer_for`] in this
//! file. Adapter agents replace only their own module file; the shared
//! convention, registry entry and helper signatures stay stable.
//!
//! ## Shared rules (doc 19 §1)
//!
//! * **Null, never zero.** Missing tokens/costs/currency/duration stay `None`
//!   (`null` in JSON); the ingest layer never fabricates zero.
//! * **Privacy allow-list.** Prompt/response text, `content` blocks, tool
//!   outputs, credentials and account identifiers are never deserialized into
//!   events or diagnostics. Structural metadata passes through
//!   [`sanitize_structural`] (which uses `umr_usage::event::sanitize_metadata_value`).
//! * **Deterministic idempotency.** Every emitted event carries an explicit
//!   `idempotency_key` derived only from structural ids/timestamps (≤ 512
//!   chars, no content). See [`entry_idempotency_key`] and the Pi module docs.
//! * **Schema ids.** Pi keeps its existing source-format tag
//!   [`PI_SCHEMA_VERSION`] (`pi-session-jsonl-v3`, matching the fixtures,
//!   `umr-storage` and `example_usage_event.json`). Tier-1 adapters use the
//!   shared [`SHARED_SCHEMA_VERSION`] (`"1"`) per doc 19 §1.1 and list their
//!   source-format tag in `supported_formats()` / compatibility
//!   `supported_versions`.
//! * **Capabilities.** `capabilities()` returns `AdapterCapabilities` with an
//!   explicit state for all 13 required capabilities (`completed()`); stubs
//!   declare all `Unknown` with compatibility status `Researching`.
//! * **Detection.** `detect_in(home)` returns `Available` only when real data
//!   exists, otherwise `NoData` with a reason string.

pub mod aider;
pub mod antigravity;
pub mod claude;
pub mod codex;
pub mod copilot_cli;
pub mod gemini;
pub mod opencode;
pub mod pi;

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};
use umr_usage::adapter::{
    AdapterDetection, AgentUsageAdapter, ImportBatch, ParseDiagnostic, ParsedEvents,
};
use umr_usage::capability::{
    AdapterCapabilities, CapabilityState, IntegrationMethod, IntegrationStatus, RequiredCapability,
};
use umr_usage::compat::{default_compatibility_registry, CompatibilityRecord};
use umr_usage::event::{sanitize_metadata_value, IntegrationEvent, UsageEvent};
use umr_usage::health::AdapterHealth;
use umr_usage::UsageError;

/// Shared versioned adapter event schema id for Tier-1 adapters (doc 19 §1.1).
pub const SHARED_SCHEMA_VERSION: &str = "1";

/// Pi source-format / adapter schema tag (crate-standard, matches fixtures and
/// existing storage/API/extension tests).
pub const PI_SCHEMA_VERSION: &str = "pi-session-jsonl-v3";

/// Result of a pure adapter text parse: canonical envelopes plus non-fatal
/// counts and diagnostics.
///
/// `skipped` counts valid-but-non-usage lines (headers, context entries, user
/// messages, assistant messages without `usage`, custom/unknown entry types).
/// `malformed` counts structurally unusable lines (unparseable JSON,
/// truncated lines, usage-bearing entries without a usable timestamp); those
/// lines are skipped but surfaced through diagnostics and [`ParseOutcome::health`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ParseOutcome {
    /// Integration envelopes (`Inference` events carry a `UsageEvent`).
    pub events: Vec<IntegrationEvent>,
    /// Valid lines intentionally ignored (no usage payload).
    pub skipped: usize,
    /// Unusable lines skipped and diagnosed as malformed.
    pub malformed: usize,
    /// Non-fatal parse diagnostics (never contain prompt/completion text).
    pub diagnostics: Vec<ParseDiagnostic>,
}

impl ParseOutcome {
    /// Build an outcome from already-collected parts.
    pub fn new(
        events: Vec<IntegrationEvent>,
        skipped: usize,
        malformed: usize,
        diagnostics: Vec<ParseDiagnostic>,
    ) -> Self {
        Self {
            events,
            skipped,
            malformed,
            diagnostics,
        }
    }

    /// Convert into the `SessionLogImporter` return type (diagnostics preserved).
    pub fn into_parsed_events(self) -> ParsedEvents {
        ParsedEvents {
            events: self.events,
            diagnostics: self.diagnostics,
        }
    }

    /// Borrow the `UsageEvent` payload of every inference event.
    pub fn usage_events(&self) -> Vec<&UsageEvent> {
        self.events
            .iter()
            .filter_map(|e| e.usage.as_ref())
            .collect()
    }

    /// Build an [`AdapterHealth`] snapshot for this parse run.
    ///
    /// `ok_count` is the number of events produced, `error_count` the number of
    /// malformed lines; `last_error` summarizes malformed diagnostics without
    /// echoing any source text.
    pub fn health(
        &self,
        adapter_id: &str,
        schema_version: &str,
        at: impl Into<String>,
    ) -> AdapterHealth {
        let mut health = AdapterHealth::new(adapter_id, schema_version);
        health.last_run = Some(at.into());
        health.ok_count = self.events.len() as u64;
        health.error_count = self.malformed as u64;
        if self.malformed > 0 {
            health.last_error = Some(format!("{} malformed line(s) skipped", self.malformed));
            health.status = Some("degraded".to_string());
        } else {
            health.status = Some("ok".to_string());
        }
        health
    }
}

/// Outcome → `ParsedEvents` helper for `SessionLogImporter` implementations.
pub fn parse_outcome_to_parsed_events(outcome: ParseOutcome) -> ParsedEvents {
    outcome.into_parsed_events()
}

// ---------------------------------------------------------------------------
// Null-preserving JSON helpers
// ---------------------------------------------------------------------------

/// Non-negative integer token/count from a JSON value. Negative, fractional,
/// non-finite or non-numeric values become `None` (never `0`).
pub fn json_u64(value: Option<&Value>) -> Option<u64> {
    let value = value?;
    match value {
        Value::Number(n) => {
            if let Some(v) = n.as_u64() {
                Some(v)
            } else if let Some(v) = n.as_f64() {
                if v.is_finite() && v >= 0.0 && v.fract() == 0.0 && v <= u64::MAX as f64 {
                    Some(v as u64)
                } else {
                    None
                }
            } else {
                None
            }
        }
        _ => None,
    }
}

/// First present value among candidate keys, mapped through [`json_u64`].
pub fn json_u64_alias<'a, I>(object: &'a Value, keys: I) -> Option<u64>
where
    I: IntoIterator<Item = &'a str>,
{
    keys.into_iter().find_map(|key| json_u64(object.get(key)))
}

/// Finite non-negative `f64` from a JSON value (for money in major units).
pub fn json_f64(value: Option<&Value>) -> Option<f64> {
    let number = value?.as_f64()?;
    if number.is_finite() && number >= 0.0 {
        Some(number)
    } else {
        None
    }
}

/// Boolean from a JSON value (strict: must be a JSON boolean).
pub fn json_bool(value: Option<&Value>) -> Option<bool> {
    value?.as_bool()
}

/// Trimmed non-empty string from a JSON value.
pub fn non_empty_string(value: Option<&Value>) -> Option<String> {
    let raw = value?.as_str()?.trim();
    if raw.is_empty() {
        None
    } else {
        Some(raw.to_string())
    }
}

/// Trimmed non-empty `String` from an `Option<&str>`.
pub fn non_empty_str(value: Option<&str>) -> Option<String> {
    let raw = value?.trim();
    if raw.is_empty() {
        None
    } else {
        Some(raw.to_string())
    }
}

/// Convert major currency units (e.g. dollars) to integer nanos, rounding.
/// Negative/non-finite values map to `None`.
pub fn major_units_to_nanos(amount: f64) -> Option<i64> {
    if !amount.is_finite() || amount < 0.0 {
        return None;
    }
    let nanos = amount * 1_000_000_000.0;
    if nanos > i64::MAX as f64 {
        return None;
    }
    Some(nanos.round() as i64)
}

/// Epoch milliseconds → canonical RFC3339 UTC with millisecond precision
/// (`YYYY-MM-DDTHH:MM:SS.mmmZ`). Negative/out-of-range inputs become `None`.
pub fn epoch_ms_to_rfc3339(ms: i64) -> Option<String> {
    if ms < 0 {
        return None;
    }
    let secs = ms.div_euclid(1_000);
    let millis = ms.rem_euclid(1_000);
    let base = umr_usage::event::format_rfc3339_utc(secs);
    // base ends with 'Z': insert ".mmm" before it.
    let stem = base.strip_suffix('Z')?;
    Some(format!("{stem}.{millis:03}Z"))
}

/// Parse an RFC3339 UTC string OR epoch-millisecond number into RFC3339 UTC.
///
/// String timestamps that already validate as RFC3339 UTC are preserved
/// verbatim (their precision is not rewritten). Non-UTC or invalid strings
/// return `None`.
pub fn normalize_timestamp(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => {
            let trimmed = s.trim();
            if umr_usage::event::is_valid_rfc3339_utc(trimmed) {
                Some(trimmed.to_string())
            } else {
                None
            }
        }
        Value::Number(n) => {
            let ms = n
                .as_i64()
                .or_else(|| n.as_f64().map(|v| v.trunc() as i64))?;
            epoch_ms_to_rfc3339(ms)
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Structural metadata sanitizer
// ---------------------------------------------------------------------------

/// Sanitize structural metadata through the shared allow-list and drop empty
/// objects/null so no empty metadata blob is persisted.
pub fn sanitize_structural(value: Value) -> Option<Value> {
    let clean = sanitize_metadata_value(&value);
    match &clean {
        Value::Null => None,
        Value::Object(map) => {
            if map.is_empty() {
                None
            } else {
                Some(clean)
            }
        }
        Value::Array(items) => {
            if items.is_empty() {
                None
            } else {
                Some(clean)
            }
        }
        _ => Some(clean),
    }
}

/// Build a JSON object from optional key/value pairs, omitting `None` values.
pub fn structural_object(pairs: Vec<(&str, Option<Value>)>) -> Option<Value> {
    let mut map = Map::new();
    for (key, value) in pairs {
        if let Some(value) = value {
            map.insert(key.to_string(), value);
        }
    }
    if map.is_empty() {
        None
    } else {
        sanitize_structural(Value::Object(map))
    }
}

// ---------------------------------------------------------------------------
// Deterministic idempotency helpers
// ---------------------------------------------------------------------------

/// Entry-id idempotency key convention used by the Pi importer for entries
/// without a live-extension equivalent: `<adapter>:<session>:<entry_id>`.
///
/// Missing session falls back to `unknown-session`; missing entry id falls back
/// to `unknown-entry` so the key stays deterministic and within 512 chars.
pub fn entry_idempotency_key(
    adapter_id: &str,
    session_id: Option<&str>,
    entry_id: Option<&str>,
) -> String {
    let session = non_empty_str(session_id).unwrap_or_else(|| "unknown-session".to_string());
    let entry = non_empty_str(entry_id).unwrap_or_else(|| "unknown-entry".to_string());
    let key = format!("{adapter_id}:{session}:{entry}");
    if key.len() > 512 {
        key.chars().take(512).collect()
    } else {
        key
    }
}

/// Lowercase hex SHA-256 digest (pure Rust, no external crate).
pub fn sha256_hex(bytes: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (bytes.len() as u64).wrapping_mul(8);
    let mut data = bytes.to_vec();
    data.push(0x80);
    while data.len() % 64 != 56 {
        data.push(0);
    }
    data.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in data.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, word) in w.iter_mut().take(16).enumerate() {
            let start = i * 4;
            *word = u32::from_be_bytes([
                chunk[start],
                chunk[start + 1],
                chunk[start + 2],
                chunk[start + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let mut a = h[0];
        let mut b = h[1];
        let mut c = h[2];
        let mut d = h[3];
        let mut e = h[4];
        let mut f = h[5];
        let mut g = h[6];
        let mut hh = h[7];
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }
    let mut out = String::with_capacity(64);
    for word in h {
        out.push_str(&format!("{word:08x}"));
    }
    out
}

/// SHA-256 hex of the compact, key-sorted JSON serialization of `value`
/// (matching JavaScript `stableStringify` + SHA-256 for the Pi extension).
pub fn stable_json_sha256_hex(value: &Value) -> String {
    // serde_json's default `Map` is a `BTreeMap`, so `to_string` emits keys in
    // sorted order exactly like the JS stableStringify helper.
    let serialized = serde_json::to_string(value).unwrap_or_default();
    sha256_hex(serialized.as_bytes())
}

// ---------------------------------------------------------------------------
// Compatibility record helper
// ---------------------------------------------------------------------------

/// Compatibility row for an adapter id: the shared default registry row when
/// present (`pi`, `opencode`, `claude-code`, `codex`, `aider`, `gemini-cli`),
/// otherwise a minimal `Researching` placeholder that still passes
/// `CompatibilityRecord::validate()`.
pub fn base_compatibility_record(adapter_id: &str) -> CompatibilityRecord {
    let registry = default_compatibility_registry();
    if let Some(record) = registry.get(adapter_id) {
        return record.clone();
    }
    CompatibilityRecord {
        agent_id: adapter_id.to_string(),
        vendor: None,
        integration_methods: vec![umr_usage::capability::IntegrationMethod::StructuredSessionLog],
        operating_systems: vec![
            "macOS".to_string(),
            "Linux".to_string(),
            "Windows".to_string(),
        ],
        supported_versions: vec!["unverified".to_string()],
        telemetry_fields: RequiredCapability::ALL
            .iter()
            .map(|c| c.as_str().to_string())
            .collect(),
        subagent_support: Some(umr_usage::capability::CapabilityState::Unknown),
        provider_flexibility: Some("unknown".to_string()),
        local_model_support: Some("unknown".to_string()),
        integration_status: IntegrationStatus::Researching,
        last_verified: Some("2026-12-20".to_string()),
        docs_links: vec!["https://github.com/".to_string()],
        updated_at: "2026-12-20T00:00:00Z".to_string(),
    }
}

// ---------------------------------------------------------------------------
// Ecosystem compatibility registry (Tier 2 / Tier 3 research rows, doc 15)
// ---------------------------------------------------------------------------

/// Static timestamp for unverified ecosystem rows (matches doc 15's research
/// date). Kept separate from `last_verified`, which stays `None` until an
/// adapter is actually verified against captured fixtures.
const ECOSYSTEM_RECORD_UPDATED_AT: &str = "2026-12-20T00:00:00Z";

#[allow(clippy::too_many_arguments)]
fn ecosystem_record(
    agent_id: &str,
    vendor: &str,
    integration_methods: &[IntegrationMethod],
    operating_systems: &[&str],
    subagent_support: CapabilityState,
    provider_flexibility: &str,
    local_model_support: &str,
    integration_status: IntegrationStatus,
    docs_links: &[&str],
) -> CompatibilityRecord {
    CompatibilityRecord {
        agent_id: agent_id.to_string(),
        vendor: Some(vendor.to_string()),
        integration_methods: integration_methods.to_vec(),
        operating_systems: operating_systems.iter().map(|s| (*s).to_string()).collect(),
        // Research stage: no source format or version has been verified yet.
        supported_versions: vec!["unverified".to_string()],
        telemetry_fields: RequiredCapability::ALL
            .iter()
            .map(|c| c.as_str().to_string())
            .collect(),
        subagent_support: Some(subagent_support),
        provider_flexibility: Some(provider_flexibility.to_string()),
        local_model_support: Some(local_model_support.to_string()),
        integration_status,
        // No ecosystem adapter is implemented or fixture-verified yet.
        last_verified: None,
        docs_links: docs_links.iter().map(|s| (*s).to_string()).collect(),
        updated_at: ECOSYSTEM_RECORD_UPDATED_AT.to_string(),
    }
}

/// Research-backed compatibility rows for the **unimplemented** Tier 2 and
/// Tier 3 agents in `Markdowns/15-extended-coding-agent-integration.md` §3.2
/// (7 Tier 2 + 9 Tier 3 = 16 records, deterministic Tier-2-then-Tier-3 order).
///
/// These are honest planning rows: no adapter exists yet, so every record has
/// `last_verified: None`, `supported_versions: ["unverified"]`, and only
/// `Researching` status (or `Deprecated` for Roo Code, whose upstream
/// extension shut down per the report) — never `Supported` or `Experimental`.
/// The 8 implemented adapters (`adapter_ids()`) are intentionally excluded; use
/// [`all_compatibility_records`] to merge adapter-declared rows with these
/// rows (deduped by `agent_id`, adapter-provided rows win).
///
/// Capability state for these agents is exposed separately by
/// [`ecosystem_capabilities`] and is all-`Unknown` until verified.
pub fn ecosystem_compatibility_records() -> Vec<CompatibilityRecord> {
    let all_desktop = &["macOS", "Linux", "Windows"][..];
    vec![
        // ---- Tier 2 (7) --------------------------------------------------
        ecosystem_record(
            "cursor",
            "Anysphere",
            &[IntegrationMethod::IdeIntegration, IntegrationMethod::CloudApi],
            all_desktop,
            CapabilityState::Unknown,
            "high (OpenAI/Anthropic/Google/xAI/Azure/Bedrock + Auto; documented knowledge, verify)",
            "via OpenAI-compatible/self-host (documented knowledge, verify)",
            IntegrationStatus::Researching,
            &[
                "https://docs.cursor.com/",
                "https://docs.cursor.com/agent/hooks",
            ],
        ),
        ecosystem_record(
            "cline",
            "Cline Bot (open source)",
            &[
                IntegrationMethod::IdeIntegration,
                IntegrationMethod::LifecycleHooks,
            ],
            all_desktop,
            CapabilityState::Unknown,
            "very high (OpenRouter/Anthropic/OpenAI/Bedrock/Gemini/Ollama/LM Studio; documented knowledge, verify)",
            "yes (Ollama/LM Studio; documented knowledge, verify)",
            IntegrationStatus::Researching,
            &["https://docs.cline.bot/features/hooks", "https://docs.cline.bot/"],
        ),
        ecosystem_record(
            "windsurf",
            "Cognition (Windsurf)",
            &[
                IntegrationMethod::IdeIntegration,
                IntegrationMethod::LifecycleHooks,
            ],
            all_desktop,
            CapabilityState::Unknown,
            "medium (own models + frontier + BYOK; documented knowledge, verify)",
            "limited/unverified (documented knowledge)",
            IntegrationStatus::Researching,
            &[
                "https://docs.windsurf.com/windsurf/cascade/hooks",
                "https://docs.windsurf.com/",
            ],
        ),
        ecosystem_record(
            "jetbrains-ai",
            "JetBrains",
            &[IntegrationMethod::IdeIntegration],
            all_desktop,
            CapabilityState::Unknown,
            "medium-high (JetBrains AI/OpenAI-compatible/Bedrock/Vertex; documented knowledge, verify)",
            "local via Ollama/LM Studio (documented knowledge, verify)",
            IntegrationStatus::Researching,
            &["https://www.jetbrains.com/help/ai-assistant/"],
        ),
        ecosystem_record(
            "goose",
            "Block (open source)",
            &[
                IntegrationMethod::NativeExtension,
                IntegrationMethod::LifecycleHooks,
                IntegrationMethod::StructuredSessionLog,
            ],
            all_desktop,
            CapabilityState::Unknown,
            "very high (85+ providers; README verified)",
            "yes (in-process local models; README verified)",
            IntegrationStatus::Researching,
            &["https://github.com/block/goose", "https://goose-docs.ai/"],
        ),
        ecosystem_record(
            "amp",
            "Sourcegraph",
            &[
                IntegrationMethod::IdeIntegration,
                IntegrationMethod::NativeExtension,
                IntegrationMethod::StructuredSessionLog,
            ],
            all_desktop,
            CapabilityState::Unknown,
            "high (many providers; documented knowledge, verify)",
            "unknown",
            IntegrationStatus::Researching,
            &["https://ampcode.com/manual"],
        ),
        ecosystem_record(
            "devin",
            "Cognition",
            &[IntegrationMethod::CloudApi],
            &["cloud (web/API; any client OS)"],
            CapabilityState::Unknown,
            "cloud-managed (models not exposed; API overview verified)",
            "no (cloud-only)",
            IntegrationStatus::Researching,
            &["https://docs.devin.ai/api-reference/overview"],
        ),
        // ---- Tier 3 (9) --------------------------------------------------
        ecosystem_record(
            "qwen-code",
            "Alibaba (open source)",
            &[
                IntegrationMethod::LifecycleHooks,
                IntegrationMethod::StructuredSessionLog,
            ],
            all_desktop,
            CapabilityState::Unknown,
            "high (OpenAI/Anthropic/Gemini/Qwen; README verified)",
            "yes (Ollama/vLLM; README verified)",
            IntegrationStatus::Researching,
            &[
                "https://github.com/QwenLM/qwen-code/blob/main/docs/users/features/hooks.md",
                "https://github.com/QwenLM/qwen-code/blob/main/docs/design/2026-07-19-telemetry-protocol-split.md",
                "https://github.com/QwenLM/qwen-code",
            ],
        ),
        ecosystem_record(
            "kilo-code",
            "Kilo Org (open source)",
            &[
                IntegrationMethod::NativeExtension,
                IntegrationMethod::StructuredSessionLog,
                IntegrationMethod::IdeIntegration,
            ],
            all_desktop,
            CapabilityState::Unknown,
            "high (inherits OpenCode; documented knowledge, verify)",
            "yes (inherits OpenCode; documented knowledge, verify)",
            IntegrationStatus::Researching,
            &["https://github.com/Kilo-Org/kilocode", "https://kilocode.ai/docs"],
        ),
        ecosystem_record(
            "roo-code",
            "Roo Code community (open source)",
            // Upstream extension shut down (README verified 2026-12-20); only
            // historical task-history import research remains.
            &[IntegrationMethod::StructuredSessionLog],
            &["unverified"],
            CapabilityState::NotSupported,
            "not applicable (upstream EOL)",
            "not applicable (upstream EOL)",
            IntegrationStatus::Deprecated,
            &["https://github.com/RooCodeInc/Roo-Code", "https://docs.roocode.com/"],
        ),
        ecosystem_record(
            "openhands",
            "All Hands AI (open source)",
            &[
                IntegrationMethod::CloudApi,
                IntegrationMethod::StructuredSessionLog,
                IntegrationMethod::ProtocolInstrumentation,
            ],
            &["Linux", "Docker", "macOS"],
            CapabilityState::Unknown,
            "high (LiteLLM-style providers; docs nav verified)",
            "yes (documented knowledge, verify)",
            IntegrationStatus::Researching,
            &["https://docs.all-hands.dev/usage/architecture/backend"],
        ),
        ecosystem_record(
            "mistral-vibe",
            "Mistral AI",
            &[
                IntegrationMethod::StructuredSessionLog,
                IntegrationMethod::ProtocolInstrumentation,
            ],
            &["macOS", "Linux"],
            CapabilityState::Unknown,
            "Mistral-model-first (documented knowledge, verify)",
            "unknown (verify)",
            IntegrationStatus::Researching,
            &[
                "https://github.com/mistralai/mistral-vibe",
                "https://docs.mistral.ai/mistral-vibe/overview",
            ],
        ),
        ecosystem_record(
            "continue",
            "Continue (open source)",
            &[
                IntegrationMethod::IdeIntegration,
                IntegrationMethod::StructuredSessionLog,
            ],
            all_desktop,
            CapabilityState::Unknown,
            "very high (hub/assistant config; documented knowledge, verify)",
            "yes (Ollama; documented knowledge, verify)",
            IntegrationStatus::Researching,
            &["https://docs.continue.dev/telemetry", "https://docs.continue.dev/"],
        ),
        ecosystem_record(
            "zed-ai",
            "Zed Industries",
            &[
                IntegrationMethod::IdeIntegration,
                IntegrationMethod::NativeExtension,
            ],
            all_desktop,
            CapabilityState::Unknown,
            "high (external agents via ACP; documented knowledge, verify)",
            "yes (Ollama/llama.cpp; documented knowledge, verify)",
            IntegrationStatus::Researching,
            &["https://zed.dev/docs/ai/agent-panel"],
        ),
        ecosystem_record(
            "amazon-kiro",
            "Amazon Web Services (AWS)",
            &[
                IntegrationMethod::LifecycleHooks,
                IntegrationMethod::IdeIntegration,
            ],
            all_desktop,
            CapabilityState::Unknown,
            "Bedrock-centric (documented knowledge, verify)",
            "unknown (documented knowledge, verify)",
            IntegrationStatus::Researching,
            &["https://kiro.dev/docs/hooks/", "https://kiro.dev/docs/"],
        ),
        ecosystem_record(
            "trae",
            "ByteDance",
            &[IntegrationMethod::IdeIntegration],
            all_desktop,
            CapabilityState::Unknown,
            "medium (documented knowledge, verify)",
            "unknown (docs content unverified)",
            IntegrationStatus::Researching,
            &["https://docs.trae.ai/ide/telemetry", "https://docs.trae.ai/"],
        ),
    ]
}

/// Honest capability declaration for a planned ecosystem agent (case-insensitive
/// id lookup, trimmed). All 13 required capabilities are explicitly `Unknown`
/// and fine-grained flags are off until an adapter is verified. Returns `None`
/// for implemented adapters and unknown ids.
pub fn ecosystem_capabilities(agent_id: &str) -> Option<AdapterCapabilities> {
    let wanted = agent_id.trim().to_ascii_lowercase();
    ecosystem_compatibility_records()
        .iter()
        .any(|record| record.agent_id == wanted)
        .then(placeholder_capabilities)
}

/// Merge the 8 implemented adapters' compatibility rows with the 16 planned
/// Tier 2 / Tier 3 ecosystem rows, sorted by `agent_id` and deduped by
/// `agent_id` (adapter-declared rows take precedence). Returns 24 records.
pub fn all_compatibility_records() -> Vec<CompatibilityRecord> {
    let mut records: Vec<CompatibilityRecord> = all_importers()
        .iter()
        .map(|adapter| adapter.compatibility())
        .collect();
    records.extend(ecosystem_compatibility_records());
    records.sort_by(|a, b| a.agent_id.cmp(&b.agent_id));
    records.dedup_by(|a, b| a.agent_id == b.agent_id);
    records
}

// ---------------------------------------------------------------------------
// Registry: all agent usage adapters
// ---------------------------------------------------------------------------

/// All registered agent usage adapters in canonical order.
///
/// Each entry is a boxed [`AgentUsageAdapter`] implementation backed by its
/// module's `*UsageAdapter` struct. Adding an adapter = one module file + one
/// entry here.
pub fn all_importers() -> Vec<Box<dyn AgentUsageAdapter>> {
    vec![
        Box::new(pi::PiUsageAdapter),
        Box::new(opencode::OpencodeUsageAdapter),
        Box::new(claude::ClaudeUsageAdapter),
        Box::new(codex::CodexUsageAdapter),
        Box::new(gemini::GeminiUsageAdapter),
        Box::new(aider::AiderUsageAdapter),
        Box::new(copilot_cli::CopilotCliUsageAdapter),
        Box::new(antigravity::AntigravityUsageAdapter),
    ]
}

/// Look up one agent usage adapter by id (case-insensitive, trimmed).
pub fn importer_for(id: &str) -> Option<Box<dyn AgentUsageAdapter>> {
    let wanted = id.trim().to_ascii_lowercase();
    all_importers()
        .into_iter()
        .find(|adapter| adapter.adapter_id().to_ascii_lowercase() == wanted)
}

/// Stable list of registered adapter ids in canonical order.
pub fn adapter_ids() -> Vec<&'static str> {
    vec![
        pi::ADAPTER_ID,
        opencode::ADAPTER_ID,
        claude::ADAPTER_ID,
        codex::ADAPTER_ID,
        gemini::ADAPTER_ID,
        aider::ADAPTER_ID,
        copilot_cli::ADAPTER_ID,
        antigravity::ADAPTER_ID,
    ]
}

/// Helper used by stub modules: a declared capability blob with all 13
/// required capabilities explicitly `Unknown` plus fine-grained flags off.
pub fn placeholder_capabilities() -> AdapterCapabilities {
    AdapterCapabilities::default().completed()
}

/// Helper used by stub modules: empty successful import batch.
pub fn empty_import_batch() -> ImportBatch {
    ImportBatch::default()
}

/// Helper used by stub modules: `NoData` detection with the given reason.
pub fn no_data_detection(adapter_id: &str, reason: &str) -> AdapterDetection {
    AdapterDetection::no_data(adapter_id, reason)
}

/// Helper used by stub modules: pure `parse_session_log` body.
pub fn stub_parse_session_log(
    input: &umr_usage::adapter::SessionLogInput,
) -> Result<ParsedEvents, UsageError> {
    let outcome = ParseOutcome::default();
    let _ = input;
    Ok(outcome.into_parsed_events())
}

/// Helper used by stub modules: `AgentUsageAdapter::import` body.
pub fn stub_import(_ctx: &umr_usage::adapter::ImportContext) -> Result<ImportBatch, UsageError> {
    Ok(empty_import_batch())
}

/// Recursively collect `.jsonl` files under `dir` in deterministic sorted order.
/// Shared by filesystem wrappers (`import_from_path`) of JSONL-based adapters.
pub fn collect_jsonl_files(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    collect_files_recursive(dir, &mut files)?;
    files.sort();
    Ok(files)
}

fn collect_files_recursive(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_files_recursive(&path, out)?;
        } else if path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("jsonl"))
            .unwrap_or(false)
        {
            out.push(path);
        }
    }
    Ok(())
}

/// `true` when `s` looks like a bare session id (UUID/hex id), used to
/// recognise Pi's `<sessions>/<cwd>/<parent-session-id>/<child>.jsonl` folder
/// layout without guessing from arbitrary directory names.
pub fn looks_like_session_id(s: &str) -> bool {
    if s.len() < 8 || s.starts_with("--") {
        return false;
    }
    s.chars().all(|c| c.is_ascii_hexdigit() || c == '-') && s.chars().any(|c| c.is_ascii_hexdigit())
}

#[cfg(test)]
pub(crate) mod test_support {
    //! Fixture paths and temp-home helpers shared by adapter unit tests.

    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    /// Absolute path to a fixture under `crates/umr-adapters/tests/fixtures/usage`.
    pub fn fixture_path(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("usage")
            .join(name)
    }

    /// Read a fixture as UTF-8 text.
    pub fn fixture_text(name: &str) -> String {
        std::fs::read_to_string(fixture_path(name))
            .unwrap_or_else(|err| panic!("failed to read usage fixture {name}: {err}"))
    }

    /// Temporary home directory removed on drop (unique per process/counter).
    pub struct TempHome {
        path: PathBuf,
    }

    impl TempHome {
        pub fn new(tag: &str) -> Self {
            let n = COUNTER.fetch_add(1, Ordering::SeqCst);
            let path =
                std::env::temp_dir().join(format!("umr-usage-{tag}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("create temp home");
            Self { path }
        }

        pub fn path(&self) -> &Path {
            &self.path
        }

        /// Create a file under the temp home (parents created) and return its path.
        pub fn create_file(&self, relative: &str, content: &str) -> PathBuf {
            let path = self.path.join(relative);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("create fixture parent dir");
            }
            std::fs::write(&path, content).expect("write fixture file");
            path
        }
    }

    impl Drop for TempHome {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sha256_matches_known_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn stable_json_sha256_sorts_keys_and_matches_expected() {
        let a = json!({"b": 1, "a": "x"});
        let b = json!({"a": "x", "b": 1});
        assert_eq!(stable_json_sha256_hex(&a), stable_json_sha256_hex(&b));
        assert_eq!(
            stable_json_sha256_hex(&json!({"a": 1})),
            sha256_hex(br#"{"a":1}"#)
        );
    }

    #[test]
    fn json_helpers_never_fabricate_zero() {
        let obj = json!({"n": 0, "neg": -1, "frac": 1.5, "s": " ", "t": "x", "b": true});
        assert_eq!(json_u64(obj.get("n")), Some(0));
        assert_eq!(json_u64(obj.get("neg")), None);
        assert_eq!(json_u64(obj.get("frac")), None);
        assert_eq!(json_u64(obj.get("missing")), None);
        assert_eq!(json_u64_alias(&obj, ["missing", "n"]), Some(0));
        assert_eq!(non_empty_string(obj.get("s")), None);
        assert_eq!(non_empty_string(obj.get("t")).as_deref(), Some("x"));
        assert_eq!(json_bool(obj.get("b")), Some(true));
        assert_eq!(json_bool(obj.get("t")), None);
        assert_eq!(json_f64(Some(&json!(-0.5))), None);
    }

    #[test]
    fn timestamp_helpers_preserve_valid_strings_and_convert_ms() {
        assert_eq!(
            normalize_timestamp(&json!("2026-12-20T09:02:30.000Z")).as_deref(),
            Some("2026-12-20T09:02:30.000Z")
        );
        let secs = umr_usage::event::parse_rfc3339_utc_epoch_secs("2026-12-20T09:02:30Z").unwrap();
        assert_eq!(
            normalize_timestamp(&json!(secs * 1000)).as_deref(),
            Some("2026-12-20T09:02:30.000Z")
        );
        assert!(normalize_timestamp(&json!("2026-12-20 09:02:30")).is_none());
        assert!(normalize_timestamp(&json!("not-a-time")).is_none());
        assert!(epoch_ms_to_rfc3339(-1).is_none());
    }

    #[test]
    fn structural_sanitizer_drops_prompts_and_empty_blobs() {
        let clean = sanitize_structural(json!({
            "type": "message",
            "content": "CANARY",
            "total_tokens": 5
        }))
        .unwrap();
        assert_eq!(clean["type"], "message");
        assert_eq!(clean["total_tokens"], 5);
        assert!(!clean.to_string().contains("CANARY"));
        assert!(sanitize_structural(json!({"content": "CANARY"})).is_none());
        assert!(structural_object(vec![("content", Some(json!("CANARY")))]).is_none());
    }

    #[test]
    fn entry_idempotency_key_is_deterministic_and_bounded() {
        assert_eq!(
            entry_idempotency_key("pi", Some("s1"), Some("e1")),
            "pi:s1:e1"
        );
        assert_eq!(
            entry_idempotency_key("pi", None, None),
            "pi:unknown-session:unknown-entry"
        );
        assert!(entry_idempotency_key("pi", Some(&"s".repeat(600)), Some("e")).len() <= 512);
    }

    #[test]
    fn session_id_folder_heuristic() {
        assert!(looks_like_session_id(
            "11111111-1111-4111-8111-111111111111"
        ));
        assert!(looks_like_session_id("abcdef0123456789"));
        assert!(!looks_like_session_id("--home-dev-demo-project--"));
        assert!(!looks_like_session_id("short"));
        assert!(!looks_like_session_id("not a session"));
    }

    #[test]
    fn parse_outcome_health_counts_events_and_malformed() {
        let outcome = ParseOutcome::new(
            vec![],
            3,
            2,
            vec![ParseDiagnostic {
                line: Some(7),
                message: "bad json".into(),
            }],
        );
        let health = outcome.health("pi", PI_SCHEMA_VERSION, "2026-12-20T10:00:00Z");
        assert_eq!(health.adapter_id, "pi");
        assert_eq!(health.schema_version, PI_SCHEMA_VERSION);
        assert_eq!(health.error_count, 2);
        assert_eq!(health.last_run.as_deref(), Some("2026-12-20T10:00:00Z"));
        assert_eq!(health.status.as_deref(), Some("degraded"));
        let ok = ParseOutcome::default().health("pi", PI_SCHEMA_VERSION, "2026-12-20T10:00:00Z");
        assert_eq!(ok.status.as_deref(), Some("ok"));
        assert!(ok.last_error.is_none());
    }

    #[test]
    fn modules_follow_the_convention() {
        use umr_usage::adapter::{DetectionStatus, ImportContext};
        let home = test_support::TempHome::new("convention");
        type Detect = fn(&Path) -> AdapterDetection;
        type Import = fn(&Path) -> Result<ImportBatch, umr_usage::UsageError>;
        type Entry = (&'static str, fn(&str) -> ParseOutcome, Detect, Import);
        let entries: [Entry; 7] = [
            (
                opencode::ADAPTER_ID,
                opencode::parse_text,
                opencode::detect_in,
                opencode::import_from_path,
            ),
            (
                claude::ADAPTER_ID,
                claude::parse_text,
                claude::detect_in,
                claude::import_from_path,
            ),
            (
                codex::ADAPTER_ID,
                codex::parse_text,
                codex::detect_in,
                codex::import_from_path,
            ),
            (
                gemini::ADAPTER_ID,
                gemini::parse_text,
                gemini::detect_in,
                gemini::import_from_path,
            ),
            (
                aider::ADAPTER_ID,
                aider::parse_text,
                aider::detect_in,
                aider::import_from_path,
            ),
            (
                copilot_cli::ADAPTER_ID,
                copilot_cli::parse_text,
                copilot_cli::detect_in,
                copilot_cli::import_from_path,
            ),
            (
                antigravity::ADAPTER_ID,
                antigravity::parse_text,
                antigravity::detect_in,
                antigravity::import_from_path,
            ),
        ];
        for (id, parse, detect, import) in entries {
            // Arbitrary JSON-ish input must parse without panicking.
            let _ = parse("{\"type\":\"session\"}");
            // An empty home yields a defined detection status (never panics).
            let detection = detect(home.path());
            assert!(
                matches!(
                    detection.status,
                    DetectionStatus::NoData | DetectionStatus::Available
                ),
                "{id}: unexpected detection status"
            );
            // Importing from an empty home must not panic.
            let _ = import(home.path());
            let adapter = importer_for(id).unwrap_or_else(|| panic!("missing adapter {id}"));
            assert_eq!(adapter.adapter_id(), id);
            assert_eq!(adapter.schema_version(), SHARED_SCHEMA_VERSION, "{id}");
            assert!(adapter.capabilities().validate().is_ok(), "{id}");
            assert!(adapter.compatibility().validate().is_ok(), "{id}");
            // Trait-level import on an empty home must not panic.
            let _ = adapter.import(&ImportContext {
                home: home.path().to_path_buf(),
                since: None,
                dry_run: true,
                limit: None,
            });
        }
    }

    #[test]
    fn registry_exposes_all_adapters_and_lookup_is_case_tolerant() {
        let ids = adapter_ids();
        assert_eq!(ids.len(), 8);
        assert_eq!(all_importers().len(), ids.len());
        for id in &ids {
            let adapter = importer_for(id).unwrap_or_else(|| panic!("missing adapter {id}"));
            assert_eq!(adapter.adapter_id(), *id);
            assert!(adapter.capabilities().validate().is_ok(), "{id}");
            assert!(adapter.compatibility().validate().is_ok(), "{id}");
        }
        assert!(importer_for("  PI ").is_some());
        assert!(importer_for("does-not-exist").is_none());
    }

    #[test]
    fn ecosystem_compatibility_records_cover_tier2_and_tier3_honestly() {
        let records = ecosystem_compatibility_records();
        assert_eq!(records.len(), 16);
        let expected = [
            "cursor",
            "cline",
            "windsurf",
            "jetbrains-ai",
            "goose",
            "amp",
            "devin",
            "qwen-code",
            "kilo-code",
            "roo-code",
            "openhands",
            "mistral-vibe",
            "continue",
            "zed-ai",
            "amazon-kiro",
            "trae",
        ];
        let ids: Vec<&str> = records.iter().map(|r| r.agent_id.as_str()).collect();
        assert_eq!(ids, expected);
        assert_eq!(ecosystem_compatibility_records(), records);

        let implemented = adapter_ids();
        let mut unique = ids.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), records.len(), "duplicate ecosystem ids");

        for record in &records {
            assert!(record.validate().is_ok(), "{}", record.agent_id);
            assert!(
                !implemented.contains(&record.agent_id.as_str()),
                "{} shadows an implemented adapter",
                record.agent_id
            );
            assert!(
                matches!(
                    record.integration_status,
                    IntegrationStatus::Planned
                        | IntegrationStatus::Researching
                        | IntegrationStatus::Deprecated
                ),
                "{} has unearned status {:?}",
                record.agent_id,
                record.integration_status
            );
            assert_ne!(record.integration_status, IntegrationStatus::Supported);
            assert_ne!(record.integration_status, IntegrationStatus::Experimental);
            assert_eq!(record.last_verified, None, "{}", record.agent_id);
            assert_eq!(record.supported_versions, vec!["unverified".to_string()]);
            assert_eq!(record.telemetry_fields.len(), 13);
            assert!(record.vendor.as_deref().is_some_and(|v| !v.is_empty()));
            assert!(!record.integration_methods.is_empty());
            assert!(!record.operating_systems.is_empty());
            assert!(!record.docs_links.is_empty());
            assert!(
                record
                    .docs_links
                    .iter()
                    .all(|link| link.starts_with("https://")),
                "{} has non-https docs link",
                record.agent_id
            );
            assert_eq!(
                record.subagent_support,
                if record.agent_id == "roo-code" {
                    Some(CapabilityState::NotSupported)
                } else {
                    Some(CapabilityState::Unknown)
                },
                "{}",
                record.agent_id
            );
        }

        for tier2 in [
            "cursor",
            "cline",
            "windsurf",
            "jetbrains-ai",
            "goose",
            "amp",
            "devin",
        ] {
            let record = records
                .iter()
                .find(|r| r.agent_id == tier2)
                .unwrap_or_else(|| panic!("missing Tier 2 row {tier2}"));
            assert_eq!(record.integration_status, IntegrationStatus::Researching);
        }
        let roo = records.iter().find(|r| r.agent_id == "roo-code").unwrap();
        assert_eq!(roo.integration_status, IntegrationStatus::Deprecated);
    }

    #[test]
    fn ecosystem_capabilities_are_honest_unknown() {
        for record in ecosystem_compatibility_records() {
            let caps = ecosystem_capabilities(&record.agent_id)
                .unwrap_or_else(|| panic!("missing capabilities for {}", record.agent_id));
            assert!(caps.validate().is_ok(), "{}", record.agent_id);
            assert_eq!(caps.required.len(), 13);
            for cap in RequiredCapability::ALL {
                assert_eq!(
                    caps.state(cap),
                    CapabilityState::Unknown,
                    "{} claimed {:?} for {}",
                    record.agent_id,
                    caps.state(cap),
                    cap.as_str()
                );
            }
            for state in [
                caps.tokens_input,
                caps.tokens_output,
                caps.tokens_reasoning,
                caps.cache_read,
                caps.cache_write,
                caps.cost_actual,
                caps.cost_estimated,
                caps.currency,
                caps.allowance_consumption,
                caps.ttft,
                caps.task_id,
            ] {
                assert_eq!(state, CapabilityState::Unknown, "{}", record.agent_id);
            }
            assert!(!caps.historical_import, "{}", record.agent_id);
            assert!(!caps.live_events, "{}", record.agent_id);
        }
        assert!(ecosystem_capabilities("  CURSOR ").is_some());
        assert!(ecosystem_capabilities("pi").is_none());
        assert!(ecosystem_capabilities("does-not-exist").is_none());
    }

    #[test]
    fn all_compatibility_records_merge_adapters_and_ecosystem_without_duplicates() {
        let records = all_compatibility_records();
        assert_eq!(
            records.len(),
            adapter_ids().len() + ecosystem_compatibility_records().len()
        );
        assert_eq!(records.len(), 24);
        let ids: Vec<String> = records.iter().map(|r| r.agent_id.clone()).collect();
        let mut sorted = ids.clone();
        sorted.sort();
        assert_eq!(ids, sorted, "combined records must be sorted by agent_id");
        sorted.dedup();
        assert_eq!(sorted.len(), records.len(), "duplicate agent ids");
        for record in &records {
            assert!(record.validate().is_ok(), "{}", record.agent_id);
        }
        for id in adapter_ids() {
            assert!(ids.iter().any(|x| x == id), "missing adapter {id}");
        }
        for record in ecosystem_compatibility_records() {
            assert!(ids.iter().any(|x| x == &record.agent_id));
        }
        // Adapter-declared rows take precedence over placeholder ecosystem rows.
        let claude = records
            .iter()
            .find(|r| r.agent_id == "claude-code")
            .expect("claude row");
        assert!(claude.last_verified.is_some());
    }
}
