//! OpenCode Go `/inference/go/v1/models` plan/model metadata parsing
//! (USAGE-2.3).
//!
//! The parser is tolerant of unknown fields (serde ignores them) and only
//! requires the top-level `{object:"list", data:[...]}` envelope. Typed model
//! metadata keeps ids, display name, canonical id, limits, text cost
//! (input/output price + cache-read price), cost multipliers and the `go`
//! plan usage map. Unknown fields are preserved only in the raw JSON snapshot
//! (`OpencodeGoModelMetadata::raw` / `PlanMetadata::raw`) and never cause a
//! parse failure.

use crate::billing::{BillingError, PlanMetadata};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

/// Token limits advertised by the models endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct OpencodeGoModelLimits {
    #[serde(default)]
    pub context: Option<u32>,
    #[serde(default)]
    pub output: Option<u32>,
}

/// A text price plus optional cache-read price (currency is per provider
/// convention, never converted or defaulted here).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct OpencodeGoPrice {
    #[serde(default)]
    pub price: Option<f64>,
    #[serde(default)]
    pub cache_read: Option<f64>,
}

/// Text input/output pricing for a model.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct OpencodeGoTextCost {
    #[serde(default)]
    pub input: Option<OpencodeGoPrice>,
    #[serde(default)]
    pub output: Option<OpencodeGoPrice>,
}

/// One time-predicate cost multiplier (nested `when` predicate preserved
/// verbatim; `factor` numeric when present).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpencodeGoMultiplier {
    #[serde(default)]
    pub when: Option<Value>,
    #[serde(default)]
    pub factor: Option<f64>,
}

/// Cost block for a model.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct OpencodeGoModelCost {
    #[serde(default)]
    pub text: Option<OpencodeGoTextCost>,
    #[serde(default)]
    pub multipliers: Vec<OpencodeGoMultiplier>,
}

/// Typed OpenCode Go model metadata from `/v1/models`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct OpencodeGoModelMetadata {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub canonical_id: Option<String>,
    #[serde(default, rename = "type")]
    pub model_type: Option<String>,
    #[serde(default)]
    pub family: Option<String>,
    #[serde(default)]
    pub open_weights: Option<bool>,
    #[serde(default)]
    pub release_date: Option<String>,
    #[serde(default)]
    pub last_updated: Option<String>,
    #[serde(default)]
    pub limits: OpencodeGoModelLimits,
    #[serde(default)]
    pub cost: Option<OpencodeGoModelCost>,
    /// `go.monthly_usage` map keyed by plan name (`go`, `go-plus`, …).
    #[serde(default)]
    pub monthly_usage: BTreeMap<String, f64>,
    #[serde(default)]
    pub training: Option<bool>,
    #[serde(default)]
    pub zdr: Option<bool>,
    #[serde(default)]
    pub limited_regions: Option<bool>,
    #[serde(default)]
    pub featured: Option<bool>,
    /// Raw JSON item (unknown fields preserved for audit only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<Value>,
}

impl OpencodeGoModelMetadata {
    /// Convert to the billing adapter's generic [`PlanMetadata`].
    pub fn to_plan_metadata(&self, provider_id: &str) -> PlanMetadata {
        let cost = self
            .cost
            .as_ref()
            .and_then(|cost| serde_json::to_value(cost).ok());
        PlanMetadata {
            provider_id: provider_id.to_string(),
            model_id: self.id.clone(),
            name: self.name.clone(),
            limit_context: self.limits.context,
            limit_output: self.limits.output,
            cost,
            raw: self.raw.clone(),
        }
    }
}

#[derive(Debug, Deserialize, Default)]
struct RawModel {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    canonical_id: Option<String>,
    #[serde(default, rename = "type")]
    model_type: Option<String>,
    #[serde(default)]
    family: Option<String>,
    #[serde(default)]
    open_weights: Option<bool>,
    #[serde(default)]
    release_date: Option<String>,
    #[serde(default)]
    last_updated: Option<String>,
    #[serde(default, rename = "limit")]
    limits: Option<RawLimits>,
    #[serde(default)]
    cost: Option<RawCost>,
    #[serde(default)]
    go: Option<RawGo>,
}

