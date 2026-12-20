//! Idempotent ingestion helpers: idempotency-key derivation, normalisation,
//! sanitisation, cost-enrichment rule and batch limits.
//!
//! Pure functions only — the store owns transactions.

use crate::event::{
    is_valid_rfc3339_utc, now_rfc3339_utc, sanitize_metadata_value, AllowanceSnapshot,
    BillingSource, CostConfidence, CostProvenance, FixedCharge, IntegrationEvent,
    IntegrationEventKind, OutcomeRecord, UsageEvent,
};
use crate::store::AdapterEventRecord;
use crate::UsageError;
use serde_json::Value;

/// Maximum events accepted in one ingest batch.
pub const MAX_INGEST_BATCH: usize = 1000;

/// Validate batch length against [`MAX_INGEST_BATCH`].
pub fn validate_batch_len(len: usize) -> Result<(), UsageError> {
    if len == 0 {
        return Err(UsageError::Validation(
            "usage batch must not be empty".into(),
        ));
    }
    if len > MAX_INGEST_BATCH {
        return Err(UsageError::Validation(format!(
            "usage batch exceeds maximum of {MAX_INGEST_BATCH} events (got {len})"
        )));
    }
    Ok(())
}

/// Stable 64-bit FNV-1a hex digest used for deterministic ids/keys.
pub fn fnv1a_hex(input: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in input.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn nonempty_opt(v: &Option<String>) -> Option<&str> {
    v.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

/// Derive the deterministic idempotency key for a usage event.
///
/// Precedence: envelope/client-supplied key, then well-known adapter schemes
/// (`pi:<session>:<id>`, `opencode:<id>`, `gateway:<id>`), then a stable
/// fingerprint from adapter/session/model/timestamp/event identity.
pub fn derive_idempotency_key(
    event: &UsageEvent,
    envelope_key: Option<&str>,
) -> Result<String, UsageError> {
    if let Some(key) = envelope_key.map(str::trim).filter(|k| !k.is_empty()) {
        if key.len() > 512 {
            return Err(UsageError::Validation("idempotency_key too long".into()));
        }
        return Ok(key.to_string());
    }
    if let Some(key) = event
        .idempotency_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty())
    {
        if key.len() > 512 {
            return Err(UsageError::Validation("idempotency_key too long".into()));
        }
        return Ok(key.to_string());
    }

    let adapter = event.adapter_id.trim();
    let event_id = event.id.trim();
    if !event_id.is_empty() {
        if let Some(session) = nonempty_opt(&event.session_id) {
            if adapter == "pi" || adapter == "pi_extension" {
                return Ok(format!("pi:{session}:{event_id}"));
            }
        }
        match adapter {
            "opencode" => return Ok(format!("opencode:{event_id}")),
            "gateway" | "umr-gateway" => return Ok(format!("gateway:{event_id}")),
            _ => {}
        }
    }

    let session = event.session_id.as_deref().unwrap_or("-");
    let model = event
        .model_id
        .as_deref()
        .or(event.model_identifier.as_deref())
        .unwrap_or("-");
    let identity = if !event_id.is_empty() {
        event_id.to_string()
    } else {
        format!(
            "{}:{}:{}:{}:{}:{}:{}:{}:{}",
            event
                .input_tokens
                .map(|v| v.to_string())
                .unwrap_or_default(),
            event
                .output_tokens
                .map(|v| v.to_string())
                .unwrap_or_default(),
            event
                .reasoning_tokens
                .map(|v| v.to_string())
                .unwrap_or_default(),
            event
                .cache_read_tokens
                .map(|v| v.to_string())
                .unwrap_or_default(),
            event
                .cache_write_tokens
                .map(|v| v.to_string())
                .unwrap_or_default(),
            event.agent_instance_id.as_deref().unwrap_or(""),
            event.agent_role.as_deref().unwrap_or(""),
            event.cwd.as_deref().unwrap_or(""),
            event.task_id.as_deref().unwrap_or(""),
        )
    };
    let fingerprint = format!(
        "{adapter}|{session}|{model}|{}|{identity}",
        event.occurred_at
    );
    Ok(format!("{adapter}:{}", fnv1a_hex(&fingerprint)))
}

/// Outcome of folding a duplicate event into an existing row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpsertOutcome {
    Duplicate,
    CostEnriched,
}

