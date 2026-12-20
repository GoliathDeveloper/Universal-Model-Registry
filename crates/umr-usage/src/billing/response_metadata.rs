//! Provider response-metadata cost classification (USAGE-2.4).
//!
//! Pure, synchronous classification of decoded provider usage / raw metadata:
//! OpenRouter-style `usage.cost` (actual PAYG), Pi `cost.totalFromProvider`
//! (actual vs estimate), `total_cost_usd` variants, and assumed
//! `usage.opencode.{billing_source,list_cost,estimated,allowance,tokens}`
//! (subscription allowance / free / BYOK). Accepted inputs are:
//!
//! * a full provider response object (`{ "usage": { ... } }`), or
//! * a `usage` object (`{ "cost": ..., "opencode": ... }`), or
//! * the gateway canonical `Usage.extra` map (`{ "cost": ..., "opencode": ... }`).
//!
//! Rules:
//!
//! * OpenRouter numeric `usage.cost` (including explicit `0`) →
//!   `pay_as_you_go` + `provider_reported_actual`, high confidence.
//! * `usage.opencode.*` → `subscription_allowance` (or `free_tier`/`byok` per
//!   `billing_source`), `actual_cost_nanos = null`, `list_cost` →
//!   `estimated_cost_nanos`, allowance/tokens recorded in
//!   `allowance_consumption`; an allowance-covered request is never actual
//!   spend. The `estimated` flag is reflected in provenance/confidence.
//! * unknown metadata → null costs + `Unknown` provenance (never fabricated);
//!   zero cost does not imply zero economic value.
//! * raw metadata attached to an event is sanitised through the structural
//!   allow-list before storage.