#[derive(Debug, Deserialize, Default)]
struct RawLimits {
    #[serde(default)]
    context: Option<u32>,
    #[serde(default)]
    output: Option<u32>,
}

#[derive(Debug, Deserialize, Default)]
struct RawCost {
    #[serde(default)]
    text: Option<RawTextCost>,
    #[serde(default)]
    multipliers: Vec<RawMultiplier>,
}

#[derive(Debug, Deserialize, Default)]
struct RawTextCost {
    #[serde(default)]
    input: Option<RawPrice>,
    #[serde(default)]
    output: Option<RawPrice>,
}

#[derive(Debug, Deserialize, Default)]
struct RawPrice {
    #[serde(default)]
    price: Option<f64>,
    #[serde(default)]
    cache: Option<RawCache>,
}

#[derive(Debug, Deserialize, Default)]
struct RawCache {
    #[serde(default)]
    read: Option<f64>,
}

#[derive(Debug, Deserialize, Default)]
struct RawMultiplier {
    #[serde(default)]
    when: Option<Value>,
    #[serde(default)]
    factor: Option<f64>,
}

#[derive(Debug, Deserialize, Default)]
struct RawGo {
    #[serde(default)]
    monthly_usage: BTreeMap<String, f64>,
    #[serde(default)]
    training: Option<bool>,
    #[serde(default)]
    zdr: Option<bool>,
    #[serde(default)]
    limited_regions: Option<bool>,
    #[serde(default)]
    featured: Option<bool>,
}

fn map_price(raw: Option<RawPrice>) -> Option<OpencodeGoPrice> {
    raw.map(|price| OpencodeGoPrice {
        price: price.price,
        cache_read: price.cache.and_then(|cache| cache.read),
    })
}

/// Parse a `/v1/models` response body into typed model metadata.
pub fn parse_models_response(body: &str) -> Result<Vec<OpencodeGoModelMetadata>, BillingError> {
    let envelope: Value = serde_json::from_str(body)
        .map_err(|err| BillingError::Parse(format!("invalid models response json: {err}")))?;
    let data = envelope
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| BillingError::Parse("models response missing data array".to_string()))?;
    let mut models = Vec::with_capacity(data.len());
    for item in data {
        let raw: RawModel = match serde_json::from_value(item.clone()) {
            Ok(raw) => raw,
            Err(_) => continue,
        };
        let Some(id) = raw
            .id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
        else {
            continue;
        };
        let cost = raw.cost.map(|cost| OpencodeGoModelCost {
            text: cost.text.map(|text| OpencodeGoTextCost {
                input: map_price(text.input),
                output: map_price(text.output),
            }),
            multipliers: cost
                .multipliers
                .into_iter()
                .map(|multiplier| OpencodeGoMultiplier {
                    when: multiplier.when,
                    factor: multiplier.factor,
                })
                .collect(),
        });
        let limits = raw
            .limits
            .map(|limits| OpencodeGoModelLimits {
                context: limits.context,
                output: limits.output,
            })
            .unwrap_or_default();
        let go = raw.go.unwrap_or_default();
        models.push(OpencodeGoModelMetadata {
            id,
            name: raw.name,
            canonical_id: raw.canonical_id,
            model_type: raw.model_type,
            family: raw.family,
            open_weights: raw.open_weights,
            release_date: raw.release_date,
            last_updated: raw.last_updated,
            limits,
            cost,
            monthly_usage: go.monthly_usage,
            training: go.training,
            zdr: go.zdr,
            limited_regions: go.limited_regions,
            featured: go.featured,
            raw: Some(item.clone()),
        });
    }
    Ok(models)
}

