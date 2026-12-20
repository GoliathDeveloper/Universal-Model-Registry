//! Cost estimation, provenance/confidence rules, provider-metadata
//! classification and anti-double-count accounting categories (spec §10).

use crate::event::{
    sanitize_metadata_value, BillingSource, CostConfidence, CostProvenance, UsageEvent,
};
use crate::money::CurrencyTotals;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use umr_core::deployment::Pricing;

/// Optional token counts used for pricing estimates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TokenCounts {
    pub input: Option<u64>,
    pub output: Option<u64>,
    pub reasoning: Option<u64>,
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
}

impl TokenCounts {
    pub fn from_event(event: &UsageEvent) -> Self {
        Self {
            input: event.input_tokens,
            output: event.output_tokens,
            reasoning: event.reasoning_tokens,
            cache_read: event.cache_read_tokens,
            cache_write: event.cache_write_tokens,
        }
    }
}

/// A cost estimate derived from a price table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EstimatedCost {
    pub nanos: i64,
    pub currency: Option<String>,
    pub provenance: CostProvenance,
    pub confidence: CostConfidence,
}

/// Convert a currency-unit (e.g. dollar) amount to integer nanos, rounding.
pub fn major_units_to_nanos(amount: f64) -> Option<i64> {
    if !amount.is_finite() {
        return None;
    }
    let nanos = amount * 1_000_000_000.0;
    if nanos < 0.0 || nanos > i64::MAX as f64 {
        return None;
    }
    Some(nanos.round() as i64)
}

/// Estimate list cost from registry/catalog [`Pricing`] (per million tokens).
///
/// Only known token counts are priced; a missing price for a non-zero known
/// token component makes the estimate `None` rather than fabricating a number.
/// Reasoning tokens are assumed included in output pricing (not double-counted).
pub fn estimate_cost_from_pricing(
    pricing: &Pricing,
    tokens: &TokenCounts,
) -> Option<EstimatedCost> {
    let mut known_component = false;
    let mut total_nanos = 0_i64;

    if let Some(t) = tokens.input {
        known_component = true;
        if t > 0 {
            let price = pricing.input_per_million?;
            total_nanos = total_nanos.saturating_add(component_nanos(t, price)?);
        }
    }
    if let Some(t) = tokens.output {
        known_component = true;
        if t > 0 {
            let price = pricing.output_per_million?;
            total_nanos = total_nanos.saturating_add(component_nanos(t, price)?);
        }
    }
    if let Some(t) = tokens.cache_read {
        known_component = true;
        if t > 0 {
            let price = pricing.cache_read_per_million?;
            total_nanos = total_nanos.saturating_add(component_nanos(t, price)?);
        }
    }
    if !known_component {
        return None;
    }
    let currency = pricing
        .currency
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(|c| c.to_ascii_uppercase());
    let confidence = if currency.is_some() {
        CostConfidence::Medium
    } else {
        CostConfidence::Low
    };
    Some(EstimatedCost {
        nanos: total_nanos,
        currency,
        provenance: CostProvenance::RegistryPricingEstimate,
        confidence,
    })
}

fn component_nanos(tokens: u64, price_per_million: f64) -> Option<i64> {
    if !price_per_million.is_finite() || price_per_million < 0.0 {
        return None;
    }
    // tokens * price / 1_000_000 * 1_000_000_000 == tokens * price * 1_000
    let nanos = tokens as f64 * price_per_million * 1_000.0;
    if nanos > i64::MAX as f64 {
        return None;
    }
    Some(nanos.round() as i64)
}

/// Populate `estimated_cost_nanos` on an event from registry pricing when not
/// already present. Returns `true` when the event was enriched.
pub fn apply_estimate_to_event(event: &mut UsageEvent, pricing: &Pricing) -> bool {
    if event.estimated_cost_nanos.is_some() {
        return false;
    }
    let tokens = TokenCounts::from_event(event);
    let Some(estimate) = estimate_cost_from_pricing(pricing, &tokens) else {
        return false;
    };
    event.estimated_cost_nanos = Some(estimate.nanos);
    if event.currency.is_none() {
        event.currency = estimate.currency;
    }
    if event.cost_provenance == CostProvenance::Unknown {
        event.cost_provenance = estimate.provenance;
    }
    if event.cost_confidence == CostConfidence::Unknown {
        event.cost_confidence = estimate.confidence;
    }
    true
}