use crate::cost::{major_units_to_nanos, CostClassification};
use crate::event::{
    is_valid_currency, sanitize_metadata_value, BillingSource, CostConfidence, CostProvenance,
    UsageEvent,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Token counts extracted from provider response metadata (all nullable).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ResponseMetadataTokens {
    #[serde(default)]
    pub input: Option<u64>,
    #[serde(default)]
    pub output: Option<u64>,
    #[serde(default)]
    pub reasoning: Option<u64>,
    #[serde(default)]
    pub cache_read: Option<u64>,
    #[serde(default)]
    pub cache_write: Option<u64>,
}

fn select_usage(metadata: &Value) -> &Value {
    match metadata.get("usage") {
        Some(usage) if usage.is_object() => usage,
        _ => metadata,
    }
}

fn select_opencode<'a>(metadata: &'a Value, usage: &'a Value) -> Option<&'a Value> {
    usage
        .get("opencode")
        .filter(|value| value.is_object())
        .or_else(|| metadata.get("opencode").filter(|value| value.is_object()))
}

fn normalize_currency(raw: &str) -> Option<String> {
    let upper = raw.trim().to_ascii_uppercase();
    if upper.is_empty() || !is_valid_currency(&upper) {
        None
    } else {
        Some(upper)
    }
}

fn resolve_currency(
    metadata: &Value,
    usage: &Value,
    opencode: Option<&Value>,
    currency_hint: Option<&str>,
) -> Option<String> {
    currency_hint
        .and_then(normalize_currency)
        .or_else(|| {
            metadata
                .get("currency")
                .and_then(Value::as_str)
                .and_then(normalize_currency)
        })
        .or_else(|| {
            usage
                .get("currency")
                .and_then(Value::as_str)
                .and_then(normalize_currency)
        })
        .or_else(|| {
            opencode
                .and_then(|op| op.get("currency"))
                .and_then(Value::as_str)
                .and_then(normalize_currency)
        })
}

fn billing_hint(
    metadata: &Value,
    usage: &Value,
    opencode: Option<&Value>,
) -> Option<BillingSource> {
    opencode
        .and_then(|op| op.get("billing_source"))
        .or_else(|| usage.get("billing_source"))
        .or_else(|| metadata.get("billing_source"))
        .and_then(Value::as_str)
        .and_then(BillingSource::parse_str)
}

fn value_as_u64(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(number) => number
            .as_u64()
            .or_else(|| number.as_i64().and_then(|v| u64::try_from(v).ok())),
        Value::String(text) => text.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn nested_token(tokens: &Value, keys: &[&str]) -> Option<u64> {
    for key in keys {
        if let Some(value) = value_as_u64(tokens.get(key)) {
            return Some(value);
        }
    }
    None
}

fn opencode_cache_token(opencode: &Value, which: &str) -> Option<u64> {
    let tokens = opencode.get("tokens")?;
    let flat = format!("cache_{which}");
    if let Some(value) = value_as_u64(tokens.get(&flat)) {
        return Some(value);
    }
    tokens
        .get("cache")
        .and_then(|cache| cache.get(which))
        .and_then(|value| value_as_u64(Some(value)))
}

/// Extract canonical token counts from provider response metadata.
/// Only known numeric fields are read; content/message fields are never
/// inspected. Missing values stay `None` (never fabricated as zero).
pub fn extract_response_tokens(metadata: &Value) -> ResponseMetadataTokens {
    let usage = select_usage(metadata);
    let opencode = select_opencode(metadata, usage);
    let op_tokens = opencode.and_then(|op| op.get("tokens"));

    let input = value_as_u64(usage.get("prompt_tokens"))
        .or_else(|| value_as_u64(usage.get("input_tokens")))
        .or_else(|| op_tokens.and_then(|t| nested_token(t, &["input", "prompt_tokens"])));
    let output = value_as_u64(usage.get("completion_tokens"))
        .or_else(|| value_as_u64(usage.get("output_tokens")))
        .or_else(|| op_tokens.and_then(|t| nested_token(t, &["output", "completion_tokens"])));
    let reasoning = value_as_u64(usage.get("reasoning_tokens"))
        .or_else(|| value_as_u64(usage.get("reasoning_output_tokens")))
        .or_else(|| op_tokens.and_then(|t| nested_token(t, &["reasoning"])));
    let cache_read = value_as_u64(usage.get("cache_read_tokens"))
        .or_else(|| value_as_u64(usage.get("cache_read_input_tokens")))
        .or_else(|| value_as_u64(usage.get("cached_input_tokens")))
        .or_else(|| opencode.and_then(|op| opencode_cache_token(op, "read")));
    let cache_write = value_as_u64(usage.get("cache_write_tokens"))
        .or_else(|| value_as_u64(usage.get("cache_creation_input_tokens")))
        .or_else(|| opencode.and_then(|op| opencode_cache_token(op, "write")));
    ResponseMetadataTokens {
        input,
        output,
        reasoning,
        cache_read,
        cache_write,
    }
}

/// Normalise `usage.opencode.tokens` into allow-list-safe flat keys
/// (`input`, `output`, `reasoning`, `cache_read`, `cache_write`) accepting
/// both nested `cache.{read,write}` and flat `cache_read`/`cache_write`.
fn normalize_opencode_tokens(tokens: &Value) -> Option<Value> {
    let mut out = Map::new();
    let mut insert = |key: &str, value: Option<u64>| {
        if let Some(value) = value {
            out.insert(key.to_string(), Value::Number(value.into()));
        }
    };
    insert("input", nested_token(tokens, &["input", "prompt_tokens"]));
    insert(
        "output",
        nested_token(tokens, &["output", "completion_tokens"]),
    );
    insert("reasoning", nested_token(tokens, &["reasoning"]));
    insert(
        "cache_read",
        nested_token(tokens, &["cache_read"]).or_else(|| {
            tokens
                .get("cache")
                .and_then(|cache| cache.get("read"))
                .and_then(|value| value_as_u64(Some(value)))
        }),
    );
    insert(
        "cache_write",
        nested_token(tokens, &["cache_write"]).or_else(|| {
            tokens
                .get("cache")
                .and_then(|cache| cache.get("write"))
                .and_then(|value| value_as_u64(Some(value)))
        }),
    );
    if out.is_empty() {
        None
    } else {
        Some(Value::Object(out))
    }
}

fn extract_allowance_consumption(opencode: &Value) -> Option<Value> {
    let mut out = Map::new();
    if let Some(allowance) = opencode.get("allowance") {
        let clean = sanitize_metadata_value(allowance);
        if !clean.is_null() {
            out.insert("allowance".to_string(), clean);
        }
    }
    if let Some(tokens) = opencode.get("tokens") {
        let normalized =
            normalize_opencode_tokens(tokens).unwrap_or_else(|| sanitize_metadata_value(tokens));
        if !normalized.is_null() {
            out.insert("tokens".to_string(), normalized);
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(Value::Object(out))
    }
}

fn cost_value<'a>(usage: &'a Value, metadata: &'a Value) -> Option<&'a Value> {
    let candidate = usage
        .get("cost")
        .filter(|value| !value.is_null())
        .or_else(|| usage.get("total_cost_usd").filter(|value| !value.is_null()))
        .or_else(|| usage.get("total_cost").filter(|value| !value.is_null()))
        .or_else(|| usage.get("cost_total").filter(|value| !value.is_null()))
        .or_else(|| metadata.get("cost").filter(|value| !value.is_null()))
        .or_else(|| {
            metadata
                .get("total_cost_usd")
                .filter(|value| !value.is_null())
        });
    candidate
}

fn parse_cost_value(cost: &Value) -> (Option<i64>, bool) {
    match cost {
        Value::Number(number) => {
            let nanos = number.as_f64().and_then(major_units_to_nanos);
            (nanos, true)
        }
        Value::Object(obj) => {
            let total = obj.get("total").and_then(Value::as_f64);
            let from_provider = obj
                .get("totalFromProvider")
                .or_else(|| obj.get("total_from_provider"))
                .and_then(Value::as_bool);
            (
                total.and_then(major_units_to_nanos),
                from_provider.unwrap_or(true),
            )
        }
        _ => (None, false),
    }
}

/// Classify decoded provider response metadata into cost/billing fields.
///
/// `currency_hint` is supplied only when the provider/plan currency is known
/// out-of-band (e.g. OpenRouter USD); it is never assumed here.
pub fn classify_response_metadata(
    metadata: &Value,
    currency_hint: Option<&str>,
) -> CostClassification {
    let usage = select_usage(metadata);
    let opencode = select_opencode(metadata, usage);
    let currency = resolve_currency(metadata, usage, opencode, currency_hint);
    let hint = billing_hint(metadata, usage, opencode);

    if let Some(op) = opencode {
        let source = hint
            .filter(|source| *source != BillingSource::Unknown)
            .unwrap_or(BillingSource::SubscriptionAllowance);
        let mut out = CostClassification {
            billing_source: source,
            currency,
            ..CostClassification::default()
        };
        let list_cost = op
            .get("list_cost")
            .and_then(Value::as_f64)
            .and_then(major_units_to_nanos);
        let estimated_flag = op.get("estimated").and_then(Value::as_bool);
        out.allowance_consumption = extract_allowance_consumption(op);

        match source {
            BillingSource::SubscriptionAllowance => {
                // Never actual spend: allowance-covered requests record the
                // provider list cost as an estimate only.
                out.actual_cost_nanos = None;
                if let Some(nanos) = list_cost {
                    out.estimated_cost_nanos = Some(nanos);
                    match estimated_flag {
                        Some(false) => {
                            out.cost_provenance = CostProvenance::SubscriptionAllowance;
                            out.cost_confidence = CostConfidence::High;
                        }
                        Some(true) | None => {
                            out.cost_provenance = CostProvenance::CatalogEstimate;
                            out.cost_confidence = CostConfidence::Medium;
                        }
                    }
                } else {
                    out.cost_provenance = CostProvenance::SubscriptionAllowance;
                    out.cost_confidence = CostConfidence::Medium;
                }
            }
            BillingSource::FreeTier => {
                // Free tier never fabricates actual spend; list value is
                // optional and recorded as an estimate only.
                out.actual_cost_nanos = None;
                out.estimated_cost_nanos = list_cost;
                out.cost_provenance = CostProvenance::FreeTier;
                out.cost_confidence = CostConfidence::Medium;
            }
            BillingSource::Byok => {
                out.actual_cost_nanos = None;
                out.estimated_cost_nanos = list_cost;
                if list_cost.is_some() {
                    out.cost_provenance = CostProvenance::CatalogEstimate;
                    out.cost_confidence = CostConfidence::Medium;
                } else {
                    out.cost_provenance = CostProvenance::Manual;
                    out.cost_confidence = CostConfidence::Low;
                }
            }
            BillingSource::PayAsYouGo
            | BillingSource::SubscriptionFixed
            | BillingSource::Unknown => {
                out.actual_cost_nanos = None;
                out.estimated_cost_nanos = list_cost;
                if list_cost.is_some() {
                    out.cost_provenance = CostProvenance::CatalogEstimate;
                    out.cost_confidence = CostConfidence::Medium;
                } else {
                    out.cost_provenance = CostProvenance::Unknown;
                    out.cost_confidence = CostConfidence::Unknown;
                }
            }
        }
        return out;
    }

    match hint {
        Some(BillingSource::FreeTier) => {
            return CostClassification {
                billing_source: BillingSource::FreeTier,
                actual_cost_nanos: None,
                estimated_cost_nanos: None,
                currency,
                cost_provenance: CostProvenance::FreeTier,
                cost_confidence: CostConfidence::Medium,
                allowance_consumption: None,
            };
        }
        Some(BillingSource::SubscriptionAllowance) => {
            let parsed = cost_value(usage, metadata)
                .map(parse_cost_value)
                .unwrap_or((None, false));
            return CostClassification {
                billing_source: BillingSource::SubscriptionAllowance,
                actual_cost_nanos: None,
                estimated_cost_nanos: parsed.0,
                currency,
                cost_provenance: CostProvenance::SubscriptionAllowance,
                cost_confidence: CostConfidence::Medium,
                allowance_consumption: None,
            };
        }
        Some(BillingSource::Byok) => {
            let parsed = cost_value(usage, metadata)
                .map(parse_cost_value)
                .unwrap_or((None, false));
            if let Some(nanos) = parsed.0 {
                if parsed.1 {
                    return CostClassification {
                        billing_source: BillingSource::Byok,
                        actual_cost_nanos: Some(nanos),
                        estimated_cost_nanos: None,
                        currency,
                        cost_provenance: CostProvenance::ProviderReportedActual,
                        cost_confidence: CostConfidence::High,
                        allowance_consumption: None,
                    };
                }
                return CostClassification {
                    billing_source: BillingSource::Byok,
                    actual_cost_nanos: None,
                    estimated_cost_nanos: Some(nanos),
                    currency,
                    cost_provenance: CostProvenance::CatalogEstimate,
                    cost_confidence: CostConfidence::Medium,
                    allowance_consumption: None,
                };
            }
            return CostClassification {
                billing_source: BillingSource::Byok,
                actual_cost_nanos: None,
                estimated_cost_nanos: None,
                currency,
                cost_provenance: CostProvenance::Manual,
                cost_confidence: CostConfidence::Low,
                allowance_consumption: None,
            };
        }
        _ => {}
    }

    if let Some(cost) = cost_value(usage, metadata) {
        let (nanos, provider_reported) = parse_cost_value(cost);
        let mut out = CostClassification {
            currency,
            ..CostClassification::default()
        };
        match nanos {
            Some(nanos) if provider_reported => {
                out.billing_source = match hint {
                    Some(source) if source != BillingSource::Unknown => source,
                    _ => BillingSource::PayAsYouGo,
                };
                out.actual_cost_nanos = Some(nanos);
                out.cost_provenance = CostProvenance::ProviderReportedActual;
                out.cost_confidence = CostConfidence::High;
            }
            Some(nanos) => {
                out.billing_source = match hint {
                    Some(source) if source != BillingSource::Unknown => source,
                    _ => BillingSource::PayAsYouGo,
                };
                out.estimated_cost_nanos = Some(nanos);
                out.cost_provenance = CostProvenance::CatalogEstimate;
                out.cost_confidence = CostConfidence::Medium;
            }
            None => {
                out.billing_source = hint.unwrap_or(BillingSource::Unknown);
            }
        }
        return out;
    }

    let billing_source = hint.unwrap_or(BillingSource::Unknown);
    let (provenance, confidence) = match billing_source {
        BillingSource::PayAsYouGo => (CostProvenance::Unknown, CostConfidence::Unknown),
        BillingSource::Byok => (CostProvenance::Manual, CostConfidence::Low),
        BillingSource::FreeTier => (CostProvenance::FreeTier, CostConfidence::Medium),
        BillingSource::SubscriptionAllowance => (
            CostProvenance::SubscriptionAllowance,
            CostConfidence::Medium,
        ),
        BillingSource::SubscriptionFixed | BillingSource::Unknown => {
            (CostProvenance::Unknown, CostConfidence::Unknown)
        }
    };
    CostClassification {
        billing_source,
        currency,
        cost_provenance: provenance,
        cost_confidence: confidence,
        ..CostClassification::default()
    }
}

/// Apply response-metadata classification and token extraction onto a
/// [`UsageEvent`]. Existing non-null token counts are never overwritten;
/// allowance/free-tier events never carry fabricated actual spend.
pub fn apply_response_metadata(
    event: &mut UsageEvent,
    metadata: &Value,
    currency_hint: Option<&str>,
) -> CostClassification {
    let class = classify_response_metadata(metadata, currency_hint);
    let tokens = extract_response_tokens(metadata);

    if event.input_tokens.is_none() {
        event.input_tokens = tokens.input;
    }
    if event.output_tokens.is_none() {
        event.output_tokens = tokens.output;
    }
    if event.reasoning_tokens.is_none() {
        event.reasoning_tokens = tokens.reasoning;
    }
    if event.cache_read_tokens.is_none() {
        event.cache_read_tokens = tokens.cache_read;
    }
    if event.cache_write_tokens.is_none() {
        event.cache_write_tokens = tokens.cache_write;
    }

    let clean = sanitize_metadata_value(metadata);
    if !clean.is_null() && event.usage_metadata_json.is_none() {
        event.usage_metadata_json = Some(clean);
    }

    if event.billing_source == BillingSource::Unknown {
        event.billing_source = class.billing_source;
    }
    if event.currency.is_none() {
        event.currency = class.currency.clone();
    }

    // Anti-double-count invariant: allowance-covered requests never carry
    // actual spend, regardless of any earlier hint on the event.
    if event.billing_source == BillingSource::SubscriptionAllowance {
        event.actual_cost_nanos = None;
    } else if class.billing_source != BillingSource::SubscriptionAllowance
        && class.billing_source != BillingSource::FreeTier
    {
        if let Some(actual) = class.actual_cost_nanos {
            if event.actual_cost_nanos.is_none()
                || class.cost_provenance.rank() >= event.cost_provenance.rank()
            {
                event.actual_cost_nanos = Some(actual);
            }
        }
    }

    if event.estimated_cost_nanos.is_none() {
        event.estimated_cost_nanos = class.estimated_cost_nanos;
    }
    if class.cost_provenance != CostProvenance::Unknown
        && class.cost_provenance.rank() >= event.cost_provenance.rank()
    {
        event.cost_provenance = class.cost_provenance;
        if class.cost_confidence != CostConfidence::Unknown {
            event.cost_confidence = class.cost_confidence;
        }
    }
    if event.allowance_consumption.is_none() {
        event.allowance_consumption = class.allowance_consumption.clone();
    }
    class
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cost::summarize_events;
    use crate::event::UsageEvent;
    use crate::money::CurrencyTotals;

    const GO_RESPONSE_FIXTURE: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../umr-adapters/tests/fixtures/usage/opencode_go_response_metadata_assumed.json"
    ));
    const OPENROUTER_FIXTURE: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../umr-adapters/tests/fixtures/usage/openrouter_usage_cost.json"
    ));

    #[test]
    fn t_go_05_assumed_opencode_metadata_is_allowance_not_actual() {
        let response: Value = serde_json::from_str(GO_RESPONSE_FIXTURE).unwrap();
        let usage = response.get("usage").unwrap().clone();
        let class = classify_response_metadata(&usage, Some("USD"));
        assert_eq!(class.billing_source, BillingSource::SubscriptionAllowance);
        assert!(class.actual_cost_nanos.is_none());
        assert_eq!(class.estimated_cost_nanos, Some(386_400));
        assert_eq!(class.currency.as_deref(), Some("USD"));
        assert_eq!(class.cost_provenance, CostProvenance::CatalogEstimate);
        assert_eq!(class.cost_confidence, CostConfidence::Medium);
        let allowance = class.allowance_consumption.as_ref().expect("allowance");
        assert_eq!(allowance["allowance"]["window"], "rolling");
        assert_eq!(allowance["allowance"]["percent"], 16);
        assert_eq!(
            allowance["allowance"]["resetsAt"],
            "2026-12-20T13:47:38.000Z"
        );
        assert_eq!(allowance["tokens"]["input"], 1200);
        assert_eq!(allowance["tokens"]["output"], 340);
        assert_eq!(allowance["tokens"]["reasoning"], 120);
        assert_eq!(allowance["tokens"]["cache_read"], 800);
        assert_eq!(allowance["tokens"]["cache_write"], 0);

        // Full response also works; content is never read/stored.
        let mut event = UsageEvent {
            occurred_at: "2026-12-20T10:00:00Z".into(),
            session_id: Some("sess-1".into()),
            ..UsageEvent::default()
        };
        let full_class = apply_response_metadata(&mut event, &response, Some("USD"));
        assert_eq!(
            full_class.billing_source,
            BillingSource::SubscriptionAllowance
        );
        assert_eq!(event.billing_source, BillingSource::SubscriptionAllowance);
        assert!(event.actual_cost_nanos.is_none());
        assert_eq!(event.estimated_cost_nanos, Some(386_400));
        assert_eq!(event.input_tokens, Some(1200));
        assert_eq!(event.output_tokens, Some(340));
        assert_eq!(event.reasoning_tokens, Some(120));
        assert_eq!(event.cache_read_tokens, Some(800));
        assert_eq!(event.cache_write_tokens, Some(0));
        assert_eq!(event.currency.as_deref(), Some("USD"));
        assert!(event.allowance_consumption.is_some());
        let serialized = serde_json::to_string(&event).unwrap();
        assert!(!serialized.contains("Synthetic Go response"));
        assert!(!serialized.contains("UMR_PROMPT_CANARY"));
        assert!(event.validate().is_ok());
    }

    #[test]
    fn opencode_estimated_flag_changes_provenance_and_confidence() {
        let estimated = classify_response_metadata(
            &serde_json::json!({
                "usage": {"opencode": {
                    "billing_source": "subscription_allowance",
                    "list_cost": 0.5,
                    "estimated": true
                }}
            }),
            Some("USD"),
        );
        assert_eq!(estimated.cost_provenance, CostProvenance::CatalogEstimate);
        assert_eq!(estimated.cost_confidence, CostConfidence::Medium);
        assert!(estimated.actual_cost_nanos.is_none());
        assert_eq!(estimated.estimated_cost_nanos, Some(500_000_000));

        let provider_list = classify_response_metadata(
            &serde_json::json!({
                "usage": {"opencode": {
                    "billing_source": "subscription_allowance",
                    "list_cost": 0.5,
                    "estimated": false
                }}
            }),
            Some("USD"),
        );
        assert_eq!(
            provider_list.cost_provenance,
            CostProvenance::SubscriptionAllowance
        );
        assert_eq!(provider_list.cost_confidence, CostConfidence::High);
        assert!(provider_list.actual_cost_nanos.is_none());
        assert_eq!(provider_list.estimated_cost_nanos, Some(500_000_000));
    }

    #[test]
    fn t_cost_01_openrouter_usage_cost_is_payg_actual_high_confidence() {
        let response: Value = serde_json::from_str(OPENROUTER_FIXTURE).unwrap();
        let class = classify_response_metadata(&response, Some("USD"));
        assert_eq!(class.billing_source, BillingSource::PayAsYouGo);
        assert_eq!(class.actual_cost_nanos, Some(650_400));
        assert!(class.estimated_cost_nanos.is_none());
        assert_eq!(
            class.cost_provenance,
            CostProvenance::ProviderReportedActual
        );
        assert_eq!(class.cost_confidence, CostConfidence::High);
        assert_eq!(class.currency.as_deref(), Some("USD"));

        // Explicit zero cost is an actual reported zero (distinct from absent).
        let zero =
            classify_response_metadata(&serde_json::json!({"usage": {"cost": 0}}), Some("USD"));
        assert_eq!(zero.actual_cost_nanos, Some(0));
        assert_eq!(zero.billing_source, BillingSource::PayAsYouGo);
        assert_eq!(zero.cost_provenance, CostProvenance::ProviderReportedActual);
        assert_eq!(zero.cost_confidence, CostConfidence::High);

        // total_cost_usd variant.
        let total = classify_response_metadata(
            &serde_json::json!({"usage": {"total_cost_usd": 0.25}}),
            Some("USD"),
        );
        assert_eq!(total.actual_cost_nanos, Some(250_000_000));
        assert_eq!(total.billing_source, BillingSource::PayAsYouGo);
        assert_eq!(
            total.cost_provenance,
            CostProvenance::ProviderReportedActual
        );

        // Unknown metadata never fabricates costs or currency.
        let unknown = classify_response_metadata(&serde_json::json!({"usage": {"weird": 1}}), None);
        assert_eq!(unknown.billing_source, BillingSource::Unknown);
        assert!(unknown.actual_cost_nanos.is_none());
        assert!(unknown.estimated_cost_nanos.is_none());
        assert!(unknown.currency.is_none());
        assert_eq!(unknown.cost_provenance, CostProvenance::Unknown);
        assert_eq!(unknown.cost_confidence, CostConfidence::Unknown);
    }

    #[test]
    fn t_cost_05_free_tier_and_byok_are_distinct_without_fabricated_actual() {
        let free = classify_response_metadata(
            &serde_json::json!({"usage": {"cost": 0, "billing_source": "free_tier"}}),
            None,
        );
        assert_eq!(free.billing_source, BillingSource::FreeTier);
        assert!(free.actual_cost_nanos.is_none());
        assert!(free.estimated_cost_nanos.is_none());
        assert_eq!(free.cost_provenance, CostProvenance::FreeTier);

        let free_opencode = classify_response_metadata(
            &serde_json::json!({
                "usage": {"opencode": {"billing_source": "free_tier", "list_cost": 0.0}}
            }),
            Some("USD"),
        );
        assert_eq!(free_opencode.billing_source, BillingSource::FreeTier);
        assert!(free_opencode.actual_cost_nanos.is_none());
        assert_eq!(free_opencode.estimated_cost_nanos, Some(0));
        assert_eq!(free_opencode.cost_provenance, CostProvenance::FreeTier);

        let byok = classify_response_metadata(&serde_json::json!({"billing_source": "byok"}), None);
        assert_eq!(byok.billing_source, BillingSource::Byok);
        assert!(byok.actual_cost_nanos.is_none());
        assert!(byok.estimated_cost_nanos.is_none());
        assert_eq!(byok.cost_provenance, CostProvenance::Manual);
        assert_eq!(byok.cost_confidence, CostConfidence::Low);
        assert_ne!(free.billing_source, byok.billing_source);
    }

    #[test]
    fn anti_double_count_allowance_and_openrouter_stay_separate() {
        let go_response: Value = serde_json::from_str(GO_RESPONSE_FIXTURE).unwrap();
        let openrouter: Value = serde_json::from_str(OPENROUTER_FIXTURE).unwrap();
        let mut go_event = UsageEvent {
            occurred_at: "2026-12-20T10:00:00Z".into(),
            session_id: Some("sess-shared".into()),
            provider_id: Some("opencode-go".into()),
            ..UsageEvent::default()
        };
        apply_response_metadata(&mut go_event, &go_response, Some("USD"));
        let mut or_event = UsageEvent {
            occurred_at: "2026-12-20T10:00:00Z".into(),
            session_id: Some("sess-shared".into()),
            provider_id: Some("openrouter".into()),
            ..UsageEvent::default()
        };
        apply_response_metadata(&mut or_event, &openrouter, Some("USD"));

        // Even if a stale actual hint existed on an allowance event, apply
        // clears it.
        let mut stale = go_event.clone();
        stale.actual_cost_nanos = Some(999);
        apply_response_metadata(&mut stale, &go_response, Some("USD"));
        assert!(stale.actual_cost_nanos.is_none());

        let summary = summarize_events([&go_event, &or_event]);
        assert_eq!(summary.actual_spend.get("USD").unwrap().nanos, 650_400);
        assert_eq!(
            summary.allowance_cost_equivalent.get("USD").unwrap().nanos,
            386_400
        );
        assert_eq!(summary.estimated_list.get("USD").unwrap().nanos, 386_400);
        let mut fixed = CurrencyTotals::new();
        fixed.add_nanos(Some("USD"), 10_000_000_000);
        let total = summary.total_spend(&fixed);
        assert_eq!(total.get("USD").unwrap().nanos, 10_000_650_400);
    }

    #[test]
    fn pi_cost_object_and_currency_no_default_to_usd() {
        let estimate = classify_response_metadata(
            &serde_json::json!({"cost": {"total": 0.5, "totalFromProvider": false}}),
            None,
        );
        assert!(estimate.actual_cost_nanos.is_none());
        assert_eq!(estimate.estimated_cost_nanos, Some(500_000_000));
        assert!(estimate.currency.is_none());
        assert_eq!(estimate.cost_provenance, CostProvenance::CatalogEstimate);

        let actual = classify_response_metadata(
            &serde_json::json!({"cost": {"total": 0.5, "totalFromProvider": true}}),
            Some("EUR"),
        );
        assert_eq!(actual.actual_cost_nanos, Some(500_000_000));
        assert_eq!(actual.currency.as_deref(), Some("EUR"));
        assert_eq!(
            actual.cost_provenance,
            CostProvenance::ProviderReportedActual
        );
        // Invalid/absent currency is null, never assumed USD.
        let bad_currency = classify_response_metadata(
            &serde_json::json!({"usage": {"cost": 0.1, "currency": "us"}}),
            None,
        );
        assert!(bad_currency.currency.is_none());
    }

    #[test]
    fn response_tokens_extract_without_content_and_sanitise_raw_metadata() {
        let metadata = serde_json::json!({
            "usage": {
                "prompt_tokens": 10,
                "completion_tokens": 5,
                "cost": 0.01,
                "opencode": {
                    "billing_source": "subscription_allowance",
                    "list_cost": 0.02,
                    "tokens": {
                        "input": 10, "output": 5, "reasoning": 3,
                        "cache": {"read": 4, "write": 2}
                    }
                }
            },
            "content": "UMR_PROMPT_CANARY_SYNTHETIC_SECRET",
            "api_key": "sk-SECRET_CANARY"
        });
        let tokens = extract_response_tokens(&metadata);
        assert_eq!(tokens.input, Some(10));
        assert_eq!(tokens.output, Some(5));
        assert_eq!(tokens.reasoning, Some(3));
        assert_eq!(tokens.cache_read, Some(4));
        assert_eq!(tokens.cache_write, Some(2));
        let mut event = UsageEvent {
            occurred_at: "2026-12-20T10:00:00Z".into(),
            ..UsageEvent::default()
        };
        apply_response_metadata(&mut event, &metadata, Some("USD"));
        let text = serde_json::to_string(&event).unwrap();
        assert!(!text.contains("CANARY"));
        assert!(!text.contains("SECRET"));
        assert!(event.actual_cost_nanos.is_none());
        assert_eq!(event.cost_provenance, CostProvenance::CatalogEstimate);
    }
}