/// Pure cost-enrichment rule: only when incoming provenance rank is strictly
/// higher; tokens are never touched (neither overwritten nor nulled).
pub fn apply_cost_enrichment(existing: &mut UsageEvent, incoming: &UsageEvent) -> UpsertOutcome {
    if incoming.cost_provenance.rank() <= existing.cost_provenance.rank() {
        return UpsertOutcome::Duplicate;
    }
    if incoming.actual_cost_nanos.is_some() {
        existing.actual_cost_nanos = incoming.actual_cost_nanos;
    }
    if incoming.estimated_cost_nanos.is_some() {
        existing.estimated_cost_nanos = incoming.estimated_cost_nanos;
    }
    if incoming.currency.is_some() {
        existing.currency = incoming.currency.clone();
    }
    if incoming.billing_source != BillingSource::Unknown {
        existing.billing_source = incoming.billing_source;
    }
    existing.cost_provenance = incoming.cost_provenance;
    if incoming.cost_confidence != CostConfidence::Unknown {
        existing.cost_confidence = incoming.cost_confidence;
    }
    if incoming.allowance_consumption.is_some() {
        existing.allowance_consumption = incoming.allowance_consumption.clone();
    }
    UpsertOutcome::CostEnriched
}

/// A validated, normalised item ready for persistence.
#[derive(Debug, Clone, PartialEq)]
pub enum PreparedItem {
    Usage {
        key: String,
        event: Box<UsageEvent>,
    },
    AdapterEvent {
        key: String,
        record: Box<AdapterEventRecord>,
    },
}

impl PreparedItem {
    pub fn idempotency_key(&self) -> &str {
        match self {
            PreparedItem::Usage { key, .. } => key,
            PreparedItem::AdapterEvent { key, .. } => key,
        }
    }
}

/// Validate and normalise one envelope: fill defaults, derive idempotency key
/// and id, sanitise raw metadata and enforce nullable invariants.
pub fn prepare_integration_event(event: IntegrationEvent) -> Result<PreparedItem, UsageError> {
    if event.adapter_id.trim().is_empty() {
        return Err(UsageError::Validation(
            "adapter_id must not be empty".into(),
        ));
    }
    if event.adapter_schema_version.trim().is_empty() {
        return Err(UsageError::Validation(
            "adapter_schema_version must not be empty".into(),
        ));
    }
    if event.event_kind == IntegrationEventKind::Inference {
        let mut usage = event.usage.ok_or_else(|| {
            UsageError::Validation("inference event requires usage object".into())
        })?;
        if usage.occurred_at.trim().is_empty() {
            if let Some(occurred) = &event.occurred_at {
                usage.occurred_at = occurred.clone();
            }
        }
        if (usage.adapter_id.trim().is_empty() || usage.adapter_id == "manual")
            && event.adapter_id != "manual"
        {
            usage.adapter_id = event.adapter_id.clone();
        }
        if usage
            .adapter_schema_version
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
        {
            usage.adapter_schema_version = Some(event.adapter_schema_version.clone());
        }
        if usage.source.trim().is_empty() {
            usage.source = if usage.adapter_id == "manual" {
                "manual".to_string()
            } else {
                usage.adapter_id.clone()
            };
        }
        let key = derive_idempotency_key(&usage, event.idempotency_key.as_deref())?;
        usage.idempotency_key = Some(key.clone());
        if usage.id.trim().is_empty() {
            usage.id = format!("evt_{}", fnv1a_hex(&key));
        }
        if usage.ingested_at.trim().is_empty() {
            usage.ingested_at = now_rfc3339_utc();
        }
        let usage = usage.sanitized();
        usage.validate().map_err(UsageError::Validation)?;
        Ok(PreparedItem::Usage {
            key,
            event: Box::new(usage),
        })
    } else {
        let occurred_at = event.occurred_at.clone().unwrap_or_default();
        if !is_valid_rfc3339_utc(&occurred_at) {
            return Err(UsageError::Validation(format!(
                "non-inference event requires occurred_at RFC3339 UTC timestamp, got {occurred_at:?}"
            )));
        }
        let payload = event.payload.as_ref().map(sanitize_metadata_value);
        let key = match event
            .idempotency_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
        {
            Some(k) => k.to_string(),
            None => {
                let payload_id = payload
                    .as_ref()
                    .and_then(|p| p.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                format!(
                    "{}:{}:{}:{}",
                    event.adapter_id,
                    event.event_kind.as_str(),
                    occurred_at,
                    fnv1a_hex(payload_id)
                )
            }
        };
        let payload_str = |key: &str| -> Option<String> {
            payload
                .as_ref()
                .and_then(|p| p.get(key))
                .and_then(Value::as_str)
                .map(str::to_string)
        };
        let raw = payload
            .as_ref()
            .and_then(|p| p.get("raw_source_json"))
            .map(sanitize_metadata_value);
        let record = AdapterEventRecord {
            id: format!("adt_{}", fnv1a_hex(&key)),
            idempotency_key: Some(key.clone()),
            adapter_id: event.adapter_id,
            adapter_schema_version: event.adapter_schema_version,
            event_kind: event.event_kind.as_str().to_string(),
            occurred_at,
            agent_application: payload_str("agent_application"),
            session_id: payload_str("session_id"),
            parent_session_id: payload_str("parent_session_id"),
            agent_instance_id: payload_str("agent_instance_id"),
            agent_role: payload_str("agent_role"),
            task_id: payload_str("task_id"),
            project_id: payload_str("project_id"),
            payload_json: payload,
            raw_source_json: raw,
        };
        Ok(PreparedItem::AdapterEvent {
            key,
            record: Box::new(record),
        })
    }
}

/// Normalise an allowance snapshot (derive idempotency key from
/// `go_usage:<window>:<resets_at>:<observed_at bucket>`, sanitise, validate).
pub fn prepare_allowance_snapshot(
    mut snap: AllowanceSnapshot,
) -> Result<(String, AllowanceSnapshot), UsageError> {
    snap.validate().map_err(UsageError::Validation)?;
    let key = match snap
        .idempotency_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty())
    {
        Some(k) => k.to_string(),
        None => {
            let bucket = observed_at_bucket(&snap.observed_at).ok_or_else(|| {
                UsageError::Validation(format!("bad observed_at {:?}", snap.observed_at))
            })?;
            format!(
                "go_usage:{}:{}:{}",
                snap.window.as_str(),
                snap.resets_at.as_deref().unwrap_or("none"),
                bucket
            )
        }
    };
    snap.idempotency_key = Some(key.clone());
    if snap.id.trim().is_empty() {
        snap.id = format!("snap_{}", fnv1a_hex(&key));
    }
    let snap = snap.sanitized();
    Ok((key, snap))
}