/// Classification of provider response cost metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CostClassification {
    pub billing_source: BillingSource,
    pub actual_cost_nanos: Option<i64>,
    pub estimated_cost_nanos: Option<i64>,
    pub currency: Option<String>,
    pub cost_provenance: CostProvenance,
    pub cost_confidence: CostConfidence,
    pub allowance_consumption: Option<Value>,
}

impl Default for CostClassification {
    fn default() -> Self {
        Self {
            billing_source: BillingSource::Unknown,
            actual_cost_nanos: None,
            estimated_cost_nanos: None,
            currency: None,
            cost_provenance: CostProvenance::Unknown,
            cost_confidence: CostConfidence::Unknown,
            allowance_consumption: None,
        }
    }
}

/// Classify a provider response metadata blob (`usage.cost`,
/// `usage.opencode.*`, free-tier/byok hints) into accounting categories.
///
/// `currency_hint` is supplied by the caller when the provider/plan currency is
/// known out-of-band (e.g. OpenRouter USD); it is never assumed here.
pub fn classify_provider_metadata(
    metadata: &Value,
    currency_hint: Option<&str>,
) -> CostClassification {
    let usage = metadata.get("usage").unwrap_or(metadata);
    let opencode = usage.get("opencode").or_else(|| metadata.get("opencode"));

    let currency = currency_hint
        .map(|c| c.trim().to_ascii_uppercase())
        .filter(|c| !c.is_empty())
        .or_else(|| {
            metadata
                .get("currency")
                .or_else(|| usage.get("currency"))
                .or_else(|| opencode.and_then(|o| o.get("currency")))
                .and_then(Value::as_str)
                .map(|c| c.trim().to_ascii_uppercase())
                .filter(|c| !c.is_empty())
        });

    let billing_hint = usage
        .get("billing_source")
        .or_else(|| metadata.get("billing_source"))
        .or_else(|| opencode.and_then(|o| o.get("billing_source")))
        .and_then(Value::as_str)
        .and_then(BillingSource::parse_str);

    if let Some(op) = opencode {
        let mut out = CostClassification {
            currency: currency.clone(),
            ..CostClassification::default()
        };
        out.billing_source = billing_hint.unwrap_or(BillingSource::SubscriptionAllowance);
        if let Some(list_cost) = op.get("list_cost").and_then(Value::as_f64) {
            out.estimated_cost_nanos = major_units_to_nanos(list_cost);
            out.cost_provenance = CostProvenance::CatalogEstimate;
            out.cost_confidence = CostConfidence::Medium;
        } else if out.billing_source == BillingSource::SubscriptionAllowance {
            out.cost_provenance = CostProvenance::SubscriptionAllowance;
        }
        let mut allowance_obj = serde_json::Map::new();
        for key in ["allowance", "tokens"] {
            if let Some(v) = op.get(key) {
                let clean = sanitize_metadata_value(v);
                if !clean.is_null() {
                    allowance_obj.insert(key.to_string(), clean);
                }
            }
        }
        if !allowance_obj.is_empty() {
            out.allowance_consumption = Some(Value::Object(allowance_obj));
        }
        return out;
    }

    if let Some(cost_val) = usage.get("cost").or_else(|| metadata.get("cost")) {
        let mut out = CostClassification {
            currency,
            ..CostClassification::default()
        };
        let (nanos, provider_reported) = match cost_val {
            Value::Number(n) => (n.as_f64().and_then(major_units_to_nanos), true),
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
        };
        if let Some(nanos) = nanos {
            if provider_reported {
                out.billing_source = billing_hint
                    .filter(|b| *b != BillingSource::Unknown)
                    .unwrap_or(BillingSource::PayAsYouGo);
                out.actual_cost_nanos = Some(nanos);
                out.cost_provenance = CostProvenance::ProviderReportedActual;
                out.cost_confidence = CostConfidence::High;
            } else {
                out.billing_source = billing_hint.unwrap_or(BillingSource::PayAsYouGo);
                out.estimated_cost_nanos = Some(nanos);
                out.cost_provenance = CostProvenance::CatalogEstimate;
                out.cost_confidence = CostConfidence::Medium;
            }
        } else {
            out.billing_source = billing_hint.unwrap_or(BillingSource::Unknown);
        }
        return out;
    }

    let billing_source = billing_hint.unwrap_or(BillingSource::Unknown);
    let (provenance, confidence) = match billing_source {
        BillingSource::FreeTier => (CostProvenance::FreeTier, CostConfidence::Medium),
        BillingSource::SubscriptionAllowance => (
            CostProvenance::SubscriptionAllowance,
            CostConfidence::Medium,
        ),
        BillingSource::Byok => (CostProvenance::Manual, CostConfidence::Low),
        _ => (CostProvenance::Unknown, CostConfidence::Unknown),
    };
    CostClassification {
        billing_source,
        currency,
        cost_provenance: provenance,
        cost_confidence: confidence,
        ..CostClassification::default()
    }
}

