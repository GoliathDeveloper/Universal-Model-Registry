//! Fixed subscription charge helpers (USAGE-2.3, T-COST-04).
//!
//! Fixed charges (the recurring OpenCode Go plan fee) are recorded once per
//! billing period in their own table and are never inferred from per-request
//! allowance events. Amounts are integer nano-units in one explicit ISO-4217
//! currency; currencies are never converted or silently mixed into USD.

use crate::event::{is_valid_currency, ChargeKind, FixedCharge};
use crate::ingest::prepare_fixed_charge;
use crate::money::CurrencyTotals;
use crate::store::UsageStore;
use crate::UsageError;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Declarative input for building a [`FixedCharge`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FixedChargeSpec {
    pub provider_id: String,
    #[serde(default)]
    pub period_start: Option<String>,
    #[serde(default)]
    pub period_end: Option<String>,
    pub amount_nanos: i64,
    pub currency: String,
    pub charge_kind: ChargeKind,
    pub recorded_at: String,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub idempotency_key: Option<String>,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub raw_source_json: Option<Value>,
}

impl FixedChargeSpec {
    /// Construct an OpenCode Go fixed plan charge spec with explicit currency.
    pub fn opencode_go(
        period_start: impl Into<String>,
        period_end: impl Into<String>,
        amount_nanos: i64,
        currency: impl Into<String>,
        recorded_at: impl Into<String>,
    ) -> Self {
        Self {
            provider_id: "opencode-go".to_string(),
            period_start: Some(period_start.into()),
            period_end: Some(period_end.into()),
            amount_nanos,
            currency: currency.into(),
            charge_kind: ChargeKind::SubscriptionFixed,
            recorded_at: recorded_at.into(),
            source: Some("manual".to_string()),
            notes: None,
            idempotency_key: None,
            id: None,
            raw_source_json: None,
        }
    }
}

/// Validate a fixed charge's currency without silently defaulting or mixing.
pub fn validate_fixed_charge_currency(currency: &str) -> Result<String, UsageError> {
    let trimmed = currency.trim();
    if trimmed.is_empty() {
        return Err(UsageError::Validation(
            "fixed charge currency must be explicit (no silent currency default)".to_string(),
        ));
    }
    if !is_valid_currency(trimmed) {
        return Err(UsageError::Validation(format!(
            "fixed charge currency must be a 3-letter uppercase ISO-4217 code, got {trimmed:?}"
        )));
    }
    Ok(trimmed.to_string())
}

/// Build a validated, prepared [`FixedCharge`] (deterministic key/id assigned).
pub fn build_fixed_charge(spec: FixedChargeSpec) -> Result<FixedCharge, UsageError> {
    if spec.amount_nanos < 0 && spec.charge_kind == ChargeKind::SubscriptionFixed {
        return Err(UsageError::Validation(
            "fixed subscription charge amount_nanos must be non-negative".to_string(),
        ));
    }
    let currency = validate_fixed_charge_currency(&spec.currency)?;
    let charge = FixedCharge {
        id: spec.id.unwrap_or_default(),
        idempotency_key: spec.idempotency_key,
        provider_id: spec.provider_id,
        period_start: spec.period_start,
        period_end: spec.period_end,
        amount_nanos: spec.amount_nanos,
        currency,
        charge_kind: spec.charge_kind,
        source: spec.source,
        recorded_at: spec.recorded_at,
        notes: spec.notes,
        raw_source_json: spec.raw_source_json,
    };
    charge.validate().map_err(UsageError::Validation)?;
    let (_key, prepared) = prepare_fixed_charge(charge)?;
    Ok(prepared)
}

/// Build and insert a fixed charge through a [`UsageStore`]. When
/// `expected_currency` is supplied, a mismatched charge currency is rejected
/// rather than mixed into the wrong ledger.
pub fn insert_fixed_charge(
    store: &dyn UsageStore,
    charge: FixedCharge,
    expected_currency: Option<&str>,
) -> Result<bool, UsageError> {
    let currency = validate_fixed_charge_currency(&charge.currency)?;
    if let Some(expected) = expected_currency {
        let expected = validate_fixed_charge_currency(expected)?;
        if currency != expected {
            return Err(UsageError::Validation(format!(
                "fixed charge currency {currency} does not match expected currency {expected}"
            )));
        }
    }
    charge.validate().map_err(UsageError::Validation)?;
    let (_key, prepared) = prepare_fixed_charge(charge)?;
    store
        .insert_fixed_charge(prepared)
        .map_err(|err| UsageError::Store(err.to_string()))
}

/// List persisted fixed charges for a provider (or all when `None`).
pub fn list_fixed_charges(
    store: &dyn UsageStore,
    provider_id: Option<&str>,
    limit: usize,
) -> Result<Vec<FixedCharge>, UsageError> {
    store
        .list_fixed_charges(provider_id, limit)
        .map_err(|err| UsageError::Store(err.to_string()))
}

/// Group fixed charges strictly by currency (no FX conversion / mixing).
pub fn fixed_charge_totals(charges: &[FixedCharge]) -> CurrencyTotals {
    let mut totals = CurrencyTotals::new();
    for charge in charges {
        totals.add_nanos(Some(&charge.currency), charge.amount_nanos);
    }
    totals
}

/// Sum fixed charges for one provider matching a period boundary pair;
/// currencies remain separate.
pub fn fixed_charge_totals_for_period(
    charges: &[FixedCharge],
    provider_id: &str,
    period_start: &str,
    period_end: &str,
) -> CurrencyTotals {
    let matching: Vec<FixedCharge> = charges
        .iter()
        .filter(|charge| {
            charge.provider_id == provider_id
                && charge.period_start.as_deref() == Some(period_start)
                && charge.period_end.as_deref() == Some(period_end)
        })
        .cloned()
        .collect();
    fixed_charge_totals(&matching)
}

/// Convenience constructor for an OpenCode Go fixed charge from raw parts.
#[allow(clippy::too_many_arguments)]
pub fn build_opencode_go_fixed_charge(
    period_start: Option<String>,
    period_end: Option<String>,
    amount_nanos: i64,
    currency: &str,
    charge_kind: ChargeKind,
    recorded_at: &str,
    source: Option<String>,
) -> Result<FixedCharge, UsageError> {
    build_fixed_charge(FixedChargeSpec {
        provider_id: "opencode-go".to_string(),
        period_start,
        period_end,
        amount_nanos,
        currency: currency.to_string(),
        charge_kind,
        recorded_at: recorded_at.to_string(),
        source,
        notes: None,
        idempotency_key: None,
        id: None,
        raw_source_json: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::billing::response_metadata::apply_response_metadata;
    use crate::compat::CompatibilityRecord;
    use crate::cost::summarize_events;
    use crate::event::{AllowanceSnapshot, IntegrationEvent, OutcomeRecord, UsageEvent};
    use crate::health::AdapterHealth;
    use crate::retention::{PruneReport, RetentionPolicy};
    use crate::store::{AdapterEventRecord, IngestReport, StoreError, StoreResult, UsageQuery};
    use serde_json::json;
    use std::sync::Mutex;

    #[derive(Default)]
    struct FixedOnlyStore {
        charges: Mutex<Vec<FixedCharge>>,
    }

    impl UsageStore for FixedOnlyStore {
        fn ingest(&self, _events: Vec<IntegrationEvent>) -> StoreResult<IngestReport> {
            Err(StoreError::Unsupported("test".into()))
        }
        fn query_events(&self, _q: &UsageQuery) -> StoreResult<Vec<UsageEvent>> {
            Err(StoreError::Unsupported("test".into()))
        }
        fn insert_allowance_snapshots(&self, _snaps: Vec<AllowanceSnapshot>) -> StoreResult<usize> {
            Err(StoreError::Unsupported("test".into()))
        }
        fn list_allowance_snapshots(
            &self,
            _provider_id: Option<&str>,
            _window: Option<crate::event::AllowanceWindow>,
            _limit: usize,
        ) -> StoreResult<Vec<AllowanceSnapshot>> {
            Err(StoreError::Unsupported("test".into()))
        }
        fn latest_allowance_snapshots(
            &self,
            _provider_id: &str,
        ) -> StoreResult<Vec<AllowanceSnapshot>> {
            Err(StoreError::Unsupported("test".into()))
        }
        fn insert_fixed_charge(&self, charge: FixedCharge) -> StoreResult<bool> {
            let (_key, charge) =
                prepare_fixed_charge(charge).map_err(|err| StoreError::Invalid(err.to_string()))?;
            let mut guard = self.charges.lock().unwrap();
            if guard
                .iter()
                .any(|existing| existing.idempotency_key == charge.idempotency_key)
            {
                return Ok(false);
            }
            guard.push(charge);
            Ok(true)
        }
        fn list_fixed_charges(
            &self,
            provider_id: Option<&str>,
            limit: usize,
        ) -> StoreResult<Vec<FixedCharge>> {
            let guard = self.charges.lock().unwrap();
            Ok(guard
                .iter()
                .filter(|charge| provider_id.is_none_or(|p| charge.provider_id == p))
                .take(limit)
                .cloned()
                .collect())
        }
        fn record_outcome(&self, _outcome: OutcomeRecord) -> StoreResult<bool> {
            Err(StoreError::Unsupported("test".into()))
        }
        fn list_outcomes(&self, _limit: usize) -> StoreResult<Vec<OutcomeRecord>> {
            Err(StoreError::Unsupported("test".into()))
        }
        fn list_adapter_events(&self, _limit: usize) -> StoreResult<Vec<AdapterEventRecord>> {
            Err(StoreError::Unsupported("test".into()))
        }
        fn upsert_compatibility(&self, _rec: CompatibilityRecord) -> StoreResult<()> {
            Err(StoreError::Unsupported("test".into()))
        }
        fn list_compatibility(&self) -> StoreResult<Vec<CompatibilityRecord>> {
            Err(StoreError::Unsupported("test".into()))
        }
        fn get_compatibility(&self, _agent_id: &str) -> StoreResult<Option<CompatibilityRecord>> {
            Err(StoreError::Unsupported("test".into()))
        }
        fn upsert_adapter_health(&self, _health: AdapterHealth) -> StoreResult<()> {
            Err(StoreError::Unsupported("test".into()))
        }
        fn list_adapter_health(&self) -> StoreResult<Vec<AdapterHealth>> {
            Err(StoreError::Unsupported("test".into()))
        }
        fn get_adapter_health(&self, _adapter_id: &str) -> StoreResult<Option<AdapterHealth>> {
            Err(StoreError::Unsupported("test".into()))
        }
        fn prune(&self, _policy: &RetentionPolicy) -> StoreResult<PruneReport> {
            Err(StoreError::Unsupported("test".into()))
        }
    }

    #[test]
    fn builds_validates_and_rejects_currency_mix() {
        let spec = FixedChargeSpec::opencode_go(
            "2026-12-01T00:00:34Z",
            "2027-01-01T00:00:00Z",
            10_000_000_000,
            "USD",
            "2026-12-20T10:00:00Z",
        );
        let charge = build_fixed_charge(spec.clone()).expect("fixed charge");
        assert_eq!(charge.provider_id, "opencode-go");
        assert_eq!(charge.amount_nanos, 10_000_000_000);
        assert_eq!(charge.currency, "USD");
        assert_eq!(charge.charge_kind, ChargeKind::SubscriptionFixed);
        assert_eq!(
            charge.idempotency_key.as_deref(),
            Some("go_fixed:2026-12-01T00:00:34Z:2027-01-01T00:00:00Z:subscription_fixed")
        );
        assert!(!charge.id.is_empty());

        let mut low = spec.clone();
        low.currency = "usd".into();
        assert!(build_fixed_charge(low).is_err());
        let mut blank = spec.clone();
        blank.currency = "  ".into();
        assert!(build_fixed_charge(blank).is_err());
        let mut negative = spec;
        negative.amount_nanos = -1;
        assert!(build_fixed_charge(negative).is_err());
    }

    #[test]
    fn t_cost_04_fixed_charge_separate_once_per_period_and_currency_respected() {
        let store = FixedOnlyStore::default();
        let charge = build_fixed_charge(FixedChargeSpec::opencode_go(
            "2026-12-01T00:00:00Z",
            "2027-01-01T00:00:00Z",
            10_000_000_000,
            "USD",
            "2026-12-20T10:00:00Z",
        ))
        .unwrap();
        assert!(insert_fixed_charge(&store, charge.clone(), Some("USD")).unwrap());
        // Same period/kind deterministic key -> not inserted twice.
        assert!(!insert_fixed_charge(&store, charge.clone(), Some("USD")).unwrap());
        // Currency mismatch is rejected, never silently mixed.
        assert!(insert_fixed_charge(&store, charge.clone(), Some("EUR")).is_err());

        let listed = list_fixed_charges(&store, Some("opencode-go"), 10).unwrap();
        assert_eq!(listed.len(), 1);
        let totals = fixed_charge_totals(&listed);
        assert_eq!(totals.get("USD").unwrap().nanos, 10_000_000_000);
        assert!(totals.get("EUR").is_none());
        let period_totals = fixed_charge_totals_for_period(
            &listed,
            "opencode-go",
            "2026-12-01T00:00:00Z",
            "2027-01-01T00:00:00Z",
        );
        assert_eq!(period_totals.get("USD").unwrap().nanos, 10_000_000_000);

        // Fixed charge is separate from per-request allowance events: total
        // spend = actual + fixed, excluding allowance-equivalent estimates.
        let mut go_event = UsageEvent {
            occurred_at: "2026-12-20T10:00:00Z".into(),
            session_id: Some("sess-1".into()),
            provider_id: Some("opencode-go".into()),
            ..UsageEvent::default()
        };
        apply_response_metadata(
            &mut go_event,
            &json!({
                "usage": {
                    "opencode": {
                        "billing_source": "subscription_allowance",
                        "list_cost": 0.0003864,
                        "estimated": true,
                        "allowance": {"window": "rolling", "percent": 16}
                    }
                }
            }),
            Some("USD"),
        );
        let summary = summarize_events(std::iter::once(&go_event));
        assert_eq!(summary.actual_spend.get("USD"), None);
        assert_eq!(
            summary.allowance_cost_equivalent.get("USD").unwrap().nanos,
            386_400
        );
        let mut fixed_totals = CurrencyTotals::new();
        fixed_totals.merge(&totals);
        let total = summary.total_spend(&fixed_totals);
        assert_eq!(total.get("USD").unwrap().nanos, 10_000_000_000);
    }
}