/// Parse a `/v1/models` response body directly into generic [`PlanMetadata`].
pub fn parse_plan_metadata(
    body: &str,
    provider_id: &str,
) -> Result<Vec<PlanMetadata>, BillingError> {
    Ok(parse_models_response(body)?
        .iter()
        .map(|model| model.to_plan_metadata(provider_id))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODELS_FIXTURE: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../umr-adapters/tests/fixtures/usage/opencode_go_models.json"
    ));

    #[test]
    fn parses_models_fixture_ids_limits_cost_multipliers_and_plan_usage() {
        let models = parse_models_response(MODELS_FIXTURE).expect("parse models");
        assert_eq!(models.len(), 2);
        let alpha = &models[0];
        assert_eq!(alpha.id, "example-model-alpha");
        assert_eq!(alpha.name.as_deref(), Some("Example Model Alpha"));
        assert_eq!(
            alpha.canonical_id.as_deref(),
            Some("example/example-model-alpha")
        );
        assert_eq!(alpha.model_type.as_deref(), Some("chat"));
        assert_eq!(alpha.limits.context, Some(1_000_000));
        assert_eq!(alpha.limits.output, Some(384_000));
        let cost = alpha.cost.as_ref().expect("cost");
        let text = cost.text.as_ref().expect("text cost");
        let input = text.input.as_ref().expect("input price");
        assert_eq!(input.price, Some(0.15));
        assert_eq!(input.cache_read, Some(0.003));
        assert_eq!(text.output.as_ref().unwrap().price, Some(0.6));
        assert_eq!(cost.multipliers.len(), 1);
        assert_eq!(cost.multipliers[0].factor, Some(2.0));
        assert!(cost.multipliers[0].when.is_some());
        assert_eq!(alpha.monthly_usage.get("go"), Some(&100.0));
        assert_eq!(alpha.monthly_usage.get("go-plus"), Some(&200.0));
        assert_eq!(alpha.monthly_usage.get("go-teams"), Some(&105.0));
        assert_eq!(alpha.training, Some(false));
        assert_eq!(alpha.zdr, Some(true));
        assert_eq!(alpha.featured, Some(true));

        let beta = &models[1];
        assert_eq!(beta.id, "example-model-beta");
        assert_eq!(beta.limits.context, Some(256_000));
        assert_eq!(beta.limits.output, Some(64_000));
        assert_eq!(beta.cost.as_ref().unwrap().multipliers.len(), 0);
        // Unknown extra field did not fail parsing and is not exposed typed.
        assert!(beta
            .raw
            .as_ref()
            .unwrap()
            .get("future_field_unknown_to_parser")
            .is_some());
    }

    #[test]
    fn converts_to_plan_metadata_and_maps_adapter_fixture() {
        let plans = parse_plan_metadata(MODELS_FIXTURE, "opencode-go").expect("plan metadata");
        assert_eq!(plans.len(), 2);
        assert_eq!(plans[0].provider_id, "opencode-go");
        assert_eq!(plans[0].model_id, "example-model-alpha");
        assert_eq!(plans[0].name.as_deref(), Some("Example Model Alpha"));
        assert_eq!(plans[0].limit_context, Some(1_000_000));
        assert_eq!(plans[0].limit_output, Some(384_000));
        let cost = plans[0].cost.as_ref().expect("cost json");
        assert_eq!(cost["text"]["input"]["price"], 0.15);
        assert_eq!(cost["text"]["input"]["cache_read"], 0.003);
        assert_eq!(cost["multipliers"][0]["factor"], 2.0);
        assert!(plans[0].raw.is_some());
    }

    #[test]
    fn malformed_models_bodies_are_parse_errors() {
        assert!(matches!(
            parse_models_response("not json"),
            Err(BillingError::Parse(_))
        ));
        assert!(matches!(
            parse_models_response("{}"),
            Err(BillingError::Parse(_))
        ));
        assert!(matches!(
            parse_models_response(r#"{"data":"nope"}"#),
            Err(BillingError::Parse(_))
        ));
        // Missing ids are skipped rather than fabricating model entries.
        let models = parse_models_response(r#"{"object":"list","data":[{"name":"no id"}]}"#)
            .expect("empty list");
        assert!(models.is_empty());
    }
}