/// Apply a provider-metadata classification onto an event. Existing non-null
/// costs are preserved unless the classification is a rank-higher actual cost.
pub fn apply_classification(event: &mut UsageEvent, class: CostClassification) {
    if event.billing_source == BillingSource::Unknown {
        event.billing_source = class.billing_source;
    }
    if event.currency.is_none() {
        event.currency = class.currency;
    }
    if class.actual_cost_nanos.is_some()
        && class.cost_provenance.rank() >= event.cost_provenance.rank()
    {
        event.actual_cost_nanos = class.actual_cost_nanos;
    }
    if event.estimated_cost_nanos.is_none() && class.estimated_cost_nanos.is_some() {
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
        event.allowance_consumption = class.allowance_consumption;
    }
}

/// Accounting category distinct from the event's billing source (anti-double
/// count view, spec §10.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountingCategory {
    ActualPayg,
    SubscriptionAllowance,
    SubscriptionFixed,
    FreeTier,
    Byok,
    Unknown,
}

pub fn accounting_category(event: &UsageEvent) -> AccountingCategory {
    match event.billing_source {
        BillingSource::PayAsYouGo => AccountingCategory::ActualPayg,
        BillingSource::SubscriptionAllowance => AccountingCategory::SubscriptionAllowance,
        BillingSource::SubscriptionFixed => AccountingCategory::SubscriptionFixed,
        BillingSource::FreeTier => AccountingCategory::FreeTier,
        BillingSource::Byok => AccountingCategory::Byok,
        BillingSource::Unknown => AccountingCategory::Unknown,
    }
}

/// Separate non-conflated cost views. Totals are per-currency; no FX.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CostSummary {
    pub actual_spend: CurrencyTotals,
    pub estimated_list: CurrencyTotals,
    pub allowance_cost_equivalent: CurrencyTotals,
    pub request_counts: BTreeMap<AccountingCategory, u64>,
}

impl CostSummary {
    /// Combined spend = actual pay-as-you-go spend + fixed charges (estimates
    /// and allowance-equivalent list values are excluded).
    pub fn total_spend(&self, fixed_charges: &CurrencyTotals) -> CurrencyTotals {
        let mut out = self.actual_spend.clone();
        out.merge(fixed_charges);
        out
    }
}