fn observed_at_bucket(observed_at: &str) -> Option<String> {
    let secs = crate::event::parse_rfc3339_utc_epoch_secs(observed_at)?;
    Some(crate::event::format_rfc3339_utc(secs - secs.rem_euclid(60)))
}

/// Normalise a fixed charge (derive key/id, sanitise, validate).
pub fn prepare_fixed_charge(mut charge: FixedCharge) -> Result<(String, FixedCharge), UsageError> {
    charge.validate().map_err(UsageError::Validation)?;
    let key = match charge
        .idempotency_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty())
    {
        Some(k) => k.to_string(),
        None => {
            let prefix = if charge.provider_id == "opencode-go" || charge.provider_id == "opencode"
            {
                "go_fixed".to_string()
            } else {
                format!("fixed:{}", charge.provider_id)
            };
            format!(
                "{prefix}:{}:{}:{}",
                charge.period_start.as_deref().unwrap_or(""),
                charge.period_end.as_deref().unwrap_or(""),
                charge.charge_kind.as_str()
            )
        }
    };
    charge.idempotency_key = Some(key.clone());
    if charge.id.trim().is_empty() {
        charge.id = format!("chg_{}", fnv1a_hex(&key));
    }
    let charge = charge.sanitized();
    Ok((key, charge))
}

/// Normalise an outcome record (derive key/id, sanitise, validate).
pub fn prepare_outcome_record(
    mut outcome: OutcomeRecord,
) -> Result<(String, OutcomeRecord), UsageError> {
    outcome.validate().map_err(UsageError::Validation)?;
    let key = match outcome
        .idempotency_key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty())
    {
        Some(k) => k.to_string(),
        None => format!(
            "outcome:{}:{}:{}:{}:{}",
            outcome.outcome_kind.as_str(),
            outcome.observed_at,
            outcome.task_id.as_deref().unwrap_or("-"),
            outcome.session_id.as_deref().unwrap_or("-"),
            outcome.source
        ),
    };
    outcome.idempotency_key = Some(key.clone());
    if outcome.id.trim().is_empty() {
        outcome.id = format!("out_{}", fnv1a_hex(&key));
    }
    let outcome = outcome.sanitized();
    Ok((key, outcome))
}