/// Aggregate events into the separate anti-double-count views: each event is
/// classified once by its `billing_source`; estimates/allowance are never
/// summed into actual spend.
pub fn summarize_events<'a>(events: impl IntoIterator<Item = &'a UsageEvent>) -> CostSummary {
    let mut summary = CostSummary::default();
    for event in events {
        let currency = event.currency.as_deref();
        if let Some(est) = event.estimated_cost_nanos {
            summary.estimated_list.add_nanos(currency, est);
            if event.billing_source == BillingSource::SubscriptionAllowance {
                summary.allowance_cost_equivalent.add_nanos(currency, est);
            }
        }
        if event.billing_source == BillingSource::PayAsYouGo {
            if let Some(actual) = event.actual_cost_nanos {
                summary.actual_spend.add_nanos(currency, actual);
            }
        }
        let cat = accounting_category(event);
        *summary.request_counts.entry(cat).or_insert(0) += u64::from(event.request_count);
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{AllowanceWindow, Completeness, CostConfidence, CostProvenance};
    use serde_json::json;

    fn pricing(input: Option<f64>, output: Option<f64>, currency: Option<&str>) -> Pricing {
        Pricing {
            input_per_million: input,
            output_per_million: output,
            cache_read_per_million: None,
            currency: currency.map(str::to_string),
        }
    }

    #[test]
    fn estimate_from_pricing_uses_known_tokens_and_currency() {
        let p = pricing(Some(1.0), Some(2.0), Some("USD"));
        let tokens = TokenCounts {
            input: Some(1_000_000),
            output: Some(500_000),
            ..TokenCounts::default()
        };
        let est = estimate_cost_from_pricing(&p, &tokens).unwrap();
        assert_eq!(est.nanos, 2_000_000_000); // $1 + $1
        assert_eq!(est.currency.as_deref(), Some("USD"));
        assert_eq!(est.provenance, CostProvenance::RegistryPricingEstimate);
        assert_eq!(est.confidence, CostConfidence::Medium);
    }

    #[test]
    fn estimate_missing_price_or_tokens_is_none_not_zero() {
        let p = pricing(None, Some(2.0), Some("USD"));
        let tokens = TokenCounts {
            input: Some(100),
            ..TokenCounts::default()
        };
        assert!(estimate_cost_from_pricing(&p, &tokens).is_none());
        assert!(estimate_cost_from_pricing(&p, &TokenCounts::default()).is_none());

        let p = pricing(Some(1.0), Some(2.0), None);
        let tokens = TokenCounts {
            output: Some(1_000_000),
            ..TokenCounts::default()
        };
        let est = estimate_cost_from_pricing(&p, &tokens).unwrap();
        assert!(est.currency.is_none());
        assert_eq!(est.confidence, CostConfidence::Low);
    }

    #[test]
    fn apply_estimate_fills_only_missing_fields() {
        let mut event = UsageEvent {
            occurred_at: "2026-12-20T10:00:00Z".into(),
            input_tokens: Some(1_000_000),
            ..UsageEvent::default()
        };
        let p = pricing(Some(1.0), None, Some("USD"));
        assert!(apply_estimate_to_event(&mut event, &p));
        assert_eq!(event.estimated_cost_nanos, Some(1_000_000_000));
        assert_eq!(event.currency.as_deref(), Some("USD"));
        assert!(!apply_estimate_to_event(&mut event, &p));
    }

    #[test]
    fn classify_openrouter_actual_cost() {
        let metadata = json!({"usage": {"cost": 0.0125}});
        let class = classify_provider_metadata(&metadata, Some("USD"));
        assert_eq!(class.billing_source, BillingSource::PayAsYouGo);
        assert_eq!(class.actual_cost_nanos, Some(12_500_000));
        assert!(class.estimated_cost_nanos.is_none());
        assert_eq!(
            class.cost_provenance,
            CostProvenance::ProviderReportedActual
        );
        assert_eq!(class.cost_confidence, CostConfidence::High);
        assert_eq!(class.currency.as_deref(), Some("USD"));
    }

    #[test]
    fn classify_opencode_allowance_metadata() {
        let metadata = json!({
            "usage": {
                "opencode": {
                    "billing_source": "subscription_allowance",
                    "list_cost": 0.02,
                    "allowance": {"requests": 1},
                    "tokens": {"input": 100}
                }
            }
        });
        let class = classify_provider_metadata(&metadata, Some("USD"));
        assert_eq!(class.billing_source, BillingSource::SubscriptionAllowance);
        assert!(class.actual_cost_nanos.is_none());
        assert_eq!(class.estimated_cost_nanos, Some(20_000_000));
        assert_eq!(class.cost_provenance, CostProvenance::CatalogEstimate);
        assert!(class.allowance_consumption.is_some());
        let allowance = class.allowance_consumption.unwrap();
        assert_eq!(allowance["allowance"]["requests"], 1);
        assert_eq!(allowance["tokens"]["input"], 100);
    }

    #[test]
    fn classify_pi_cost_object_estimate_vs_provider() {
        let estimate = json!({"cost": {"total": 0.5, "totalFromProvider": false}});
        let class = classify_provider_metadata(&estimate, Some("USD"));
        assert!(class.actual_cost_nanos.is_none());
        assert_eq!(class.estimated_cost_nanos, Some(500_000_000));
        assert_eq!(class.cost_provenance, CostProvenance::CatalogEstimate);

        let actual = json!({"cost": {"total": 0.5, "totalFromProvider": true}});
        let class = classify_provider_metadata(&actual, Some("USD"));
        assert_eq!(class.actual_cost_nanos, Some(500_000_000));
        assert_eq!(
            class.cost_provenance,
            CostProvenance::ProviderReportedActual
        );
    }

    #[test]
    fn classify_free_tier_and_byok_are_distinct_and_no_fabricated_actual() {
        let free = classify_provider_metadata(&json!({"billing_source": "free_tier"}), None);
        assert_eq!(free.billing_source, BillingSource::FreeTier);
        assert_eq!(free.cost_provenance, CostProvenance::FreeTier);
        assert!(free.actual_cost_nanos.is_none());

        let byok = classify_provider_metadata(&json!({"billing_source": "byok"}), None);
        assert_eq!(byok.billing_source, BillingSource::Byok);
        assert!(byok.actual_cost_nanos.is_none());
        assert!(byok.estimated_cost_nanos.is_none());
        assert_ne!(free.billing_source, byok.billing_source);
    }

    #[test]
    fn anti_double_count_separates_actual_allowance_and_estimates() {
        let go = UsageEvent {
            occurred_at: "2026-12-20T10:00:00Z".into(),
            billing_source: BillingSource::SubscriptionAllowance,
            estimated_cost_nanos: Some(30_000_000),
            actual_cost_nanos: None,
            currency: Some("USD".into()),
            request_count: 1,
            ..UsageEvent::default()
        };
        let openrouter = UsageEvent {
            occurred_at: "2026-12-20T10:00:00Z".into(),
            billing_source: BillingSource::PayAsYouGo,
            actual_cost_nanos: Some(10_000_000),
            estimated_cost_nanos: Some(12_000_000),
            currency: Some("USD".into()),
            request_count: 1,
            completeness: Completeness::Complete,
            ..UsageEvent::default()
        };
        let events = vec![go, openrouter];
        let summary = summarize_events(&events);
        assert_eq!(summary.actual_spend.get("USD").unwrap().nanos, 10_000_000);
        assert_eq!(summary.estimated_list.get("USD").unwrap().nanos, 42_000_000);
        assert_eq!(
            summary.allowance_cost_equivalent.get("USD").unwrap().nanos,
            30_000_000
        );
        assert_eq!(
            summary
                .total_spend(&CurrencyTotals::new())
                .get("USD")
                .unwrap()
                .nanos,
            10_000_000
        );

        let mut fixed = CurrencyTotals::new();
        fixed.add_nanos(Some("USD"), 25_000_000);
        let total = summary.total_spend(&fixed);
        assert_eq!(total.get("USD").unwrap().nanos, 35_000_000);
        // Estimates and allowance equivalents are excluded from total spend.
        assert_eq!(total.by_currency.len(), 1);
        assert_eq!(
            summary.request_counts.get(&AccountingCategory::ActualPayg),
            Some(&1)
        );
        assert_eq!(
            summary
                .request_counts
                .get(&AccountingCategory::SubscriptionAllowance),
            Some(&1)
        );
        // silence unused import warnings in this test module
        let _ = AllowanceWindow::Weekly;
    }
}