/// Controls whether cost fields/hints are merged. (Convenience wrapper used
/// by adapters/tests; ingestion itself uses [`apply_cost_enrichment`].)
pub fn validate_cost_provenance_rank(provenance: CostProvenance) -> u8 {
    provenance.rank()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{AllowanceWindow, ChargeKind, Completeness, IntegrationEventKind};
    use serde_json::json;

    fn event_fixture() -> UsageEvent {
        UsageEvent {
            occurred_at: "2026-12-20T10:00:00Z".into(),
            adapter_id: "pi".into(),
            source: "agent".into(),
            session_id: Some("sess-1".into()),
            model_id: Some("glm-5".into()),
            id: "entry-7".into(),
            input_tokens: Some(100),
            output_tokens: Some(50),
            usage_metadata_json: Some(json!({"prompt": "PROMPT_CANARY", "input_tokens": 100})),
            raw_source_json: Some(json!({"api_key": "sk-SECRET_CANARY", "usage": {"cost": 0.1}})),
            ..UsageEvent::default()
        }
    }

    #[test]
    fn key_derivation_is_deterministic_and_adapter_specific() {
        let ev = event_fixture();
        assert_eq!(
            derive_idempotency_key(&ev, None).unwrap(),
            "pi:sess-1:entry-7"
        );
        let mut oc = ev.clone();
        oc.adapter_id = "opencode".into();
        assert_eq!(
            derive_idempotency_key(&oc, None).unwrap(),
            "opencode:entry-7"
        );
        let mut gw = ev.clone();
        gw.adapter_id = "gateway".into();
        assert_eq!(
            derive_idempotency_key(&gw, None).unwrap(),
            "gateway:entry-7"
        );
        let explicit = derive_idempotency_key(&ev, Some("custom-key")).unwrap();
        assert_eq!(explicit, "custom-key");

        // Fingerprint path is stable across repeated calls.
        let mut generic = ev.clone();
        generic.adapter_id = "claude-code".into();
        let k1 = derive_idempotency_key(&generic, None).unwrap();
        let k2 = derive_idempotency_key(&generic, None).unwrap();
        assert_eq!(k1, k2);
        assert!(k1.starts_with("claude-code:"));
    }

    #[test]
    fn prepare_event_fills_defaults_sanitises_and_keeps_nulls() {
        let mut ev = event_fixture();
        ev.raw_source_json =
            Some(json!({"prompt": "PROMPT_CANARY", "api_key": "sk-SECRET_CANARY"}));
        let prepared = prepare_integration_event(IntegrationEvent::from_usage(
            "pi",
            "pi-session-jsonl-v3",
            ev,
        ))
        .expect("prepare");
        let PreparedItem::Usage { key, event } = prepared else {
            panic!("expected usage");
        };
        assert_eq!(key, "pi:sess-1:entry-7");
        assert_eq!(event.idempotency_key.as_deref(), Some(key.as_str()));
        assert!(!event.id.is_empty());
        assert!(!event.ingested_at.is_empty());
        assert_eq!(event.input_tokens, Some(100));
        assert!(event.reasoning_tokens.is_none());
        assert!(event.cache_read_tokens.is_none());
        assert!(event.actual_cost_nanos.is_none());
        assert!(event.currency.is_none());
        let raw_text = serde_json::to_string(&event.raw_source_json).unwrap();
        assert!(!raw_text.contains("CANARY"));
        let meta_text = serde_json::to_string(&event.usage_metadata_json).unwrap();
        assert!(!meta_text.contains("CANARY"));
    }

    #[test]
    fn missing_event_is_rejected() {
        let env = IntegrationEvent {
            adapter_id: "pi".into(),
            adapter_schema_version: "1".into(),
            idempotency_key: None,
            occurred_at: Some("2026-12-20T10:00:00Z".into()),
            event_kind: IntegrationEventKind::Inference,
            usage: None,
            payload: None,
        };
        assert!(matches!(
            prepare_integration_event(env),
            Err(UsageError::Validation(_))
        ));
    }

    #[test]
    fn malformed_timestamps_and_oversized_batches_arerejected() {
        let mut ev = event_fixture();
        ev.occurred_at = "2026-12-20".into();
        assert!(prepare_integration_event(IntegrationEvent::from_usage("pi", "v3", ev)).is_err());
        assert!(validate_batch_len(0).is_err());
        assert!(validate_batch_len(MAX_INGEST_BATCH + 1).is_err());
        assert!(validate_batch_len(MAX_INGEST_BATCH).is_ok());
    }

    #[test]
    fn cost_enrichment_only_when_rank_rises_and_tokens_untouched() {
        let mut existing = event_fixture();
        existing.cost_provenance = CostProvenance::RegistryPricingEstimate;
        existing.estimated_cost_nanos = Some(100);
        existing.currency = Some("USD".into());
        let mut incoming = event_fixture();
        incoming.cost_provenance = CostProvenance::CatalogEstimate;
        incoming.estimated_cost_nanos = Some(999);
        incoming.input_tokens = Some(1);
        assert_eq!(
            apply_cost_enrichment(&mut existing, &incoming),
            UpsertOutcome::Duplicate
        );
        assert_eq!(existing.estimated_cost_nanos, Some(100));
        assert_eq!(existing.input_tokens, Some(100));

        let mut incoming_actual = event_fixture();
        incoming_actual.cost_provenance = CostProvenance::ProviderReportedActual;
        incoming_actual.cost_confidence = CostConfidence::High;
        incoming_actual.actual_cost_nanos = Some(250);
        incoming_actual.input_tokens = Some(1);
        incoming_actual.output_tokens = None;
        assert_eq!(
            apply_cost_enrichment(&mut existing, &incoming_actual),
            UpsertOutcome::CostEnriched
        );
        assert_eq!(existing.actual_cost_nanos, Some(250));
        assert_eq!(
            existing.cost_provenance,
            CostProvenance::ProviderReportedActual
        );
        assert_eq!(existing.input_tokens, Some(100));
        assert_eq!(existing.output_tokens, Some(50));
    }

    #[test]
    fn snapshot_key_uses_window_resets_and_observed_bucket() {
        let snap = AllowanceSnapshot {
            id: String::new(),
            idempotency_key: None,
            provider_id: "opencode-go".into(),
            window: AllowanceWindow::Rolling5h,
            percent_consumed: 16.0,
            resets_at: Some("2026-12-20T15:00:00Z".into()),
            status: Some("ok".into()),
            rate_limit_status: None,
            observed_at: "2026-12-20T10:00:12Z".into(),
            adapter_id: "opencode-go".into(),
            raw_source_json: None,
        };
        let (key, prepared) = prepare_allowance_snapshot(snap.clone()).unwrap();
        assert_eq!(
            key,
            "go_usage:rolling_5h:2026-12-20T15:00:00Z:2026-12-20T10:00:00Z"
        );
        assert!(!prepared.id.is_empty());
        // Same minute bucket -> same key; different minute -> new key.
        let mut snap2 = snap.clone();
        snap2.observed_at = "2026-12-20T10:00:45Z".into();
        assert_eq!(prepare_allowance_snapshot(snap2).unwrap().0, key);
        let mut snap3 = snap;
        snap3.observed_at = "2026-12-20T10:01:00Z".into();
        assert_ne!(prepare_allowance_snapshot(snap3).unwrap().0, key);
    }

    #[test]
    fn fixed_and_outcome_keys_are_deterministic() {
        let fixed = FixedCharge {
            id: String::new(),
            idempotency_key: None,
            provider_id: "opencode-go".into(),
            period_start: Some("2026-12-01T00:00:00Z".into()),
            period_end: Some("2027-01-01T00:00:00Z".into()),
            amount_nanos: 10,
            currency: "USD".into(),
            charge_kind: ChargeKind::SubscriptionFixed,
            source: None,
            recorded_at: "2026-12-20T10:00:00Z".into(),
            notes: None,
            raw_source_json: None,
        };
        let (k1, _) = prepare_fixed_charge(fixed.clone()).unwrap();
        let (k2, _) = prepare_fixed_charge(fixed).unwrap();
        assert_eq!(k1, k2);
        assert_eq!(
            k1,
            "go_fixed:2026-12-01T00:00:00Z:2027-01-01T00:00:00Z:subscription_fixed"
        );

        let outcome = OutcomeRecord {
            id: String::new(),
            idempotency_key: None,
            task_id: Some("T-1".into()),
            session_id: None,
            project_id: None,
            outcome_kind: crate::event::OutcomeKind::TaskCompleted,
            observed_at: "2026-12-20T10:00:00Z".into(),
            source: "manual".into(),
            evidence_ref: None,
            is_inferred: false,
            confidence: None,
            metadata_json: None,
        };
        let (o1, _) = prepare_outcome_record(outcome.clone()).unwrap();
        let (o2, _) = prepare_outcome_record(outcome).unwrap();
        assert_eq!(o1, o2);
    }

    #[test]
    fn partial_event_keeps_missing_fields_null_and_completeness() {
        let mut ev = event_fixture();
        ev.input_tokens = None;
        ev.output_tokens = None;
        ev.completeness = Completeness::Interrupted;
        ev.request_count = 1;
        let prepared =
            prepare_integration_event(IntegrationEvent::from_usage("gateway", "gw-v1", ev))
                .unwrap();
        let PreparedItem::Usage { event, .. } = prepared else {
            panic!()
        };
        assert!(event.input_tokens.is_none());
        assert!(event.output_tokens.is_none());
        assert_eq!(event.completeness, Completeness::Interrupted);
        assert_eq!(event.request_count, 1);
    }
}
