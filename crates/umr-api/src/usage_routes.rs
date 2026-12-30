//! `/api/v1/usage/*` route handlers (Inc-1: events ingest/query +
//! compatibility integrations; Inc-6.2: summary/reports/allowances/snapshots/
//! fixed-charges/outcomes/compare/prune; Inc-5/7: adapter ingest-run wiring).

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use umr_adapters::usage::{adapter_ids, all_importers, importer_for};
use umr_core::secret::{parse_secret_ref, SecretStore};
use umr_usage::adapter::{
    AdapterDetection, AgentUsageAdapter, DetectionStatus, ImportBatch, ImportContext,
};
use umr_usage::analytics::{
    aggregate_events_with_context, compare_go_vs_openrouter_with_snapshots, summarize,
    summarize_fixed_charges, AggregationReport, ComparisonReport, DateRange, Dimension,
    InferredMetrics, Period, UsageFacts, UsageFilters, UsageSummary,
};
use umr_usage::billing::openrouter::{
    OpenRouterApiError, OpenRouterClient, OpenRouterCredential, OpenRouterEndpoint,
    OpenRouterKeyKind,
};
use umr_usage::event::{
    is_valid_currency, is_valid_rfc3339_utc, now_rfc3339_utc, parse_rfc3339_utc_epoch_secs,
    AllowanceSnapshot, AllowanceWindow, BillingSource, ChargeKind, FixedCharge, IntegrationEvent,
    IntegrationEventKind, OutcomeKind, OutcomeRecord, UsageEvent,
};
use umr_usage::health::AdapterHealth;
use umr_usage::ingest::{prepare_fixed_charge, prepare_outcome_record, MAX_INGEST_BATCH};
use umr_usage::money::normalize_currency_key;
use umr_usage::openrouter::activity::{
    ActivityImportOptions, OpenRouterActivityImporter, DEFAULT_INCREMENTAL_DAYS,
};
use umr_usage::openrouter::analytics_client::{
    CachedAnalyticsMeta, OpenRouterAnalyticsHelper, ANALYTICS_META_DEFAULT_TTL_SECS,
};
use umr_usage::openrouter::backfill::OpenRouterGenerationBackfill;
use umr_usage::openrouter::connection::{
    OpenRouterConnectRequest, OpenRouterConnectionService, OpenRouterConnectionStatusReport,
};
use umr_usage::openrouter::credits::{OpenRouterCreditsService, OpenRouterPurchaseService};
use umr_usage::openrouter::reconciliation::{OpenRouterReconciliation, ReconciliationRequest};
use umr_usage::openrouter::{
    OpenRouterAggregateQuery, OpenRouterCreditPurchase, OpenRouterServiceError, OpenRouterStore,
};
use umr_usage::retention::RetentionPolicy;
use umr_usage::store::{StoreError as UsageStoreError, UsageQuery, UsageStore};

use crate::{parse_json_body, query_params, require_confirm, Api, ApiError};

impl Api {
    /// `POST /api/v1/usage/events` — idempotent batch ingest.
    ///
    /// Body is either one event object (canonical `UsageEvent` fields, or an
    /// `IntegrationEvent` envelope) or `{"events": [...]}`. Requires
    /// `{"confirm": true}`. Malformed input returns 400 with no partial writes.
    /// When `settings.record_usage_history` is false no rows are recorded and
    /// the response carries `"recorded": false`.
    pub(crate) fn usage_events_ingest(&self, req: &crate::HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let items = extract_event_items(&body)?;
        let events = parse_event_batch(items)?;

        let reg = self.load_or_new()?;
        if !reg.settings.record_usage_history {
            let mut value = json!({
                "inserted": 0,
                "updated": 0,
                "duplicates": 0,
                "rejected": 0,
                "malformed": 0,
            });
            if let Some(obj) = value.as_object_mut() {
                obj.insert("recorded".into(), Value::Bool(false));
            }
            return Ok(value);
        }

        let report = self
            .usage_store
            .ingest(events)
            .map_err(map_usage_store_err)?;
        let mut value = serde_json::to_value(report).unwrap_or_else(|_| json!({}));
        if let Some(obj) = value.as_object_mut() {
            obj.insert("recorded".into(), Value::Bool(true));
        }
        Ok(value)
    }

    /// `GET /api/v1/usage/events` — read-only query by day bucket/filters/limit.
    pub(crate) fn usage_events(&self, query: &str) -> Result<Value, ApiError> {
        let q = parse_usage_query(query)?;
        let events = self
            .usage_store
            .query_events(&q)
            .map_err(map_usage_store_err)?;
        let count = events.len();
        Ok(json!({
            "events": events,
            "count": count,
        }))
    }

    /// `GET /api/v1/usage/integrations` — compatibility registry JSON.
    ///
    /// The full ecosystem compatibility registry (8 registered usage adapters
    /// plus 16 ecosystem entries, deduplicated by adapter id) is merged with
    /// stored `adapter_compatibility` records (stored overrides built-in).
    /// Invalid records are skipped.
    pub(crate) fn usage_integrations(&self) -> Result<Value, ApiError> {
        let mut registry = umr_usage::compat::CompatibilityRegistry::new();
        for rec in umr_adapters::usage::all_compatibility_records() {
            if rec.validate().is_ok() {
                registry.insert(rec);
            }
        }
        for rec in self
            .usage_store
            .list_compatibility()
            .map_err(map_usage_store_err)?
        {
            if rec.validate().is_ok() {
                registry.insert(rec);
            }
        }
        let records: Vec<_> = registry.list().into_iter().cloned().collect();
        let count = records.len();
        Ok(json!({
            "integrations": records,
            "count": count,
        }))
    }

    /// `GET /api/v1/usage/summary` — measured facts + labelled inferred metrics.
    pub(crate) fn usage_summary(&self, query: &str) -> Result<Value, ApiError> {
        let request = parse_analytics_request(query)?;
        let inputs = self.load_analytics_inputs(&request)?;
        let summary = summarize(
            &inputs.events,
            &inputs.outcomes,
            &inputs.fixed_charges,
            &inputs.snapshots,
        );
        let comparison = comparison_value(&inputs.events, &inputs.fixed_charges, &inputs.snapshots);
        let mut value = summary_value(&summary, Some(&comparison));
        if let Some(target) = request.convert.as_deref() {
            let fx = fx_conversion_value(&summary.currency_totals, target)?;
            if let Some(obj) = value.as_object_mut() {
                obj.insert("fx".into(), fx);
            }
        }
        if let Some(obj) = value.as_object_mut() {
            obj.insert(
                "range".into(),
                range_value(&request.range, request.currency.as_deref()),
            );
        }
        Ok(value)
    }

    /// `GET /api/v1/usage/reports` — dimension/period aggregation report.
    pub(crate) fn usage_reports(&self, query: &str) -> Result<Value, ApiError> {
        let request = parse_analytics_request(query)?;
        let inputs = self.load_analytics_inputs(&request)?;
        let report = aggregate_events_with_context(
            &inputs.events,
            &inputs.outcomes,
            &inputs.fixed_charges,
            &inputs.snapshots,
            request.dimension,
            request.period,
        );
        let comparison = comparison_value(&inputs.events, &inputs.fixed_charges, &inputs.snapshots);
        let mut value = report_value(&report, &comparison);
        if let Some(target) = request.convert.as_deref() {
            let fx = fx_conversion_value(&report.totals.currency_totals, target)?;
            if let Some(obj) = value.as_object_mut() {
                obj.insert("fx".into(), fx);
            }
        }
        if let Some(obj) = value.as_object_mut() {
            obj.insert(
                "range".into(),
                range_value(&request.range, request.currency.as_deref()),
            );
            obj.insert("filters".into(), filters_value(&request.filters));
        }
        Ok(value)
    }

    /// `GET /api/v1/usage/compare` — OpenCode Go vs OpenRouter economics report.
    pub(crate) fn usage_compare(&self, query: &str) -> Result<Value, ApiError> {
        let request = parse_analytics_request(query)?;
        let inputs = self.load_analytics_inputs(&request)?;
        let report = compare_go_vs_openrouter_with_snapshots(
            &inputs.events,
            &inputs.fixed_charges,
            &inputs.snapshots,
        );
        let mut value = comparison_report_value(&report);
        if let Some(obj) = value.as_object_mut() {
            obj.insert("period".into(), json!(request.period));
            obj.insert(
                "range".into(),
                range_value(&request.range, request.currency.as_deref()),
            );
        }
        Ok(value)
    }

    /// `GET /api/v1/usage/allowances` — latest snapshot per provider/window plus
    /// subscription fixed charges.
    pub(crate) fn usage_allowances(&self, query: &str) -> Result<Value, ApiError> {
        let mut provider_id: Option<String> = None;
        let mut window: Option<AllowanceWindow> = None;
        let mut limit: Option<usize> = None;
        for (key, value) in query_params(query) {
            if value.is_empty() {
                continue;
            }
            match key.as_str() {
                "provider_id" => provider_id = Some(value),
                "window" => {
                    window = Some(AllowanceWindow::parse_str(&value).ok_or_else(|| {
                        ApiError::bad_request(
                            "query parameter 'window' must be rolling_5h, weekly or monthly",
                        )
                    })?);
                }
                "limit" => {
                    limit = Some(value.parse::<usize>().map_err(|_| {
                        ApiError::bad_request(
                            "query parameter 'limit' must be a non-negative integer",
                        )
                    })?);
                }
                other => {
                    return Err(ApiError::bad_request(format!(
                        "unknown query parameter '{other}'"
                    )));
                }
            }
        }
        let fetch_limit = limit.unwrap_or(10_000).max(1);
        let snapshots = self
            .usage_store
            .list_allowance_snapshots(provider_id.as_deref(), window, fetch_limit)
            .map_err(map_usage_store_err)?;
        let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
        let mut latest = Vec::new();
        for snap in snapshots {
            let key = (snap.provider_id.clone(), snap.window.as_str().to_string());
            if seen.insert(key) {
                latest.push(snap);
            }
        }
        if let Some(limit) = limit {
            latest.truncate(limit);
        }
        let fixed = self
            .usage_store
            .list_fixed_charges(provider_id.as_deref(), 1000)
            .map_err(map_usage_store_err)?;
        let fixed_totals = summarize_fixed_charges(&fixed);
        let fixed_totals_value = serde_json::to_value(&fixed_totals).unwrap_or(Value::Null);
        let count = latest.len();
        Ok(json!({
            "allowances": latest,
            "latest": latest,
            "count": count,
            "fixed_charges": fixed,
            "fixed_charge_totals": fixed_totals_value,
        }))
    }

    /// `GET /api/v1/usage/snapshots` — snapshot history (provider/window/limit).
    pub(crate) fn usage_snapshots(&self, query: &str) -> Result<Value, ApiError> {
        let mut provider_id: Option<String> = None;
        let mut window: Option<AllowanceWindow> = None;
        let mut limit: Option<usize> = None;
        for (key, value) in query_params(query) {
            if value.is_empty() {
                continue;
            }
            match key.as_str() {
                "provider_id" => provider_id = Some(value),
                "window" => {
                    window = Some(AllowanceWindow::parse_str(&value).ok_or_else(|| {
                        ApiError::bad_request(
                            "query parameter 'window' must be rolling_5h, weekly or monthly",
                        )
                    })?);
                }
                "limit" => {
                    limit = Some(value.parse::<usize>().map_err(|_| {
                        ApiError::bad_request(
                            "query parameter 'limit' must be a non-negative integer",
                        )
                    })?);
                }
                other => {
                    return Err(ApiError::bad_request(format!(
                        "unknown query parameter '{other}'"
                    )));
                }
            }
        }
        let snapshots = self
            .usage_store
            .list_allowance_snapshots(provider_id.as_deref(), window, limit.unwrap_or(100).max(1))
            .map_err(map_usage_store_err)?;
        let count = snapshots.len();
        Ok(json!({
            "snapshots": snapshots,
            "count": count,
        }))
    }

    /// `GET /api/v1/usage/fixed-charges` — list fixed charges + per-currency totals.
    pub(crate) fn usage_fixed_charges(&self, query: &str) -> Result<Value, ApiError> {
        let mut provider_id: Option<String> = None;
        let mut limit: Option<usize> = None;
        for (key, value) in query_params(query) {
            if value.is_empty() {
                continue;
            }
            match key.as_str() {
                "provider_id" => provider_id = Some(value),
                "limit" => {
                    limit = Some(value.parse::<usize>().map_err(|_| {
                        ApiError::bad_request(
                            "query parameter 'limit' must be a non-negative integer",
                        )
                    })?);
                }
                other => {
                    return Err(ApiError::bad_request(format!(
                        "unknown query parameter '{other}'"
                    )));
                }
            }
        }
        let charges = self
            .usage_store
            .list_fixed_charges(provider_id.as_deref(), limit.unwrap_or(1000).max(1))
            .map_err(map_usage_store_err)?;
        let totals = summarize_fixed_charges(&charges);
        let totals_value = serde_json::to_value(&totals).unwrap_or(Value::Null);
        let count = charges.len();
        Ok(json!({
            "fixed_charges": charges,
            "count": count,
            "totals": totals_value,
        }))
    }

    /// `POST /api/v1/usage/fixed-charges` — record a subscription/credit/refund
    /// fixed charge (`{"confirm": true}` required; idempotent dedupe).
    pub(crate) fn usage_fixed_charges_create(
        &self,
        req: &crate::HttpRequest,
    ) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let item = extract_fixed_charge_item(&body)?;
        let charge = parse_fixed_charge_value(item)?;
        let (key, prepared) =
            prepare_fixed_charge(charge).map_err(|e| ApiError::bad_request(e.to_string()))?;

        let reg = self.load_or_new()?;
        if !reg.settings.record_usage_history {
            return Ok(json!({
                "recorded": false,
                "inserted": false,
                "duplicate": false,
                "idempotency_key": key,
                "fixed_charge": Value::Null,
            }));
        }

        // Reject an idempotent-key/id collision with a different currency
        // rather than silently ignoring the mismatched write.
        let existing = self
            .usage_store
            .list_fixed_charges(Some(&prepared.provider_id), 10_000)
            .map_err(map_usage_store_err)?;
        if let Some(prev) = existing
            .iter()
            .find(|c| c.idempotency_key == prepared.idempotency_key || c.id == prepared.id)
        {
            if prev.currency != prepared.currency {
                return Err(ApiError::conflict(format!(
                    "fixed charge {} already recorded in currency {}; refusing to mix currency {}",
                    prepared.id, prev.currency, prepared.currency
                )));
            }
        }

        let prepared_value = serde_json::to_value(&prepared).unwrap_or(Value::Null);
        let inserted = self
            .usage_store
            .insert_fixed_charge(prepared)
            .map_err(map_usage_store_err)?;
        Ok(json!({
            "recorded": true,
            "inserted": inserted,
            "duplicate": !inserted,
            "idempotency_key": key,
            "fixed_charge": prepared_value,
        }))
    }

    /// `GET /api/v1/usage/outcomes` — list measured/inferred outcome records.
    pub(crate) fn usage_outcomes(&self, query: &str) -> Result<Value, ApiError> {
        let mut limit: Option<usize> = None;
        let mut task_id: Option<String> = None;
        let mut session_id: Option<String> = None;
        let mut project_id: Option<String> = None;
        let mut outcome_kind: Option<OutcomeKind> = None;
        let mut range = DateRange::default();
        for (key, value) in query_params(query) {
            if value.is_empty() {
                continue;
            }
            match key.as_str() {
                "limit" => {
                    limit = Some(value.parse::<usize>().map_err(|_| {
                        ApiError::bad_request(
                            "query parameter 'limit' must be a non-negative integer",
                        )
                    })?);
                }
                "task_id" => task_id = Some(value),
                "session_id" => session_id = Some(value),
                "project_id" => project_id = Some(value),
                "outcome_kind" => {
                    outcome_kind = Some(OutcomeKind::parse_str(&value).ok_or_else(|| {
                        ApiError::bad_request(
                            "query parameter 'outcome_kind' is not a recognised outcome kind",
                        )
                    })?);
                }
                "from" => range.from = Some(normalize_timestamp("from", &value, false)?),
                "to" => range.to = Some(normalize_timestamp("to", &value, true)?),
                other => {
                    return Err(ApiError::bad_request(format!(
                        "unknown query parameter '{other}'"
                    )));
                }
            }
        }
        let filtered = task_id.is_some()
            || session_id.is_some()
            || project_id.is_some()
            || outcome_kind.is_some()
            || range.from.is_some()
            || range.to.is_some();
        let limit = limit.unwrap_or(500).max(1);
        let fetch_limit = if filtered { 10_000 } else { limit };
        let rows = self
            .usage_store
            .list_outcomes(fetch_limit)
            .map_err(map_usage_store_err)?;
        let mut out: Vec<OutcomeRecord> = rows
            .into_iter()
            .filter(|o| {
                task_id
                    .as_deref()
                    .is_none_or(|v| o.task_id.as_deref() == Some(v))
                    && session_id
                        .as_deref()
                        .is_none_or(|v| o.session_id.as_deref() == Some(v))
                    && project_id
                        .as_deref()
                        .is_none_or(|v| o.project_id.as_deref() == Some(v))
                    && outcome_kind.is_none_or(|k| o.outcome_kind == k)
                    && timestamp_in_range(&o.observed_at, &range)
            })
            .take(limit)
            .collect();
        let count = out.len();
        out.shrink_to_fit();
        Ok(json!({
            "outcomes": out,
            "count": count,
        }))
    }

    /// `POST /api/v1/usage/outcomes` — idempotent outcome ingest.
    pub(crate) fn usage_outcomes_create(
        &self,
        req: &crate::HttpRequest,
    ) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let items = extract_outcome_items(&body)?;
        let mut prepared = Vec::with_capacity(items.len());
        for (idx, item) in items.into_iter().enumerate() {
            let (key, outcome) = parse_outcome_value(item).map_err(|err| {
                ApiError::bad_request(format!(
                    "invalid outcome record at index {idx}: {}",
                    err.message
                ))
            })?;
            prepared.push((key, outcome));
        }

        let reg = self.load_or_new()?;
        if !reg.settings.record_usage_history {
            return Ok(json!({
                "recorded": false,
                "inserted": 0,
                "duplicates": 0,
                "outcomes": [],
            }));
        }

        let mut inserted = 0usize;
        let total = prepared.len();
        for (_, outcome) in &prepared {
            if self
                .usage_store
                .record_outcome(outcome.clone())
                .map_err(map_usage_store_err)?
            {
                inserted += 1;
            }
        }
        let records: Vec<Value> = prepared
            .iter()
            .map(|(key, outcome)| {
                let mut value = serde_json::to_value(outcome).unwrap_or(Value::Null);
                if let Some(obj) = value.as_object_mut() {
                    obj.insert("idempotency_key".into(), json!(key));
                }
                value
            })
            .collect();
        Ok(json!({
            "recorded": true,
            "inserted": inserted,
            "duplicates": total.saturating_sub(inserted),
            "outcomes": records,
        }))
    }

    /// `GET /api/v1/usage/adapter-events` — non-inference lifecycle/tool events.
    pub(crate) fn usage_adapter_events(&self, query: &str) -> Result<Value, ApiError> {
        let mut limit: Option<usize> = None;
        for (key, value) in query_params(query) {
            if value.is_empty() {
                continue;
            }
            match key.as_str() {
                "limit" => {
                    limit = Some(value.parse::<usize>().map_err(|_| {
                        ApiError::bad_request(
                            "query parameter 'limit' must be a non-negative integer",
                        )
                    })?);
                }
                other => {
                    return Err(ApiError::bad_request(format!(
                        "unknown query parameter '{other}'"
                    )));
                }
            }
        }
        let records = self
            .usage_store
            .list_adapter_events(limit.unwrap_or(100).max(1))
            .map_err(map_usage_store_err)?;
        let count = records.len();
        Ok(json!({
            "adapter_events": records,
            "count": count,
        }))
    }

    /// `POST /api/v1/usage/prune` — prune events/snapshots per registry retention
    /// settings. Requires `{"confirm": true}`.
    pub(crate) fn usage_prune(&self, req: &crate::HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let reg = self.load_or_new()?;
        let now = now_rfc3339_utc();
        let retention_days = reg.settings.usage.retention_days;
        let snapshot_retention_days = reg.settings.usage.snapshot_retention_days;
        let policy = RetentionPolicy::new(&now, retention_days, snapshot_retention_days);
        let report = self
            .usage_store
            .prune(&policy)
            .map_err(map_usage_store_err)?;
        let mut value = serde_json::to_value(&report).unwrap_or_else(|_| json!({}));
        if let Some(obj) = value.as_object_mut() {
            obj.insert("total_pruned".into(), json!(report.total_pruned()));
            obj.insert(
                "policy".into(),
                json!({
                    "now": now,
                    "retention_days": retention_days,
                    "snapshot_retention_days": snapshot_retention_days,
                }),
            );
        }
        Ok(value)
    }

    /// `POST /api/v1/usage/opencode-go/poll` — poll the OpenCode Go allowance
    /// usage endpoint once and persist any new snapshots + adapter health.
    pub(crate) fn usage_opencode_go_poll(
        &self,
        req: &crate::HttpRequest,
    ) -> Result<Value, ApiError> {
        let _body = parse_json_body(req)?;
        let reg = self.load_or_new()?;
        if !reg.settings.record_usage_history {
            return Ok(json!({
                "recorded": false,
                "observed_at": now_rfc3339_utc(),
                "snapshots": 0,
                "inserted": 0,
            }));
        }
        let adapter = umr_usage::billing::opencode_go::default_adapter(
            &self.home,
            std::sync::Arc::clone(&self.secrets_backend),
        );
        let observed_at = now_rfc3339_utc();
        let result = adapter.poll_once(self.openrouter_http.as_ref(), &observed_at);
        let inserted = self
            .usage_store
            .insert_allowance_snapshots(result.snapshots.clone())
            .map_err(map_usage_store_err)?;
        self.usage_store
            .upsert_adapter_health(result.health.clone())
            .map_err(map_usage_store_err)?;
        let error_text = result.error.clone().map(|e| e.to_string());
        Ok(json!({
            "recorded": true,
            "observed_at": observed_at,
            "snapshots": result.snapshots.len(),
            "inserted": inserted,
            "health": serde_json::to_value(&result.health).unwrap_or(Value::Null),
            "error": error_text,
        }))
    }

    /// `POST /api/v1/usage/ingest/run` — run one/all registered agent usage
    /// adapters and (unless `dry_run`) record their events in the canonical
    /// ledger.
    ///
    /// Body fields (all optional except `confirm` for writes):
    /// * `adapter`: `"all"` (default) or a registered adapter id.
    /// * `home`: explicit home directory (defaults to `$HOME`/`%USERPROFILE%`).
    /// * `path`: import a specific file/directory instead of scanning `home`.
    /// * `since`: `YYYY-MM-DD` or RFC3339 UTC lower bound on `occurred_at`.
    /// * `limit`: maximum events kept per adapter.
    /// * `dry_run`: parse and report only; never writes (no confirm needed).
    /// * `confirm`: required `true` for non-dry-run writes.
    ///
    /// Settings gates: non-dry-run requires `settings.usage.import_agent_sessions`
    /// (default false = opt-in) and otherwise returns 409; when
    /// `settings.record_usage_history` is false the run still parses and reports
    /// but records nothing (`recorded: false`, inserted/duplicates zero), matching
    /// the master-switch semantics of `/api/v1/usage/events`.
    pub(crate) fn usage_ingest_run(&self, req: &crate::HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        let dry_run = ingest_optional_bool(&body, "dry_run")?.unwrap_or(false);
        if !dry_run {
            require_confirm(&body)?;
        }

        let adapter_raw =
            ingest_optional_string(&body, "adapter")?.unwrap_or_else(|| "all".to_string());
        let adapters: Vec<Box<dyn AgentUsageAdapter>> = if adapter_raw.eq_ignore_ascii_case("all") {
            all_importers()
        } else {
            match importer_for(&adapter_raw) {
                Some(adapter) => vec![adapter],
                None => {
                    return Err(ApiError::bad_request(format!(
                        "unknown adapter '{}'; known adapters: all, {}",
                        adapter_raw,
                        adapter_ids().join(", ")
                    )));
                }
            }
        };
        // Default to the API's configured home ($HOME by default; explicit in
        // tests/embedded use).
        let home = match ingest_optional_string(&body, "home")? {
            Some(raw) => PathBuf::from(raw),
            None => self.home.clone(),
        };
        let path = ingest_optional_string(&body, "path")?.map(PathBuf::from);
        let since = match ingest_optional_string(&body, "since")? {
            Some(raw) => Some(normalize_timestamp("since", &raw, false)?),
            None => None,
        };
        let limit = ingest_optional_limit(&body)?;

        let reg = self.load_or_new()?;
        if !dry_run && !reg.settings.usage.import_agent_sessions {
            return Err(ApiError::new(
                409,
                "import_agent_sessions_disabled",
                "import_agent_sessions is disabled; enable it in Settings or pass dry_run",
            ));
        }
        let recorded = !dry_run && reg.settings.record_usage_history;
        let now = now_rfc3339_utc();
        let mut reports: Vec<IngestAdapterReport> = Vec::with_capacity(adapters.len());
        for adapter in adapters {
            let adapter_id = adapter.adapter_id().to_string();
            let detection = adapter.detect(&home);
            let schema_version = adapter.schema_version().to_string();
            let mut events_parsed = 0usize;
            let mut inserted = 0usize;
            let mut duplicates = 0usize;
            let mut skipped = 0usize;
            let mut malformed = 0usize;
            let mut error: Option<String> = None;

            let import_result = match path.as_deref() {
                Some(path) => import_adapter_from_path(&adapter_id, path).map(|mut batch| {
                    apply_since_limit(&mut batch, since.as_deref(), limit);
                    batch
                }),
                None => adapter.import(&ImportContext {
                    home: home.clone(),
                    since: since.clone(),
                    dry_run,
                    limit,
                }),
            };
            match import_result {
                Ok(batch) => {
                    events_parsed = batch.events.len();
                    malformed = batch
                        .diagnostics
                        .iter()
                        .filter(|d| is_malformed_diagnostic(&d.message))
                        .count()
                        .min(batch.skipped);
                    skipped = batch.skipped.saturating_sub(malformed);
                    if recorded && !batch.events.is_empty() {
                        for chunk in batch.events.chunks(MAX_INGEST_BATCH) {
                            match self.usage_store.ingest(chunk.to_vec()) {
                                Ok(report) => {
                                    inserted += report.inserted;
                                    duplicates += report.duplicates;
                                }
                                Err(err) => {
                                    error = Some(format!("failed to record events: {err}"));
                                    break;
                                }
                            }
                        }
                    }
                }
                Err(err) => {
                    error = Some(err.to_string());
                }
            }

            let health = build_ingest_health(
                &adapter_id,
                &schema_version,
                &now,
                events_parsed,
                malformed,
                &detection,
                error.as_deref(),
            );
            if recorded {
                self.usage_store
                    .upsert_adapter_health(health.clone())
                    .map_err(map_usage_store_err)?;
                if self
                    .usage_store
                    .get_compatibility(&adapter_id)
                    .map_err(map_usage_store_err)?
                    .is_none()
                {
                    let rec = adapter.compatibility();
                    if rec.validate().is_ok() {
                        self.usage_store
                            .upsert_compatibility(rec)
                            .map_err(map_usage_store_err)?;
                    }
                }
            }

            reports.push(IngestAdapterReport {
                adapter_id,
                detection: detection_value(&detection),
                events_parsed,
                inserted,
                duplicates,
                skipped,
                malformed,
                health,
                error,
            });
        }

        let totals = IngestRunTotals::from_reports(&reports);
        Ok(json!({
            "dry_run": dry_run,
            "recorded": recorded,
            "adapters": reports,
            "totals": totals,
        }))
    }

    fn load_analytics_inputs(
        &self,
        request: &AnalyticsRequest,
    ) -> Result<AnalyticsInputs, ApiError> {
        let query = UsageQuery {
            from: request.range.from.clone(),
            to: request.range.to.clone(),
            provider_id: request.filters.provider_id.clone(),
            model_id: request.filters.model_id.clone(),
            agent_id: request.filters.agent_id.clone(),
            project_id: request.filters.project_id.clone(),
            session_id: request.filters.session_id.clone(),
            task_id: request.filters.task_id.clone(),
            limit: 1_000_000,
            ..UsageQuery::default()
        };
        let events = self
            .usage_store
            .query_events(&query)
            .map_err(map_usage_store_err)?
            .into_iter()
            .filter(|e| {
                timestamp_in_range(&e.occurred_at, &request.range)
                    && event_matches_filters(e, &request.filters)
                    && currency_matches(e.currency.as_deref(), request.currency.as_deref())
            })
            .collect();
        let outcomes = self
            .usage_store
            .list_outcomes(1_000_000)
            .map_err(map_usage_store_err)?
            .into_iter()
            .filter(|o| {
                timestamp_in_range(&o.observed_at, &request.range)
                    && outcome_matches_filters(o, &request.filters)
            })
            .collect();
        let fixed_charges = self
            .usage_store
            .list_fixed_charges(request.filters.provider_id.as_deref(), 1_000_000)
            .map_err(map_usage_store_err)?
            .into_iter()
            .filter(|c| {
                fixed_charge_in_range(c, &request.range)
                    && currency_matches(Some(&c.currency), request.currency.as_deref())
            })
            .collect();
        let snapshots = self
            .usage_store
            .list_allowance_snapshots(request.filters.provider_id.as_deref(), None, 10_000)
            .map_err(map_usage_store_err)?;
        Ok(AnalyticsInputs {
            events,
            outcomes,
            fixed_charges,
            snapshots,
        })
    }
}

struct AnalyticsRequest {
    dimension: Dimension,
    period: Period,
    range: DateRange,
    filters: UsageFilters,
    currency: Option<String>,
    /// Optional target currency for opt-in FX conversion of totals.
    convert: Option<String>,
}

struct AnalyticsInputs {
    events: Vec<UsageEvent>,
    outcomes: Vec<OutcomeRecord>,
    fixed_charges: Vec<FixedCharge>,
    snapshots: Vec<AllowanceSnapshot>,
}

#[derive(Debug, Clone, serde::Serialize)]
struct IngestAdapterReport {
    adapter_id: String,
    detection: Value,
    events_parsed: usize,
    inserted: usize,
    duplicates: usize,
    skipped: usize,
    malformed: usize,
    health: AdapterHealth,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
struct IngestRunTotals {
    parsed: usize,
    inserted: usize,
    duplicates: usize,
    skipped: usize,
    malformed: usize,
}

impl IngestRunTotals {
    fn from_reports(reports: &[IngestAdapterReport]) -> Self {
        Self {
            parsed: reports.iter().map(|r| r.events_parsed).sum(),
            inserted: reports.iter().map(|r| r.inserted).sum(),
            duplicates: reports.iter().map(|r| r.duplicates).sum(),
            skipped: reports.iter().map(|r| r.skipped).sum(),
            malformed: reports.iter().map(|r| r.malformed).sum(),
        }
    }
}

fn ingest_optional_string(body: &Value, field: &str) -> Result<Option<String>, ApiError> {
    match body.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        Some(_) => Err(ApiError::bad_request(format!(
            "field '{field}' must be a string"
        ))),
    }
}

fn ingest_optional_bool(body: &Value, field: &str) -> Result<Option<bool>, ApiError> {
    match body.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(v)) => Ok(Some(*v)),
        Some(_) => Err(ApiError::bad_request(format!(
            "field '{field}' must be a boolean"
        ))),
    }
}

fn ingest_optional_limit(body: &Value) -> Result<Option<usize>, ApiError> {
    match body.get("limit") {
        None | Some(Value::Null) => Ok(None),
        Some(value) => {
            let raw = value.as_u64().ok_or_else(|| {
                ApiError::bad_request("field 'limit' must be a non-negative integer")
            })?;
            usize::try_from(raw)
                .map(Some)
                .map_err(|_| ApiError::bad_request("field 'limit' is too large"))
        }
    }
}

fn detection_value(detection: &AdapterDetection) -> Value {
    let status = match detection.status {
        DetectionStatus::Available => "available",
        DetectionStatus::NoData => "no_data",
        DetectionStatus::Unsupported => "unsupported",
        DetectionStatus::Experimental => "experimental",
    };
    json!({
        "status": status,
        "source": detection.source_path,
        "reason": detection.detail,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_ingest_health(
    adapter_id: &str,
    schema_version: &str,
    at: &str,
    events_parsed: usize,
    malformed: usize,
    detection: &AdapterDetection,
    error: Option<&str>,
) -> AdapterHealth {
    let mut health = AdapterHealth::new(adapter_id, schema_version);
    health.last_run = Some(at.to_string());
    health.ok_count = events_parsed as u64;
    health.error_count = malformed as u64 + u64::from(error.is_some());
    health.status = Some(
        if error.is_some() {
            "error"
        } else if malformed > 0 {
            "degraded"
        } else if detection.status == DetectionStatus::NoData && events_parsed == 0 {
            "no_data"
        } else {
            "ok"
        }
        .to_string(),
    );
    health.last_error = error.map(str::to_string).or_else(|| {
        if malformed > 0 {
            Some(format!("{malformed} malformed line(s) skipped"))
        } else {
            None
        }
    });
    health
}

fn import_adapter_from_path(
    adapter_id: &str,
    path: &Path,
) -> Result<ImportBatch, umr_usage::UsageError> {
    match adapter_id {
        "pi" => umr_adapters::usage::pi::import_from_path(path),
        "opencode" => umr_adapters::usage::opencode::import_from_path(path),
        "claude-code" => umr_adapters::usage::claude::import_from_path(path),
        "codex" => umr_adapters::usage::codex::import_from_path(path),
        "gemini-cli" => umr_adapters::usage::gemini::import_from_path(path),
        "aider" => umr_adapters::usage::aider::import_from_path(path),
        "copilot-cli" => umr_adapters::usage::copilot_cli::import_from_path(path),
        "antigravity" => umr_adapters::usage::antigravity::import_from_path(path),
        other => Err(umr_usage::UsageError::Validation(format!(
            "unknown adapter '{other}'"
        ))),
    }
}

fn apply_since_limit(batch: &mut ImportBatch, since: Option<&str>, limit: Option<usize>) {
    if let Some(since_secs) = since.and_then(parse_rfc3339_utc_epoch_secs) {
        batch.events.retain(|event| {
            let at = event
                .usage
                .as_ref()
                .map(|usage| usage.occurred_at.as_str())
                .or(event.occurred_at.as_deref());
            match at.and_then(parse_rfc3339_utc_epoch_secs) {
                Some(secs) => secs >= since_secs,
                None => true,
            }
        });
    }
    if let Some(limit) = limit {
        batch.events.truncate(limit);
    }
}

/// Adapter parsers report malformed lines as line-numbered diagnostics while
/// `ImportBatch.skipped` is the combined skipped+malformed count. Classify the
/// known malformed diagnostic messages so skipped and malformed stay distinct
/// without changing the adapter crate.
fn is_malformed_diagnostic(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    const MARKERS: &[&str] = &[
        "invalid json line skipped",
        "non-object json line skipped",
        "non-object gemini cli session json skipped",
        "invalid or truncated gemini cli session json skipped",
        "gemini cli session missing messages array",
        "missing sessionid and source file name",
        "gemini message tokens is not an object",
        "gemini message missing valid timestamp",
        "hook event missing usable timestamp",
        "token_count event missing valid timestamp",
        "usage entry missing usage object",
        "usage-bearing entry missing valid timestamp",
        "usage-bearing analytics record missing valid timestamp",
        "opencode session table unavailable",
        "opencode message table unavailable",
        "opencode message row has unreadable data json",
        "non-object opencode session row skipped",
        "opencode session row missing id skipped",
        "opencode sessions field is not an array/object",
        "non-object opencode message row skipped",
        "opencode message row missing data object skipped",
        "opencode assistant message missing valid timestamp skipped",
        "opencode assistant message timestamp out of range skipped",
        "opencode messages field is not an array",
        "opencode session totals missing valid timestamp skipped",
        "opencode session totals timestamp out of range skipped",
        "non-object opencode export message skipped",
        "opencode export assistant missing valid timestamp skipped",
        "opencode export assistant timestamp out of range skipped",
        "opencode export messages field is not an array",
    ];
    MARKERS.iter().any(|marker| lower.contains(marker))
}

fn map_usage_store_err(err: UsageStoreError) -> ApiError {
    match err {
        UsageStoreError::Invalid(msg) => ApiError::bad_request(msg),
        UsageStoreError::Serialization(msg) => ApiError::bad_request(msg),
        UsageStoreError::Unsupported(msg) => ApiError::new(501, "not_supported", msg),
        UsageStoreError::Internal(msg) => ApiError::new(500, "store_error", msg),
    }
}

fn parse_analytics_request(query: &str) -> Result<AnalyticsRequest, ApiError> {
    let mut dimension_raw: Option<String> = None;
    let mut period_raw: Option<String> = None;
    let mut range = DateRange::default();
    let mut filters = UsageFilters::default();
    let mut currency: Option<String> = None;
    let mut convert: Option<String> = None;

    for (key, value) in query_params(query) {
        if value.is_empty() {
            continue;
        }
        match key.as_str() {
            "dimension" | "group_by" => {
                if dimension_raw.is_none() {
                    dimension_raw = Some(value);
                }
            }
            "period" => period_raw = Some(value),
            "from" => range.from = Some(normalize_timestamp("from", &value, false)?),
            "to" => range.to = Some(normalize_timestamp("to", &value, true)?),
            "currency" => {
                let normalized = normalize_currency_key(Some(&value));
                if normalized != umr_usage::money::UNSPECIFIED_CURRENCY
                    && !is_valid_currency(&normalized)
                {
                    return Err(ApiError::bad_request(
                        "query parameter 'currency' must be a 3-letter ISO-4217 code",
                    ));
                }
                currency = Some(normalized);
            }
            "convert" => {
                let normalized = normalize_currency_key(Some(&value));
                if normalized == umr_usage::money::UNSPECIFIED_CURRENCY
                    || !is_valid_currency(&normalized)
                {
                    return Err(ApiError::bad_request(
                        "query parameter 'convert' must be a 3-letter ISO-4217 code",
                    ));
                }
                convert = Some(normalized);
            }
            "provider_id" => filters.provider_id = Some(value),
            "model_id" => filters.model_id = Some(value),
            "agent_id" => filters.agent_id = Some(value),
            "project_id" => filters.project_id = Some(value),
            "session_id" => filters.session_id = Some(value),
            "task_id" => filters.task_id = Some(value),
            "agent_instance_id" => filters.agent_instance_id = Some(value),
            "agent_role" => filters.agent_role = Some(value),
            "limit" | "offset" => {
                // Accepted for forward compatibility with UI paging; not used.
                value.parse::<usize>().map_err(|_| {
                    ApiError::bad_request(format!(
                        "query parameter '{key}' must be a non-negative integer"
                    ))
                })?;
            }
            other => {
                return Err(ApiError::bad_request(format!(
                    "unknown query parameter '{other}'"
                )));
            }
        }
    }

    let dimension = match dimension_raw.as_deref() {
        None => Dimension::Overall,
        Some(raw) => parse_dimension(raw)?,
    };
    let period = match period_raw.as_deref() {
        None => Period::Daily,
        Some(raw) => parse_period(raw)?,
    };
    if let (Some(from), Some(to)) = (&range.from, &range.to) {
        if let (Some(f), Some(t)) = (
            parse_rfc3339_utc_epoch_secs(from),
            parse_rfc3339_utc_epoch_secs(to),
        ) {
            if f > t {
                return Err(ApiError::bad_request(
                    "query parameter 'from' must not be after 'to'",
                ));
            }
        }
    }
    Ok(AnalyticsRequest {
        dimension,
        period,
        range,
        filters,
        currency,
        convert,
    })
}

/// Opt-in FX conversion block for totals when `?convert=<CUR>` is requested.
fn fx_conversion_value(
    totals: &umr_usage::money::CurrencyTotals,
    target: &str,
) -> Result<Value, ApiError> {
    let table = umr_usage::fx::FxTable::load_default().map_err(|e| {
        ApiError::bad_request(format!(
            "FX conversion requested but the rate table is unavailable: {e}"
        ))
    })?;
    let conversion = table
        .convert_totals(totals, target)
        .map_err(|e| ApiError::bad_request(format!("FX conversion into '{target}' failed: {e}")))?;
    serde_json::to_value(&conversion)
        .map_err(|e| ApiError::internal(format!("failed to serialize FX conversion: {e}")))
}

/// `GET /api/v1/usage/fx` — show the configured FX rate table (never secrets).
pub(crate) fn usage_fx() -> Result<Value, ApiError> {
    let path = umr_usage::fx::default_fx_rates_path();
    let path_str = path
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    match path.as_deref().map(umr_usage::fx::FxTable::load_from) {
        Some(Ok(table)) => Ok(json!({
            "configured": true,
            "path": path_str,
            "table": table.to_json_value(),
        })),
        Some(Err(err)) => Ok(json!({
            "configured": false,
            "path": path_str,
            "table": Value::Null,
            "error": err.to_string(),
        })),
        None => Ok(json!({
            "configured": false,
            "path": path_str,
            "table": Value::Null,
            "error": "could not resolve a home directory for the FX rate table",
        })),
    }
}

fn parse_dimension(raw: &str) -> Result<Dimension, ApiError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "overall" => Ok(Dimension::Overall),
        "provider" => Ok(Dimension::Provider),
        "model" => Ok(Dimension::Model),
        "agent" => Ok(Dimension::Agent),
        "project" => Ok(Dimension::Project),
        "subagent" | "agent_subagent" | "agent-subagent" => Ok(Dimension::AgentSubagent),
        "session" => Ok(Dimension::Session),
        "task" => Ok(Dimension::Task),
        other => Err(ApiError::bad_request(format!(
            "query parameter 'dimension' must be one of overall, provider, model, agent, project, subagent, session, task; got '{other}'"
        ))),
    }
}

fn parse_period(raw: &str) -> Result<Period, ApiError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "daily" | "day" => Ok(Period::Daily),
        "weekly" | "week" => Ok(Period::Weekly),
        "monthly" | "month" => Ok(Period::Monthly),
        other => Err(ApiError::bad_request(format!(
            "query parameter 'period' must be one of daily, weekly, monthly; got '{other}'"
        ))),
    }
}

fn normalize_timestamp(field: &str, value: &str, end_of_day: bool) -> Result<String, ApiError> {
    let trimmed = value.trim();
    if trimmed.len() == 10 && trimmed.as_bytes()[4] == b'-' && trimmed.as_bytes()[7] == b'-' {
        let candidate = if end_of_day {
            format!("{trimmed}T23:59:59Z")
        } else {
            format!("{trimmed}T00:00:00Z")
        };
        if is_valid_rfc3339_utc(&candidate) {
            return Ok(candidate);
        }
    }
    if is_valid_rfc3339_utc(trimmed) {
        return Ok(trimmed.to_string());
    }
    Err(ApiError::bad_request(format!(
        "query/body field '{field}' must be an RFC3339 UTC timestamp or YYYY-MM-DD"
    )))
}

fn timestamp_in_range(ts: &str, range: &DateRange) -> bool {
    let Some(epoch) = parse_rfc3339_utc_epoch_secs(ts) else {
        return range.from.is_none() && range.to.is_none();
    };
    if let Some(from) = &range.from {
        match parse_rfc3339_utc_epoch_secs(from) {
            Some(bound) if epoch < bound => return false,
            None if ts < from.as_str() => return false,
            _ => {}
        }
    }
    if let Some(to) = &range.to {
        match parse_rfc3339_utc_epoch_secs(to) {
            Some(bound) if epoch > bound => return false,
            None if ts > to.as_str() => return false,
            _ => {}
        }
    }
    true
}

fn matches_opt(filter: &Option<String>, value: &Option<String>) -> bool {
    match filter {
        None => true,
        Some(expected) => value.as_deref() == Some(expected.as_str()),
    }
}

fn event_matches_filters(event: &UsageEvent, filters: &UsageFilters) -> bool {
    matches_opt(&filters.provider_id, &event.provider_id)
        && matches_opt(&filters.model_id, &event.model_id)
        && matches_opt(&filters.agent_id, &event.agent_id)
        && matches_opt(&filters.project_id, &event.project_id)
        && matches_opt(&filters.session_id, &event.session_id)
        && matches_opt(&filters.task_id, &event.task_id)
        && matches_opt(&filters.agent_instance_id, &event.agent_instance_id)
        && matches_opt(&filters.agent_role, &event.agent_role)
}

fn outcome_matches_filters(outcome: &OutcomeRecord, filters: &UsageFilters) -> bool {
    matches_opt(&filters.project_id, &outcome.project_id)
        && matches_opt(&filters.session_id, &outcome.session_id)
        && matches_opt(&filters.task_id, &outcome.task_id)
        && filters.provider_id.is_none()
        && filters.model_id.is_none()
        && filters.agent_id.is_none()
        && filters.agent_instance_id.is_none()
        && filters.agent_role.is_none()
}

fn fixed_charge_in_range(charge: &FixedCharge, range: &DateRange) -> bool {
    if range.from.is_none() && range.to.is_none() {
        return true;
    }
    match (&charge.period_start, &charge.period_end) {
        (Some(start), Some(_)) => timestamp_in_range(start, range),
        _ => timestamp_in_range(&charge.recorded_at, range),
    }
}

fn currency_matches(value: Option<&str>, filter: Option<&str>) -> bool {
    match filter {
        None => true,
        Some(expected) => normalize_currency_key(value) == normalize_currency_key(Some(expected)),
    }
}

fn range_value(range: &DateRange, currency: Option<&str>) -> Value {
    json!({
        "from": range.from,
        "to": range.to,
        "currency": currency,
    })
}

fn filters_value(filters: &UsageFilters) -> Value {
    json!({
        "provider_id": filters.provider_id,
        "model_id": filters.model_id,
        "agent_id": filters.agent_id,
        "project_id": filters.project_id,
        "session_id": filters.session_id,
        "task_id": filters.task_id,
        "agent_instance_id": filters.agent_instance_id,
        "agent_role": filters.agent_role,
    })
}

fn facts_value(facts: &UsageFacts) -> Value {
    let mut value = serde_json::to_value(facts).unwrap_or(Value::Null);
    if let Some(outcomes) = value.get_mut("outcomes").and_then(Value::as_object_mut) {
        let total = outcomes.get("total").and_then(Value::as_u64).unwrap_or(0);
        let completed = outcomes
            .get("task_completed")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let failed = outcomes
            .get("test_failed")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let (completed_value, failed_value) = if total > 0 {
            (json!(completed), json!(failed))
        } else {
            (Value::Null, Value::Null)
        };
        outcomes.insert("completed".into(), completed_value.clone());
        outcomes.insert("completed_tasks".into(), completed_value);
        outcomes.insert("failed".into(), failed_value.clone());
        outcomes.insert("failed_tasks".into(), failed_value);
    }
    value
}

fn inferred_value(inferred: &InferredMetrics) -> Value {
    let mut value = serde_json::to_value(inferred).unwrap_or(Value::Null);
    if let Some(obj) = value.as_object_mut() {
        let cost = obj
            .get("cost_per_completed_task")
            .cloned()
            .unwrap_or(Value::Null);
        let requests = obj
            .get("requests_per_completed_task")
            .cloned()
            .unwrap_or(Value::Null);
        obj.insert("cost_per_task".into(), cost);
        obj.insert("requests_per_task".into(), requests);
    }
    value
}

fn summary_value(summary: &UsageSummary, comparison: Option<&Value>) -> Value {
    let mut value = json!({
        "facts": facts_value(&summary.facts),
        "inferred": inferred_value(&summary.inferred),
        "currency_totals": serde_json::to_value(&summary.currency_totals).unwrap_or(Value::Null),
        "allowance": summary.allowance,
        "provenance": {
            "facts": "measured",
            "inferred": "inferred",
        },
    });
    if let Some(comparison) = comparison {
        if let Some(obj) = value.as_object_mut() {
            obj.insert("comparison".into(), comparison.clone());
        }
    }
    value
}

fn report_value(report: &AggregationReport, comparison: &Value) -> Value {
    let groups: Vec<Value> = report
        .groups
        .iter()
        .map(|group| {
            let group_label = match (&group.key, group.dimension) {
                (Some(key), _) => key.clone(),
                (None, Dimension::Overall) => "overall".to_string(),
                (None, _) => "unspecified".to_string(),
            };
            let periods: Vec<Value> = group
                .periods
                .iter()
                .map(|bucket| {
                    json!({
                        "period": bucket.period,
                        "key": bucket.key,
                        "start": bucket.start,
                        "end": bucket.end,
                        "facts": facts_value(&bucket.facts),
                        "inferred": inferred_value(&bucket.inferred),
                    })
                })
                .collect();
            json!({
                "dimension": group.dimension,
                "key": group.key,
                "group": group_label,
                "label": group_label,
                "facts": facts_value(&group.facts),
                "inferred": inferred_value(&group.inferred),
                "periods": periods,
            })
        })
        .collect();
    json!({
        "dimension": report.dimension,
        "period": report.period,
        "totals": summary_value(&report.totals, None),
        "groups": groups,
        "comparison": comparison,
    })
}

fn is_go_provider(provider_id: &str) -> bool {
    let id = provider_id.trim().to_ascii_lowercase();
    id == "go"
        || id.starts_with("opencode")
        || id.contains("opencode-go")
        || id.ends_with("-go")
        || id.ends_with("_go")
}

fn comparison_value(
    events: &[UsageEvent],
    fixed_charges: &[FixedCharge],
    snapshots: &[AllowanceSnapshot],
) -> Value {
    let report = compare_go_vs_openrouter_with_snapshots(events, fixed_charges, snapshots);
    comparison_report_value(&report)
}

fn comparison_report_value(report: &ComparisonReport) -> Value {
    let mut openrouter = serde_json::to_value(&report.openrouter).unwrap_or(Value::Null);
    let mut opencode_go = serde_json::to_value(&report.opencode_go).unwrap_or(Value::Null);
    if let Some(obj) = openrouter.as_object_mut() {
        obj.insert("requests".into(), json!(report.openrouter.request_count));
    }
    if let Some(obj) = opencode_go.as_object_mut() {
        obj.insert("requests".into(), json!(report.opencode_go.request_count));
        obj.insert(
            "equivalent_list_value".into(),
            serde_json::to_value(&report.opencode_go.estimated_list_value).unwrap_or(Value::Null),
        );
        let latest_go_snapshot = report
            .latest_allowance_snapshots
            .iter()
            .filter(|s| is_go_provider(&s.provider_id))
            .max_by(|a, b| a.observed_at.cmp(&b.observed_at));
        if let Some(snap) = latest_go_snapshot {
            obj.insert("allowance_percent".into(), json!(snap.percent_consumed));
            obj.insert("allowance_window".into(), json!(snap.window.as_str()));
            obj.insert("allowance_resets_at".into(), json!(snap.resets_at));
            obj.insert("allowance_status".into(), json!(snap.status));
        }
    }
    let combined_requests = report
        .openrouter
        .request_count
        .saturating_add(report.opencode_go.request_count);
    let combined = json!({
        "requests": combined_requests,
        "event_count": report.openrouter.event_count + report.opencode_go.event_count,
        "actual_spend": serde_json::to_value(&report.openrouter.actual_spend).unwrap_or(Value::Null),
        "fixed_charges": serde_json::to_value(&report.opencode_go.fixed_charges).unwrap_or(Value::Null),
        "total_spend": serde_json::to_value(&report.total_spend).unwrap_or(Value::Null),
    });
    let warning = if report.warnings.is_empty() {
        Value::Null
    } else {
        json!(report.warnings.join("; "))
    };
    json!({
        "openrouter": openrouter,
        "opencode_go": opencode_go,
        "combined": combined,
        "total_spend": serde_json::to_value(&report.total_spend).unwrap_or(Value::Null),
        "comparable": report.comparable,
        "warnings": report.warnings,
        "warning": warning,
        "mixed_usage_warning": warning,
        "effective_saving": inferred_value(&report.effective_saving),
        "fixed_charges_by_period": report.fixed_charges_by_period,
        "latest_allowance_snapshots": report.latest_allowance_snapshots,
        "no_double_count_note": "Each request belongs to exactly one billing side (Go allowance or OpenRouter PAYG); combined total spend = actual PAYG spend + Go fixed charges per currency; estimates and allowance-equivalent list values are excluded.",
    })
}

fn extract_fixed_charge_item(body: &Value) -> Result<Value, ApiError> {
    if let Some(item) = body.get("fixed_charge").or_else(|| body.get("charge")) {
        if !item.is_object() {
            return Err(ApiError::bad_request(
                "field 'fixed_charge' must be a JSON object",
            ));
        }
        return Ok(item.clone());
    }
    let mut single = body.clone();
    if let Some(obj) = single.as_object_mut() {
        obj.remove("confirm");
    }
    Ok(single)
}

fn required_json_str(obj: &Map<String, Value>, field: &str) -> Result<String, ApiError> {
    match obj.get(field).and_then(Value::as_str) {
        Some(s) if !s.trim().is_empty() => Ok(s.to_string()),
        _ => Err(ApiError::bad_request(format!(
            "missing or empty string field '{field}'"
        ))),
    }
}

fn optional_json_str(obj: &Map<String, Value>, field: &str) -> Result<Option<String>, ApiError> {
    match obj.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(ApiError::bad_request(format!(
            "field '{field}' must be a string"
        ))),
    }
}

fn parse_optional_timestamp(
    value: Option<&Value>,
    field: &str,
    end_of_day: bool,
) -> Result<Option<String>, ApiError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) if s.trim().is_empty() => Ok(None),
        Some(Value::String(s)) => normalize_timestamp(field, s, end_of_day).map(Some),
        Some(_) => Err(ApiError::bad_request(format!(
            "field '{field}' must be an RFC3339 UTC timestamp string or YYYY-MM-DD"
        ))),
    }
}

fn parse_fixed_charge_value(item: Value) -> Result<FixedCharge, ApiError> {
    let obj = item
        .as_object()
        .ok_or_else(|| ApiError::bad_request("fixed charge must be a JSON object"))?;
    let provider_id = required_json_str(obj, "provider_id")?;
    let currency_raw = required_json_str(obj, "currency")?;
    let currency = currency_raw.trim().to_ascii_uppercase();
    if !is_valid_currency(&currency) {
        return Err(ApiError::bad_request(format!(
            "field 'currency' must be a 3-letter ISO-4217 code, got {currency_raw:?}"
        )));
    }
    let amount_raw = obj
        .get("amount_nanos")
        .or_else(|| obj.get("nanos"))
        .ok_or_else(|| ApiError::bad_request("missing integer field 'amount_nanos'"))?;
    let amount_nanos = amount_raw.as_i64().ok_or_else(|| {
        ApiError::bad_request("field 'amount_nanos' must be an integer number of nano-units")
    })?;
    let kind_raw = obj
        .get("charge_kind")
        .or_else(|| obj.get("kind"))
        .and_then(Value::as_str)
        .ok_or_else(|| {
            ApiError::bad_request(
                "missing string field 'charge_kind' (subscription_fixed, credit, refund)",
            )
        })?;
    let charge_kind = ChargeKind::parse_str(kind_raw).ok_or_else(|| {
        ApiError::bad_request(format!(
            "field 'charge_kind' must be one of subscription_fixed, credit, refund; got {kind_raw:?}"
        ))
    })?;
    match charge_kind {
        ChargeKind::SubscriptionFixed if amount_nanos <= 0 => {
            return Err(ApiError::bad_request(
                "field 'amount_nanos' must be positive for subscription_fixed charges",
            ));
        }
        ChargeKind::Credit | ChargeKind::Refund if amount_nanos == 0 => {
            return Err(ApiError::bad_request(
                "field 'amount_nanos' must be non-zero for credit/refund charges",
            ));
        }
        _ => {}
    }
    let period_start = parse_optional_timestamp(obj.get("period_start"), "period_start", false)?;
    let period_end = parse_optional_timestamp(obj.get("period_end"), "period_end", true)?;
    if let (Some(start), Some(end)) = (&period_start, &period_end) {
        if let (Some(s), Some(e)) = (
            parse_rfc3339_utc_epoch_secs(start),
            parse_rfc3339_utc_epoch_secs(end),
        ) {
            if s > e {
                return Err(ApiError::bad_request(
                    "field 'period_start' must not be after 'period_end'",
                ));
            }
        }
    }
    let recorded_at = match obj.get("recorded_at") {
        None | Some(Value::Null) => now_rfc3339_utc(),
        Some(Value::String(s)) if s.trim().is_empty() => now_rfc3339_utc(),
        Some(Value::String(s)) => normalize_timestamp("recorded_at", s, false)?,
        Some(_) => {
            return Err(ApiError::bad_request(
                "field 'recorded_at' must be an RFC3339 UTC timestamp string",
            ));
        }
    };
    let id = optional_json_str(obj, "id")?.unwrap_or_default();
    let idempotency_key = optional_json_str(obj, "idempotency_key")?;
    let source = optional_json_str(obj, "source")?;
    let notes = optional_json_str(obj, "notes")?;
    let raw_source_json = obj.get("raw_source_json").filter(|v| !v.is_null()).cloned();
    let charge = FixedCharge {
        id,
        idempotency_key,
        provider_id,
        period_start,
        period_end,
        amount_nanos,
        currency,
        charge_kind,
        source,
        recorded_at,
        notes,
        raw_source_json,
    };
    charge.validate().map_err(ApiError::bad_request)?;
    Ok(charge)
}

fn extract_outcome_items(body: &Value) -> Result<Vec<Value>, ApiError> {
    if let Some(outcomes) = body.get("outcomes") {
        let arr = outcomes.as_array().ok_or_else(|| {
            ApiError::bad_request("field 'outcomes' must be a JSON array of outcome objects")
        })?;
        if arr.is_empty() {
            return Err(ApiError::bad_request("field 'outcomes' must not be empty"));
        }
        if arr.len() > MAX_INGEST_BATCH {
            return Err(ApiError::bad_request(format!(
                "outcome batch exceeds maximum of {MAX_INGEST_BATCH} records"
            )));
        }
        return Ok(arr.clone());
    }
    if let Some(outcome) = body.get("outcome") {
        if !outcome.is_object() {
            return Err(ApiError::bad_request(
                "field 'outcome' must be a JSON object",
            ));
        }
        return Ok(vec![outcome.clone()]);
    }
    let mut single = body.clone();
    if let Some(obj) = single.as_object_mut() {
        obj.remove("confirm");
    }
    Ok(vec![single])
}

fn parse_outcome_value(mut item: Value) -> Result<(String, OutcomeRecord), ApiError> {
    let obj = item
        .as_object_mut()
        .ok_or_else(|| ApiError::bad_request("outcome record must be a JSON object"))?;
    if obj.get("source").map(Value::is_null).unwrap_or(true) {
        obj.insert("source".into(), json!("manual"));
    }
    if obj.get("observed_at").map(Value::is_null).unwrap_or(true) {
        obj.insert("observed_at".into(), json!(now_rfc3339_utc()));
    }
    if !obj.contains_key("outcome_kind") {
        if let Some(kind) = obj.remove("kind") {
            obj.insert("outcome_kind".into(), kind);
        }
    }
    let outcome: OutcomeRecord = serde_json::from_value(item)
        .map_err(|e| ApiError::bad_request(format!("malformed outcome record: {e}")))?;
    prepare_outcome_record(outcome).map_err(|e| ApiError::bad_request(e.to_string()))
}

fn extract_event_items(body: &Value) -> Result<Vec<Value>, ApiError> {
    if let Some(events) = body.get("events") {
        let arr = events.as_array().ok_or_else(|| {
            ApiError::bad_request("field 'events' must be a JSON array of event objects")
        })?;
        if arr.is_empty() {
            return Err(ApiError::bad_request("field 'events' must not be empty"));
        }
        if arr.len() > MAX_INGEST_BATCH {
            return Err(ApiError::bad_request(format!(
                "usage batch exceeds maximum of {MAX_INGEST_BATCH} events"
            )));
        }
        return Ok(arr.clone());
    }
    if let Some(event) = body.get("event") {
        if !event.is_object() {
            return Err(ApiError::bad_request("field 'event' must be a JSON object"));
        }
        return Ok(vec![event.clone()]);
    }
    let mut single = body.clone();
    if let Some(obj) = single.as_object_mut() {
        obj.remove("confirm");
    }
    Ok(vec![single])
}

fn parse_event_batch(items: Vec<Value>) -> Result<Vec<IntegrationEvent>, ApiError> {
    if items.is_empty() {
        return Err(ApiError::bad_request("usage batch must not be empty"));
    }
    if items.len() > MAX_INGEST_BATCH {
        return Err(ApiError::bad_request(format!(
            "usage batch exceeds maximum of {MAX_INGEST_BATCH} events"
        )));
    }
    let mut out = Vec::with_capacity(items.len());
    for (idx, item) in items.into_iter().enumerate() {
        out.push(parse_event_item(item).map_err(|msg| {
            ApiError::bad_request(format!("invalid usage event at index {idx}: {msg}"))
        })?);
    }
    Ok(out)
}

fn parse_event_item(item: Value) -> Result<IntegrationEvent, String> {
    if !item.is_object() {
        return Err("event must be a JSON object".to_string());
    }
    let is_envelope = item.get("usage").is_some()
        || item.get("event_kind").is_some()
        || item.get("payload").is_some();
    if is_envelope {
        let env: IntegrationEvent = serde_json::from_value(item)
            .map_err(|e| format!("malformed integration event envelope: {e}"))?;
        return Ok(env);
    }
    let ev: UsageEvent =
        serde_json::from_value(item).map_err(|e| format!("malformed usage event: {e}"))?;
    let adapter_id = if ev.adapter_id.trim().is_empty() {
        "manual".to_string()
    } else {
        ev.adapter_id.clone()
    };
    let schema = ev
        .adapter_schema_version
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "1".to_string());
    Ok(IntegrationEvent {
        adapter_id,
        adapter_schema_version: schema,
        idempotency_key: ev.idempotency_key.clone(),
        occurred_at: Some(ev.occurred_at.clone()),
        event_kind: IntegrationEventKind::Inference,
        usage: Some(ev),
        payload: None,
    })
}

fn parse_usage_query(query: &str) -> Result<UsageQuery, ApiError> {
    let mut q = UsageQuery::default();
    for (key, value) in query_params(query) {
        if value.is_empty() {
            continue;
        }
        match key.as_str() {
            "day" => {
                q.day = Some(value);
            }
            "from" => {
                if !is_valid_rfc3339_utc(&value) {
                    return Err(ApiError::bad_request(
                        "query parameter 'from' must be an RFC3339 UTC timestamp",
                    ));
                }
                q.from = Some(value);
            }
            "to" => {
                if !is_valid_rfc3339_utc(&value) {
                    return Err(ApiError::bad_request(
                        "query parameter 'to' must be an RFC3339 UTC timestamp",
                    ));
                }
                q.to = Some(value);
            }
            "provider_id" => q.provider_id = Some(value),
            "model_id" => q.model_id = Some(value),
            "agent_id" => q.agent_id = Some(value),
            "project_id" => q.project_id = Some(value),
            "session_id" => q.session_id = Some(value),
            "parent_session_id" => q.parent_session_id = Some(value),
            "task_id" => q.task_id = Some(value),
            "source" => q.source = Some(value),
            "billing_source" => {
                if BillingSource::parse_str(&value).is_none() {
                    return Err(ApiError::bad_request(
                        "query parameter 'billing_source' is not a recognised billing source",
                    ));
                }
                q.billing_source = Some(value);
            }
            "limit" => {
                q.limit = value.parse::<usize>().map_err(|_| {
                    ApiError::bad_request("query parameter 'limit' must be a non-negative integer")
                })?;
            }
            "offset" => {
                q.offset = value.parse::<usize>().map_err(|_| {
                    ApiError::bad_request("query parameter 'offset' must be a non-negative integer")
                })?;
            }
            other => {
                return Err(ApiError::bad_request(format!(
                    "unknown query parameter '{other}'"
                )));
            }
        }
    }
    Ok(q)
}

// ---------------------------------------------------------------------------
// OpenRouter routes: /api/v1/usage/openrouter/*
// ---------------------------------------------------------------------------

impl Api {
    fn openrouter_client(&self) -> OpenRouterClient {
        OpenRouterClient::new(self.openrouter_http.clone())
    }

    fn openrouter_current_connection(
        &self,
    ) -> Result<Option<umr_usage::openrouter::OpenRouterConnection>, ApiError> {
        let connections = self
            .usage_store
            .list_openrouter_connections()
            .map_err(map_usage_store_err)?;
        Ok(connections.into_iter().last())
    }

    fn openrouter_credential_for(
        &self,
        endpoint: OpenRouterEndpoint,
    ) -> Result<OpenRouterCredential, ApiError> {
        let connection = self.openrouter_current_connection()?.ok_or_else(|| {
            ApiError::new(
                409,
                "openrouter_not_configured",
                "OpenRouter connection is not configured; connect with a SecretRef first",
            )
        })?;
        let client = self.openrouter_client();
        let service = OpenRouterConnectionService::new(
            &client,
            self.usage_store.as_ref(),
            self.secrets_backend.clone(),
        );
        let credential = service
            .credential_for_connection(&connection.id)
            .map_err(map_openrouter_service_err)?;
        let kind = OpenRouterKeyKind::parse_str(&connection.auth_kind)
            .unwrap_or(OpenRouterKeyKind::Unknown);
        if !endpoint.accepts_kind(kind) {
            let message = if endpoint.requires_management_key() {
                "OpenRouter management key required for this endpoint (connect a management key)"
            } else {
                "OpenRouter inference key required for this endpoint; management keys are never used for inference calls"
            };
            return Err(ApiError::new(403, "insufficient_scope", message));
        }
        Ok(credential)
    }

    /// Dispatch `/api/v1/usage/openrouter/*` subpaths (registered in `lib.rs`).
    pub(crate) fn usage_openrouter_route(
        &self,
        method: &str,
        sub: &str,
        query: &str,
        req: &crate::HttpRequest,
    ) -> Result<Value, ApiError> {
        match sub {
            "status" | "connection" if method == "GET" => self.openrouter_status(),
            "connection" if method == "PUT" => self.openrouter_connection_upsert(req),
            "connection" if method == "DELETE" => self.openrouter_revoke(req),
            "connect" if method == "POST" => self.openrouter_connection_upsert(req),
            "rotate" if method == "POST" => self.openrouter_rotate(req),
            "revoke" if method == "POST" => self.openrouter_revoke(req),
            "generation" if method == "GET" => self.openrouter_generation(query),
            "generation/lookup" if method == "POST" => self.openrouter_generation_lookup(req),
            "activity" if method == "GET" => self.openrouter_activity(query),
            "activity/sync" | "sync-activity" if method == "POST" => {
                self.openrouter_activity_sync(req)
            }
            "credits" if method == "GET" => self.openrouter_credits(query),
            "credits/sync" if method == "POST" => self.openrouter_credits_sync(req),
            "purchases" if method == "GET" => self.openrouter_purchases(query),
            "purchases" if method == "POST" => self.openrouter_purchases_create(req),
            "reconciliation" | "reconcile" if method == "GET" => {
                self.openrouter_reconciliation(query)
            }
            "analytics/meta" if method == "GET" => self.openrouter_analytics_meta(),
            "analytics/query" if method == "POST" => self.openrouter_analytics_query(req),
            "status" | "connection" | "connect" | "rotate" | "revoke" | "generation"
            | "generation/lookup" | "activity" | "activity/sync" | "sync-activity" | "credits"
            | "credits/sync" | "purchases" | "reconciliation" | "reconcile" | "analytics/meta"
            | "analytics/query" => Err(method_not_allowed_for_sub(sub, method)),
            _ => Err(ApiError::not_found(format!(
                "not found: /api/v1/usage/openrouter/{sub}"
            ))),
        }
    }

    fn openrouter_status(&self) -> Result<Value, ApiError> {
        match self.openrouter_current_connection()? {
            None => Ok(openrouter_unconfigured_value()),
            Some(connection) => {
                let client = self.openrouter_client();
                let service = OpenRouterConnectionService::new(
                    &client,
                    self.usage_store.as_ref(),
                    self.secrets_backend.clone(),
                );
                let report = service
                    .status(&connection.id)
                    .map_err(map_openrouter_service_err)?;
                Ok(openrouter_status_value(&report))
            }
        }
    }

    fn openrouter_connection_upsert(&self, req: &crate::HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let rotate_flag = ingest_optional_bool(&body, "rotate")?.unwrap_or(false);
        if rotate_flag {
            return self.openrouter_rotate_body(&body);
        }
        let secret_ref = openrouter_required_secret_ref(&body)?;
        let kind = openrouter_kind_field(&body)?.unwrap_or_else(|| "inference".to_string());
        let validate = ingest_optional_bool(&body, "validate")?.unwrap_or(true);
        let scopes = openrouter_optional_string_array(&body, "scopes")?;
        let label = ingest_optional_string(&body, "label")?;
        let existing = self.openrouter_current_connection()?;
        let request = OpenRouterConnectRequest {
            id: existing.as_ref().map(|c| c.id.clone()),
            label,
            secret_ref,
            auth_kind: kind,
            scopes,
            validate,
        };
        let client = self.openrouter_client();
        let service = OpenRouterConnectionService::new(
            &client,
            self.usage_store.as_ref(),
            self.secrets_backend.clone(),
        );
        let now = now_rfc3339_utc();
        let report = service
            .connect(&request, &now)
            .map_err(map_openrouter_service_err)?;
        Ok(openrouter_status_value(&report))
    }

    fn openrouter_rotate(&self, req: &crate::HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        self.openrouter_rotate_body(&body)
    }

    fn openrouter_rotate_body(&self, body: &Value) -> Result<Value, ApiError> {
        let secret_ref = openrouter_required_secret_ref(body)?;
        let requested_kind = openrouter_kind_field(body)?;
        let connection = self.openrouter_current_connection()?.ok_or_else(|| {
            ApiError::new(
                404,
                "not_found_error",
                "no OpenRouter connection configured; connect before rotating",
            )
        })?;
        let client = self.openrouter_client();
        let service = OpenRouterConnectionService::new(
            &client,
            self.usage_store.as_ref(),
            self.secrets_backend.clone(),
        );
        let now = now_rfc3339_utc();
        if requested_kind
            .as_deref()
            .is_some_and(|k| k != connection.auth_kind)
        {
            if connection.status == "revoked" {
                return Err(map_openrouter_service_err(OpenRouterServiceError::Revoked));
            }
            let kind = requested_kind.unwrap_or_else(|| "inference".to_string());
            let scopes = connection
                .scopes_json
                .as_ref()
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let request = OpenRouterConnectRequest {
                id: Some(connection.id.clone()),
                label: connection.label.clone(),
                secret_ref,
                auth_kind: kind,
                scopes,
                validate: true,
            };
            service
                .connect(&request, &now)
                .map_err(map_openrouter_service_err)?;
            let mut updated = self
                .usage_store
                .get_openrouter_connection(&connection.id)
                .map_err(map_usage_store_err)?
                .ok_or_else(|| {
                    ApiError::new(404, "not_found_error", "OpenRouter connection disappeared")
                })?;
            updated.rotated_at = Some(now);
            self.usage_store
                .upsert_openrouter_connection(updated)
                .map_err(map_usage_store_err)?;
            let report = service
                .status(&connection.id)
                .map_err(map_openrouter_service_err)?;
            return Ok(openrouter_status_value(&report));
        }
        let report = service
            .rotate(&connection.id, &secret_ref, &now)
            .map_err(map_openrouter_service_err)?;
        let mut value = openrouter_status_value(&report);
        if let Some(obj) = value.as_object_mut() {
            obj.insert("rotated".into(), Value::Bool(true));
        }
        Ok(value)
    }

    fn openrouter_revoke(&self, req: &crate::HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let connection = self.openrouter_current_connection()?.ok_or_else(|| {
            ApiError::new(
                404,
                "not_found_error",
                "no OpenRouter connection configured; nothing to revoke",
            )
        })?;
        let client = self.openrouter_client();
        let service = OpenRouterConnectionService::new(
            &client,
            self.usage_store.as_ref(),
            self.secrets_backend.clone(),
        );
        let now = now_rfc3339_utc();
        let report = service
            .revoke(&connection.id, &now)
            .map_err(map_openrouter_service_err)?;
        let mut value = openrouter_status_value(&report);
        if let Some(obj) = value.as_object_mut() {
            obj.insert(
                "note".into(),
                json!("connection revoked locally; no OpenRouter-side key was disabled or deleted automatically"),
            );
        }
        Ok(value)
    }

    fn openrouter_generation(&self, query: &str) -> Result<Value, ApiError> {
        let mut generation_id: Option<String> = None;
        for (key, value) in query_params(query) {
            if value.is_empty() {
                continue;
            }
            match key.as_str() {
                "id" | "generation_id" => generation_id = Some(value),
                other => {
                    return Err(ApiError::bad_request(format!(
                        "unknown query parameter '{other}'"
                    )));
                }
            }
        }
        let id = generation_id
            .ok_or_else(|| ApiError::bad_request("missing query parameter 'id' (generation id)"))?;
        validate_openrouter_generation_id(&id)?;
        let credential = self.openrouter_credential_for(OpenRouterEndpoint::Generation)?;
        let client = self.openrouter_client();
        let generation = client
            .get_generation(&credential, &id)
            .map_err(map_openrouter_api_err)?;
        Ok(json!({
            "generation_id": id,
            "generation": openrouter_generation_value(&generation),
            "read_only": true,
        }))
    }

    fn openrouter_generation_lookup(&self, req: &crate::HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        let generation_id = ingest_optional_string(&body, "generation_id")?
            .or(ingest_optional_string(&body, "id")?)
            .ok_or_else(|| ApiError::bad_request("missing string field 'generation_id'"))?;
        validate_openrouter_generation_id(&generation_id)?;
        let enrich = ingest_optional_bool(&body, "enrich")?.unwrap_or(true);
        let credential = self.openrouter_credential_for(OpenRouterEndpoint::Generation)?;
        let client = self.openrouter_client();
        let now = now_rfc3339_utc();
        if !enrich {
            let generation = client
                .get_generation(&credential, &generation_id)
                .map_err(map_openrouter_api_err)?;
            return Ok(json!({
                "dry_run": true,
                "enriched": false,
                "generation_id": generation_id,
                "generation": openrouter_generation_value(&generation),
            }));
        }
        require_confirm(&body)?;
        let backfill = OpenRouterGenerationBackfill::new(&client, self.usage_store.as_ref());
        let report = backfill
            .lookup_and_apply(&credential, &generation_id, &now)
            .map_err(map_openrouter_service_err)?;
        let report_value = serde_json::to_value(&report).unwrap_or_else(|_| json!({}));
        let mut value = report_value.clone();
        if let Some(obj) = value.as_object_mut() {
            obj.insert("dry_run".into(), Value::Bool(false));
            obj.insert(
                "enriched".into(),
                Value::Bool(report.enriched_event || report.created_event),
            );
            obj.insert("report".into(), report_value);
        }
        Ok(value)
    }

    fn openrouter_activity(&self, query: &str) -> Result<Value, ApiError> {
        let mut q = OpenRouterAggregateQuery::default();
        for (key, value) in query_params(query) {
            if value.is_empty() {
                continue;
            }
            match key.as_str() {
                "from" | "date_from" => {
                    q.date_from = Some(openrouter_date_only("from", &value)?);
                }
                "to" | "date_to" => {
                    q.date_to = Some(openrouter_date_only("to", &value)?);
                }
                "date" | "activity_date" => {
                    q.activity_date = Some(openrouter_date_only("date", &value)?);
                }
                "model" => q.model = Some(value),
                "model_permaslug" => q.model_permaslug = Some(value),
                "provider_name" | "provider" => q.provider_name = Some(value),
                "workspace_id" => q.workspace_id = Some(value),
                "limit" => {
                    q.limit = value.parse::<usize>().map_err(|_| {
                        ApiError::bad_request(
                            "query parameter 'limit' must be a non-negative integer",
                        )
                    })?;
                }
                "offset" => {
                    q.offset = value.parse::<usize>().map_err(|_| {
                        ApiError::bad_request(
                            "query parameter 'offset' must be a non-negative integer",
                        )
                    })?;
                }
                other => {
                    return Err(ApiError::bad_request(format!(
                        "unknown query parameter '{other}'"
                    )));
                }
            }
        }
        if q.limit == 0 {
            q.limit = 100;
        }
        let rows = self
            .usage_store
            .query_activity_aggregates(&q)
            .map_err(map_usage_store_err)?;
        let count = rows.len();
        Ok(json!({
            "rows": rows,
            "aggregates": rows,
            "count": count,
            "is_aggregate_only": true,
            "note": "Provider aggregates only (is_aggregate=1) — never individual request rows.",
        }))
    }

    fn openrouter_activity_sync(&self, req: &crate::HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let from = ingest_optional_string(&body, "from")?;
        let to = ingest_optional_string(&body, "to")?;
        let days = match body.get("days") {
            None | Some(Value::Null) => None,
            Some(value) => Some(
                value
                    .as_u64()
                    .ok_or_else(|| {
                        ApiError::bad_request("field 'days' must be a non-negative integer")
                    })
                    .and_then(|n| {
                        usize::try_from(n)
                            .map_err(|_| ApiError::bad_request("field 'days' is too large"))
                    })?,
            ),
        };
        let options = ActivityImportOptions {
            record_usage_history: self.load_or_new()?.settings.record_usage_history,
            api_key_hash: ingest_optional_string(&body, "api_key_hash")?,
            user_id: ingest_optional_string(&body, "user_id")?,
            group_by_workspace: ingest_optional_bool(&body, "group_by_workspace")?.unwrap_or(false),
            workspace_id: ingest_optional_string(&body, "workspace_id")?,
        };
        let credential = self.openrouter_credential_for(OpenRouterEndpoint::Activity)?;
        let client = self.openrouter_client();
        let importer = OpenRouterActivityImporter::new(&client, self.usage_store.as_ref());
        let now = now_rfc3339_utc();
        let report = match (from.as_deref(), to.as_deref()) {
            (Some(from), Some(to)) => importer.sync_range(&credential, from, to, &options, &now),
            (Some(from), None) => importer.sync_range(&credential, from, from, &options, &now),
            (None, Some(to)) => importer.sync_range(&credential, to, to, &options, &now),
            (None, None) => match days {
                Some(days) => importer.sync_last_completed_days(&credential, days, &options, &now),
                None => importer.sync_last_completed_days(
                    &credential,
                    DEFAULT_INCREMENTAL_DAYS,
                    &options,
                    &now,
                ),
            },
        }
        .map_err(map_openrouter_service_err)?;
        let mut value = serde_json::to_value(&report).unwrap_or_else(|_| json!({}));
        if let Some(obj) = value.as_object_mut() {
            let range = json!({
                "from": report.requested_from,
                "to": report.requested_to,
            });
            obj.insert("range".into(), range.clone());
            obj.insert("date_range".into(), range);
            obj.insert(
                "outside_window".into(),
                serde_json::to_value(&report.outside_window_dates).unwrap_or(Value::Null),
            );
            obj.insert("is_aggregate_only".into(), Value::Bool(true));
        }
        Ok(value)
    }

    fn openrouter_credits(&self, query: &str) -> Result<Value, ApiError> {
        let mut limit = 50usize;
        for (key, value) in query_params(query) {
            if value.is_empty() {
                continue;
            }
            match key.as_str() {
                "limit" => {
                    limit = value.parse::<usize>().map_err(|_| {
                        ApiError::bad_request(
                            "query parameter 'limit' must be a non-negative integer",
                        )
                    })?;
                }
                other => {
                    return Err(ApiError::bad_request(format!(
                        "unknown query parameter '{other}'"
                    )));
                }
            }
        }
        let snapshots = self
            .usage_store
            .list_credits_snapshots(limit.max(1))
            .map_err(map_usage_store_err)?;
        let latest = self
            .usage_store
            .latest_credits_snapshot()
            .map_err(map_usage_store_err)?;
        let count = snapshots.len();
        Ok(json!({
            "snapshots": snapshots,
            "latest": latest,
            "count": count,
            "snapshot_count": count,
            "has_grants": latest.as_ref().is_some_and(|s| s.grant_credits_nanos.is_some() || s.grant_usage_nanos.is_some()),
            "lifetime_caveat": "GET /credits returns lifetime account totals (no period dimension); grant fields are active-only and remaining balance is a snapshot asset, not an expense.",
            "currencies_never_mixed": true,
        }))
    }

    fn openrouter_credits_sync(&self, req: &crate::HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let key_hash = ingest_optional_string(&body, "key_hash")?;
        let credential = self.openrouter_credential_for(OpenRouterEndpoint::Credits)?;
        let client = self.openrouter_client();
        let service = OpenRouterCreditsService::new(&client, self.usage_store.as_ref());
        let now = now_rfc3339_utc();
        let (credits, key) = service
            .capture_all(&credential, key_hash.as_deref(), &now)
            .map_err(map_openrouter_service_err)?;
        let credits_value = serde_json::to_value(&credits).unwrap_or_else(|_| json!({}));
        let mut value = credits_value.clone();
        if let Some(obj) = value.as_object_mut() {
            obj.insert(
                "key".into(),
                serde_json::to_value(&key).unwrap_or(Value::Null),
            );
            obj.insert("credits".into(), credits_value);
        }
        Ok(value)
    }

    fn openrouter_purchases(&self, query: &str) -> Result<Value, ApiError> {
        let mut from: Option<String> = None;
        let mut to: Option<String> = None;
        for (key, value) in query_params(query) {
            if value.is_empty() {
                continue;
            }
            match key.as_str() {
                "from" => from = Some(normalize_timestamp("from", &value, false)?),
                "to" => to = Some(normalize_timestamp("to", &value, true)?),
                other => {
                    return Err(ApiError::bad_request(format!(
                        "unknown query parameter '{other}'"
                    )));
                }
            }
        }
        let service = OpenRouterPurchaseService::new(self.usage_store.as_ref());
        let purchases = service
            .list_purchases(from.as_deref(), to.as_deref())
            .map_err(map_openrouter_service_err)?;
        let count = purchases.len();
        Ok(json!({
            "purchases": purchases,
            "rows": purchases,
            "count": count,
        }))
    }

    fn openrouter_purchases_create(&self, req: &crate::HttpRequest) -> Result<Value, ApiError> {
        let body = parse_json_body(req)?;
        require_confirm(&body)?;
        let purchased_raw = openrouter_body_string(&body, &["purchased_at", "period", "date"])?
            .ok_or_else(|| ApiError::bad_request("missing string field 'purchased_at'"))?;
        let purchased_at = normalize_timestamp("purchased_at", &purchased_raw, false)?;
        let credit_amount_nanos = openrouter_money_nanos_field(
            &body,
            &["credit_amount_nanos", "amount_nanos"],
            &["credit_amount", "amount"],
        )?
        .ok_or_else(|| {
            ApiError::bad_request(
                "missing integer field 'credit_amount_nanos' (or major-unit 'credit_amount')",
            )
        })?;
        if credit_amount_nanos <= 0 {
            return Err(ApiError::bad_request(
                "credit_amount_nanos must be greater than zero",
            ));
        }
        let platform_fee_nanos = openrouter_optional_money_nanos_field(
            &body,
            &["platform_fee_nanos", "fee_nanos"],
            &["platform_fee", "fee"],
        )?;
        if platform_fee_nanos.is_some_and(|v| v < 0) {
            return Err(ApiError::bad_request(
                "platform_fee_nanos must be non-negative",
            ));
        }
        let total_charged_nanos = openrouter_optional_money_nanos_field(
            &body,
            &["total_charged_nanos", "charged_nanos"],
            &["total_charged", "charged"],
        )?;
        if total_charged_nanos.is_some_and(|v| v < 0) {
            return Err(ApiError::bad_request(
                "total_charged_nanos must be non-negative",
            ));
        }
        let currency = openrouter_body_string(&body, &["currency"])?
            .ok_or_else(|| ApiError::bad_request("missing string field 'currency'"))?;
        if currency.is_empty() {
            return Err(ApiError::bad_request("currency must not be empty"));
        }
        let source_raw = openrouter_body_string(&body, &["source", "kind"])?
            .unwrap_or_else(|| "manual".to_string());
        let source = match source_raw.trim().to_ascii_lowercase().as_str() {
            "manual" | "" => "manual".to_string(),
            "csv" => "csv".to_string(),
            "mpp" | "mpp_purchase" => "mpp_purchase".to_string(),
            _ => {
                return Err(ApiError::bad_request(
                    "field 'source'/'kind' must be one of: manual, csv, mpp_purchase",
                ));
            }
        };
        let external_id = ingest_optional_string(&body, "external_id")?;
        let notes = openrouter_body_string(&body, &["notes", "note", "memo"])?;
        let idempotency_key = ingest_optional_string(&body, "idempotency_key")?;
        let recorded_at = match ingest_optional_string(&body, "recorded_at")? {
            Some(raw) => normalize_timestamp("recorded_at", &raw, false)?,
            None => now_rfc3339_utc(),
        };
        let now = now_rfc3339_utc();
        let purchase = OpenRouterCreditPurchase {
            id: String::new(),
            idempotency_key,
            external_id,
            purchased_at,
            credit_amount_nanos,
            platform_fee_nanos,
            total_charged_nanos,
            currency,
            source,
            notes,
            raw_source_json: None,
            recorded_at,
        };
        let service = OpenRouterPurchaseService::new(self.usage_store.as_ref());
        let report = service
            .record_purchase(purchase, &now)
            .map_err(map_openrouter_service_err)?;
        let mut value = serde_json::to_value(&report).unwrap_or_else(|_| json!({}));
        if let Some(obj) = value.as_object_mut() {
            obj.insert("recorded".into(), Value::Bool(true));
            obj.insert("confirm".into(), Value::Bool(true));
        }
        Ok(value)
    }

    fn openrouter_reconciliation(&self, query: &str) -> Result<Value, ApiError> {
        let mut from: Option<String> = None;
        let mut to: Option<String> = None;
        let mut currency_filter: Option<String> = None;
        let mut period: Option<String> = None;
        for (key, value) in query_params(query) {
            if value.is_empty() {
                continue;
            }
            match key.as_str() {
                "from" => {
                    let normalized = normalize_timestamp("from", &value, false)?;
                    from = Some(normalized[..10].to_string());
                }
                "to" => {
                    let normalized = normalize_timestamp("to", &value, true)?;
                    to = Some(normalized[..10].to_string());
                }
                "currency" => {
                    let normalized = normalize_currency_key(Some(&value));
                    if normalized != umr_usage::money::UNSPECIFIED_CURRENCY
                        && !is_valid_currency(&normalized)
                    {
                        return Err(ApiError::bad_request(
                            "query parameter 'currency' must be a 3-letter ISO-4217 code",
                        ));
                    }
                    currency_filter = Some(normalized);
                }
                "period" => {
                    let p = value.trim().to_ascii_lowercase();
                    if !matches!(
                        p.as_str(),
                        "daily" | "day" | "weekly" | "week" | "monthly" | "month" | "range" | "all"
                    ) {
                        return Err(ApiError::bad_request(
                            "query parameter 'period' must be one of daily, weekly, monthly, all",
                        ));
                    }
                    period = Some(p);
                }
                other => {
                    return Err(ApiError::bad_request(format!(
                        "unknown query parameter '{other}'"
                    )));
                }
            }
        }
        let request = ReconciliationRequest::for_range(from.as_deref(), to.as_deref());
        let now = now_rfc3339_utc();
        let report = OpenRouterReconciliation::new(self.usage_store.as_ref())
            .reconcile(&request, &now)
            .map_err(map_openrouter_service_err)?;
        let mut value = serde_json::to_value(&report).unwrap_or_else(|_| json!({}));
        openrouter_augment_reconciliation(&mut value, &report);
        if let Some(obj) = value.as_object_mut() {
            if let Some(currency) = &currency_filter {
                obj.insert("currency_filter".into(), json!(currency));
                if let Some(discrepancies) =
                    obj.get_mut("discrepancies").and_then(Value::as_array_mut)
                {
                    discrepancies.retain(|d| {
                        d.get("amount")
                            .and_then(|a| a.get("currency"))
                            .and_then(Value::as_str)
                            .is_some_and(|c| c.eq_ignore_ascii_case(currency))
                    });
                }
            }
            if let Some(period) = &period {
                obj.insert("period".into(), json!(period));
            }
        }
        Ok(value)
    }

    fn openrouter_analytics_meta(&self) -> Result<Value, ApiError> {
        let credential = self.openrouter_credential_for(OpenRouterEndpoint::AnalyticsMeta)?;
        let now = now_rfc3339_utc();
        if let Some(cached) = openrouter_cached_meta(self, &now) {
            return Ok(json!({
                "meta": cached.meta,
                "cached": true,
                "fetched_at": cached.fetched_at,
            }));
        }
        let client = self.openrouter_client();
        let helper = OpenRouterAnalyticsHelper::new(&client);
        let meta = helper
            .meta(&credential, &now)
            .map_err(map_openrouter_service_err)?;
        if let Ok(mut guard) = self.openrouter_analytics_meta_cache.lock() {
            *guard = Some(CachedAnalyticsMeta {
                fetched_at: now.clone(),
                meta: meta.clone(),
            });
        }
        Ok(json!({
            "meta": meta,
            "cached": false,
            "fetched_at": now,
        }))
    }

    fn openrouter_analytics_query(&self, req: &crate::HttpRequest) -> Result<Value, ApiError> {
        let mut body = parse_json_body(req)?;
        if let Some(obj) = body.as_object_mut() {
            obj.remove("confirm");
        }
        let query_value = body.get("query").cloned().unwrap_or(body);
        let request: umr_usage::billing::openrouter::OpenRouterAnalyticsQueryRequest =
            serde_json::from_value(query_value)
                .map_err(|e| ApiError::bad_request(format!("malformed analytics query: {e}")))?;
        let credential = self.openrouter_credential_for(OpenRouterEndpoint::AnalyticsQuery)?;
        let now = now_rfc3339_utc();
        let client = self.openrouter_client();
        let helper = OpenRouterAnalyticsHelper::new(&client);
        let result = helper
            .query_analytics(&credential, &request, &now)
            .map_err(map_openrouter_service_err)?;
        let mut value = serde_json::to_value(&result).unwrap_or_else(|_| json!({}));
        if let Some(obj) = value.as_object_mut() {
            obj.insert("row_count".into(), json!(result.row_count()));
            obj.insert("read_only".into(), Value::Bool(true));
        }
        Ok(value)
    }
}

fn method_not_allowed_for_sub(sub: &str, method: &str) -> ApiError {
    let allowed = match sub {
        "connection" => "GET, PUT, DELETE",
        "purchases" => "GET, POST",
        "generation/lookup" | "connect" | "rotate" | "revoke" | "activity/sync"
        | "sync-activity" | "credits/sync" | "analytics/query" => "POST",
        _ => "GET",
    };
    let _ = method;
    ApiError::new(
        405,
        "method_not_allowed",
        format!("method not allowed; allowed: {allowed}"),
    )
}

fn openrouter_unconfigured_value() -> Value {
    json!({
        "configured": false,
        "secret_ref": Value::Null,
        "credential_ref": Value::Null,
        "kind": Value::Null,
        "auth_kind": Value::Null,
        "status": "not_configured",
        "auth_status": "not_connected",
        "scopes": [],
        "capabilities": Value::Null,
        "last_checked": Value::Null,
        "last_verified_at": Value::Null,
        "rotated_at": Value::Null,
        "revoked_at": Value::Null,
        "last_error": Value::Null,
        "secret_ref_only": true,
        "revoked": false,
        "management_available": false,
        "note": "OpenRouter is optional and not configured; no network calls are made until a connection is stored.",
    })
}

fn openrouter_status_value(report: &OpenRouterConnectionStatusReport) -> Value {
    let revoked = report.status == "revoked";
    let auth_status = report
        .auth_status
        .map(|s| s.as_str().to_string())
        .unwrap_or_else(|| {
            if revoked {
                "revoked".to_string()
            } else if report.status == "active" {
                "configured".to_string()
            } else {
                report.status.clone()
            }
        });
    json!({
        "configured": true,
        "id": report.id,
        "provider_id": report.provider_id,
        "label": report.label,
        "secret_ref": report.secret_ref,
        "credential_ref": report.secret_ref,
        "kind": report.auth_kind,
        "auth_kind": report.auth_kind,
        "status": report.status,
        "auth_status": auth_status,
        "scopes": report.scopes,
        "capabilities": report.capabilities,
        "last_checked": report.last_verified_at,
        "last_verified_at": report.last_verified_at,
        "rotated_at": report.rotated_at,
        "revoked_at": report.revoked_at,
        "last_error": report.last_error,
        "external_key_action": report.external_key_action,
        "secret_ref_only": report.secret_ref_only,
        "revoked": revoked,
        "management_available": report.auth_kind == "management" && !revoked,
    })
}

fn openrouter_body_string(body: &Value, fields: &[&str]) -> Result<Option<String>, ApiError> {
    for field in fields {
        match body.get(*field) {
            None | Some(Value::Null) => continue,
            Some(Value::String(s)) => return Ok(Some(s.trim().to_string())),
            Some(_) => {
                return Err(ApiError::bad_request(format!(
                    "field '{field}' must be a string"
                )));
            }
        }
    }
    Ok(None)
}

fn openrouter_required_secret_ref(body: &Value) -> Result<String, ApiError> {
    let raw = openrouter_body_string(body, &["secret_ref", "credential_ref"])?
        .ok_or_else(|| ApiError::bad_request("missing string field 'secret_ref'"))?;
    if raw.is_empty() {
        return Err(ApiError::bad_request("secret_ref must not be empty"));
    }
    let reference = parse_secret_ref(&raw).ok_or_else(|| {
        ApiError::bad_request(
            "secret_ref must be a SecretRef such as environment:OPENROUTER_API_KEY or keychain:umr/openrouter; raw API keys are never accepted",
        )
    })?;
    if !matches!(
        reference.store,
        SecretStore::Environment | SecretStore::Keychain
    ) {
        return Err(ApiError::bad_request(
            "secret_ref must use the environment: or keychain: store",
        ));
    }
    Ok(raw)
}

fn openrouter_kind_field(body: &Value) -> Result<Option<String>, ApiError> {
    let raw = openrouter_body_string(body, &["kind", "auth_kind"])?;
    match raw.as_deref().map(str::to_ascii_lowercase).as_deref() {
        None | Some("") | Some("auto") => Ok(None),
        Some("inference") => Ok(Some("inference".to_string())),
        Some("management") => Ok(Some("management".to_string())),
        _ => Err(ApiError::bad_request(
            "field 'kind' must be 'inference', 'management' or 'auto'",
        )),
    }
}

fn openrouter_optional_string_array(body: &Value, field: &str) -> Result<Vec<String>, ApiError> {
    match body.get(field) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| match item {
                Value::String(s) if !s.trim().is_empty() => Ok(s.trim().to_string()),
                _ => Err(ApiError::bad_request(format!(
                    "field '{field}' must be an array of non-empty strings"
                ))),
            })
            .collect(),
        Some(_) => Err(ApiError::bad_request(format!(
            "field '{field}' must be an array of strings"
        ))),
    }
}

fn validate_openrouter_generation_id(id: &str) -> Result<(), ApiError> {
    let trimmed = id.trim();
    if trimmed.is_empty() || trimmed.len() > 256 {
        return Err(ApiError::bad_request(
            "generation id must be a non-empty string of at most 256 characters",
        ));
    }
    if trimmed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(ApiError::bad_request(
            "generation id must not contain whitespace or control characters",
        ));
    }
    Ok(())
}

fn openrouter_date_only(field: &str, value: &str) -> Result<String, ApiError> {
    let trimmed = value.trim();
    if trimmed.len() == 10 && is_valid_rfc3339_utc(&format!("{trimmed}T00:00:00Z")) {
        Ok(trimmed.to_string())
    } else {
        Err(ApiError::bad_request(format!(
            "query parameter '{field}' must be a valid YYYY-MM-DD date"
        )))
    }
}

fn openrouter_money_nanos_field(
    body: &Value,
    nanos_fields: &[&str],
    major_fields: &[&str],
) -> Result<Option<i64>, ApiError> {
    for field in nanos_fields {
        if let Some(value) = body.get(*field) {
            if value.is_null() {
                continue;
            }
            return openrouter_json_i64(value, field).map(Some);
        }
    }
    for field in major_fields {
        if let Some(value) = body.get(*field) {
            if value.is_null() {
                continue;
            }
            let major = match value {
                Value::Number(n) => n.as_f64(),
                Value::String(s) => s.trim().parse::<f64>().ok(),
                _ => None,
            }
            .filter(|n| n.is_finite())
            .ok_or_else(|| {
                ApiError::bad_request(format!("field '{field}' must be a finite number"))
            })?;
            return umr_usage::cost::major_units_to_nanos(major)
                .map(Some)
                .ok_or_else(|| {
                    ApiError::bad_request(format!(
                        "field '{field}' must be a non-negative amount convertible to nanos"
                    ))
                });
        }
    }
    Ok(None)
}

fn openrouter_optional_money_nanos_field(
    body: &Value,
    nanos_fields: &[&str],
    major_fields: &[&str],
) -> Result<Option<i64>, ApiError> {
    openrouter_money_nanos_field(body, nanos_fields, major_fields)
}

fn openrouter_json_i64(value: &Value, field: &str) -> Result<i64, ApiError> {
    match value {
        Value::Number(n) => n.as_i64().ok_or_else(|| {
            ApiError::bad_request(format!(
                "field '{field}' must be an integer number of nano-units"
            ))
        }),
        Value::String(s) => s.trim().parse::<i64>().map_err(|_| {
            ApiError::bad_request(format!(
                "field '{field}' must be an integer number of nano-units"
            ))
        }),
        _ => Err(ApiError::bad_request(format!(
            "field '{field}' must be an integer number of nano-units"
        ))),
    }
}

fn openrouter_cached_meta(api: &Api, now: &str) -> Option<CachedAnalyticsMeta> {
    let guard = match api.openrouter_analytics_meta_cache.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    let cached = guard.clone()?;
    let now_secs = parse_rfc3339_utc_epoch_secs(now)?;
    let fetched_secs = parse_rfc3339_utc_epoch_secs(&cached.fetched_at)?;
    let age = now_secs.saturating_sub(fetched_secs);
    if (0..ANALYTICS_META_DEFAULT_TTL_SECS).contains(&age) {
        Some(cached)
    } else {
        None
    }
}

fn openrouter_generation_value(
    generation: &umr_usage::billing::openrouter::OpenRouterGeneration,
) -> Value {
    let mut value = serde_json::to_value(generation).unwrap_or(Value::Null);
    if let Some(obj) = value.as_object_mut() {
        // Tolerant aliases matching UI split-cost reader names.
        if let Some(alias) = obj.get("upstream_inference_prompt_cost").cloned() {
            obj.entry("upstream_inference_input_cost").or_insert(alias);
        }
        if let Some(alias) = obj.get("upstream_inference_completions_cost").cloned() {
            obj.entry("upstream_inference_output_cost").or_insert(alias);
        }
    }
    value
}

fn openrouter_augment_reconciliation(
    value: &mut Value,
    report: &umr_usage::openrouter::reconciliation::OpenRouterReconciliationReport,
) {
    let Some(obj) = value.as_object_mut() else {
        return;
    };
    if let Some(activity) = obj.get_mut("activity").and_then(Value::as_object_mut) {
        activity.insert(
            "usage".into(),
            serde_json::to_value(&report.activity.credits_used).unwrap_or(Value::Null),
        );
        activity.insert(
            "coverage_window".into(),
            json!({
                "from": report.activity.coverage.api_window_start,
                "to": report.activity.coverage.api_window_end,
            }),
        );
    }
    if let Some(generations) = obj.get_mut("generations").and_then(Value::as_object_mut) {
        generations.insert(
            "recorded_cost".into(),
            serde_json::to_value(&report.generations.payg_actual).unwrap_or(Value::Null),
        );
    }
    if let Some(credits) = obj.get_mut("credits").and_then(Value::as_object_mut) {
        credits.insert(
            "consumed".into(),
            serde_json::to_value(&report.financials.credits_consumed).unwrap_or(Value::Null),
        );
        credits.insert(
            "remaining_balance".into(),
            serde_json::to_value(&report.credits.remaining_credit).unwrap_or(Value::Null),
        );
    }
    if let Some(purchases) = obj.get_mut("purchases").and_then(Value::as_object_mut) {
        purchases.insert(
            "platform_fee".into(),
            serde_json::to_value(&report.purchases.platform_fees).unwrap_or(Value::Null),
        );
    }
    obj.insert(
        "total_spend".into(),
        serde_json::to_value(&report.financials.total_spend).unwrap_or(Value::Null),
    );
}

fn map_openrouter_service_err(err: OpenRouterServiceError) -> ApiError {
    match err {
        OpenRouterServiceError::Validation(message) => {
            ApiError::new(400, "invalid_request_error", message)
        }
        OpenRouterServiceError::Auth(message) => {
            ApiError::new(401, "authentication_error", message)
        }
        OpenRouterServiceError::InsufficientScope(message) => {
            ApiError::new(403, "insufficient_scope", message)
        }
        OpenRouterServiceError::Revoked => ApiError::new(
            409,
            "connection_revoked",
            "OpenRouter connection is revoked; reconnect before making OpenRouter calls",
        ),
        OpenRouterServiceError::ConnectionNotFound(_) => ApiError::new(
            404,
            "not_found_error",
            "OpenRouter connection not found; connect first",
        ),
        OpenRouterServiceError::Api(message) => map_openrouter_api_message(&message),
        OpenRouterServiceError::Store(message) => {
            ApiError::new(500, "store_error", format!("store error: {message}"))
        }
        OpenRouterServiceError::Unsupported(message) => {
            ApiError::new(501, "not_supported", message)
        }
    }
}

fn map_openrouter_api_message(message: &str) -> ApiError {
    let lower = message.to_ascii_lowercase();
    if lower.contains("unauthorized") || lower.contains("http 401") {
        ApiError::new(
            401,
            "authentication_error",
            "OpenRouter authentication failed (HTTP 401)",
        )
    } else if lower.contains("insufficient scope") || lower.contains("http 403") {
        ApiError::new(
            403,
            "insufficient_scope",
            "OpenRouter key lacks scope for this endpoint (HTTP 403)",
        )
    } else if lower.contains("payment required") || lower.contains("http 402") {
        ApiError::new(
            402,
            "payment_required",
            "OpenRouter payment required (HTTP 402)",
        )
    } else if lower.contains("not found") || lower.contains("http 404") {
        ApiError::new(
            404,
            "not_found_error",
            "OpenRouter resource not found (HTTP 404)",
        )
    } else if lower.contains("rate limited") || lower.contains("http 429") {
        ApiError::new(
            429,
            "rate_limit_error",
            "OpenRouter rate limit exceeded (HTTP 429)",
        )
    } else if lower.contains("server error") || lower.contains("http 5") {
        ApiError::new(502, "upstream_error", "OpenRouter server error")
    } else if lower.contains("unsupported") {
        ApiError::new(501, "not_supported", "OpenRouter operation unsupported")
    } else if lower.contains("parse error") {
        ApiError::new(
            502,
            "upstream_error",
            "OpenRouter response could not be parsed",
        )
    } else if lower.contains("transport error") {
        ApiError::new(502, "upstream_error", "OpenRouter transport error")
    } else if lower.contains("configuration error") {
        ApiError::new(
            400,
            "invalid_request_error",
            "OpenRouter request configuration error",
        )
    } else {
        ApiError::new(502, "upstream_error", "OpenRouter API request failed")
    }
}

fn map_openrouter_api_err(err: OpenRouterApiError) -> ApiError {
    match err {
        OpenRouterApiError::Unauthorized { .. } => ApiError::new(
            401,
            "authentication_error",
            "OpenRouter authentication failed (HTTP 401)",
        ),
        OpenRouterApiError::InsufficientScope { .. } => ApiError::new(
            403,
            "insufficient_scope",
            "OpenRouter key lacks scope for this endpoint (HTTP 403)",
        ),
        OpenRouterApiError::PaymentRequired { .. } => ApiError::new(
            402,
            "payment_required",
            "OpenRouter payment required (HTTP 402)",
        ),
        OpenRouterApiError::NotFound { .. } => ApiError::new(
            404,
            "not_found_error",
            "OpenRouter resource not found (HTTP 404)",
        ),
        OpenRouterApiError::RateLimited { .. } => ApiError::new(
            429,
            "rate_limit_error",
            "OpenRouter rate limit exceeded (HTTP 429)",
        ),
        OpenRouterApiError::Server { .. } => {
            ApiError::new(502, "upstream_error", "OpenRouter server error")
        }
        OpenRouterApiError::Client { .. } => ApiError::new(
            502,
            "upstream_error",
            "OpenRouter request rejected (HTTP 4xx)",
        ),
        OpenRouterApiError::Http(_) => {
            ApiError::new(502, "upstream_error", "OpenRouter transport error")
        }
        OpenRouterApiError::Parse(_) => ApiError::new(
            502,
            "upstream_error",
            "OpenRouter response could not be parsed",
        ),
        OpenRouterApiError::Config(_) => ApiError::new(
            400,
            "invalid_request_error",
            "OpenRouter request configuration error",
        ),
        OpenRouterApiError::Unsupported(_) => {
            ApiError::new(501, "not_supported", "OpenRouter operation unsupported")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Api, HttpRequest, HttpResponse};
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{SystemTime, UNIX_EPOCH};
    use umr_core::registry::Registry;
    use umr_secrets::{InMemorySecretStore, SecretStoreBackend};
    use umr_usage::billing::{BillingError, BillingHttp, BillingHttpResponse};
    use umr_usage::openrouter::reconciliation::DiscrepancyKind;

    const OR_FIX_GENERATION: &str =
        include_str!("../../umr-adapters/tests/fixtures/usage/openrouter_generation_credit.json");
    const OR_FIX_ACTIVITY: &str =
        include_str!("../../umr-adapters/tests/fixtures/usage/openrouter_activity_multi.json");
    const OR_FIX_CREDITS: &str =
        include_str!("../../umr-adapters/tests/fixtures/usage/openrouter_credits_grants.json");
    const OR_FIX_KEY: &str =
        include_str!("../../umr-adapters/tests/fixtures/usage/openrouter_key.json");
    const OR_FIX_META: &str =
        include_str!("../../umr-adapters/tests/fixtures/usage/openrouter_analytics_meta.json");

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default();
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "umr-api-usage6-{label}-{}-{nanos}-{n}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn usage_api(label: &str) -> (TempDir, Api) {
        let dir = TempDir::new(label);
        let reg_path = dir.path.join("registry.jsonc");
        umr_config::save_registry(&reg_path, &Registry::new(), "  ").expect("save registry");
        let api = Api::with_home(&reg_path, &dir.path);
        (dir, api)
    }

    fn get_req(api: &Api, path: &str) -> HttpResponse {
        api.handle(&HttpRequest {
            method: "GET".to_string(),
            path: path.to_string(),
            headers: Vec::new(),
            body: Vec::new(),
        })
    }

    fn post_json(api: &Api, path: &str, body: Value) -> HttpResponse {
        let bytes = body.to_string().into_bytes();
        let headers = vec![
            ("content-length".to_string(), bytes.len().to_string()),
            ("content-type".to_string(), "application/json".to_string()),
        ];
        api.handle(&HttpRequest {
            method: "POST".to_string(),
            path: path.to_string(),
            headers,
            body: bytes,
        })
    }

    fn put_json(api: &Api, path: &str, body: Value) -> HttpResponse {
        let bytes = body.to_string().into_bytes();
        let headers = vec![
            ("content-length".to_string(), bytes.len().to_string()),
            ("content-type".to_string(), "application/json".to_string()),
        ];
        api.handle(&HttpRequest {
            method: "PUT".to_string(),
            path: path.to_string(),
            headers,
            body: bytes,
        })
    }

    fn json_body(resp: &HttpResponse) -> Value {
        serde_json::from_slice(&resp.body).expect("response is JSON")
    }

    fn body_text(resp: &HttpResponse) -> String {
        String::from_utf8_lossy(&resp.body).into_owned()
    }

    fn payg_event() -> Value {
        json!({
            "id": "usd-payg",
            "adapter_id": "openrouter",
            "source": "gateway",
            "occurred_at": "2026-12-20T10:00:00Z",
            "provider_id": "openrouter",
            "model_id": "glm-5",
            "agent_id": "pi",
            "project_id": "proj-a",
            "session_id": "sess-go-or",
            "task_id": "task-1",
            "input_tokens": 300,
            "output_tokens": 100,
            "cache_read_tokens": 100,
            "request_count": 1,
            "billing_source": "pay_as_you_go",
            "currency": "USD",
            "actual_cost_nanos": 1_200_000,
            "estimated_cost_nanos": 5_000,
            "completeness": "complete"
        })
    }

    fn go_event() -> Value {
        json!({
            "id": "eur-go",
            "adapter_id": "opencode",
            "source": "agent",
            "occurred_at": "2026-12-21T11:00:00Z",
            "provider_id": "opencode-go",
            "model_id": "glm-5",
            "agent_id": "opencode",
            "project_id": "proj-a",
            "session_id": "sess-go-or",
            "task_id": "task-2",
            "input_tokens": 200,
            "output_tokens": 50,
            "request_count": 1,
            "billing_source": "subscription_allowance",
            "currency": "EUR",
            "estimated_cost_nanos": 700_000_000,
            "allowance_consumption": {"tokens": 10},
            "completeness": "complete"
        })
    }

    fn seed_ledger(api: &Api) {
        let resp = post_json(
            api,
            "/api/v1/usage/events",
            json!({"confirm": true, "events": [payg_event(), go_event()]}),
        );
        assert_eq!(resp.status, 200, "events: {}", body_text(&resp));

        let resp = post_json(
            api,
            "/api/v1/usage/outcomes",
            json!({
                "confirm": true,
                "outcomes": [{
                    "task_id": "task-1",
                    "session_id": "sess-go-or",
                    "project_id": "proj-a",
                    "outcome_kind": "task_completed",
                    "observed_at": "2026-12-20T12:00:00Z",
                    "source": "manual"
                }]
            }),
        );
        assert_eq!(resp.status, 200, "outcomes: {}", body_text(&resp));

        let resp = post_json(
            api,
            "/api/v1/usage/fixed-charges",
            json!({
                "confirm": true,
                "provider_id": "opencode-go",
                "period_start": "2026-12-01T00:00:00Z",
                "period_end": "2027-01-01T00:00:00Z",
                "amount_nanos": 10_000_000_000_i64,
                "currency": "USD",
                "charge_kind": "subscription_fixed",
                "recorded_at": "2026-12-01T00:00:00Z",
                "source": "manual"
            }),
        );
        assert_eq!(resp.status, 200, "fixed: {}", body_text(&resp));

        let inserted = api
            .usage_store()
            .insert_allowance_snapshots(vec![AllowanceSnapshot {
                id: String::new(),
                idempotency_key: None,
                provider_id: "opencode-go".into(),
                window: AllowanceWindow::Rolling5h,
                percent_consumed: 42.5,
                resets_at: Some("2026-12-20T15:00:00Z".into()),
                status: Some("ok".into()),
                rate_limit_status: Some("normal".into()),
                observed_at: "2026-12-20T10:00:00Z".into(),
                adapter_id: "opencode-go".into(),
                raw_source_json: None,
            }])
            .expect("insert snapshot");
        assert_eq!(inserted, 1);
    }

    #[test]
    fn empty_db_routes_return_empty_shapes() {
        let (_dir, api) = usage_api("empty");

        let resp = get_req(&api, "/api/v1/usage/summary");
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["facts"]["event_count"], 0);
        assert_eq!(v["facts"]["request_count"], 0);
        assert_eq!(v["facts"]["total_tokens"], 0);
        assert!(v["facts"]["input_output_ratio"].is_null());
        assert!(v["facts"]["cache_hit_rate"].is_null());
        assert!(v["facts"]["actual_spend"]["by_currency"]
            .as_object()
            .unwrap()
            .is_empty());
        assert!(v["inferred"]["cost_per_completed_task"].is_null());
        assert!(v["inferred"]["cost_per_task"].is_null());
        assert!(v["inferred"]["reason"].is_string());
        assert!(v["allowance"].is_null());
        assert_eq!(v["comparison"]["combined"]["requests"], 0);
        assert_eq!(v["comparison"]["comparable"], true);

        let resp = get_req(&api, "/api/v1/usage/reports?dimension=overall&period=daily");
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["dimension"], "overall");
        assert_eq!(v["period"], "daily");
        assert!(v["groups"].as_array().unwrap().is_empty());
        assert_eq!(v["totals"]["facts"]["event_count"], 0);
        assert!(v["comparison"].is_object());

        let resp = get_req(&api, "/api/v1/usage/allowances");
        assert_eq!(resp.status, 200);
        let v = json_body(&resp);
        assert!(v["allowances"].as_array().unwrap().is_empty());
        assert_eq!(v["count"], 0);
        assert!(v["fixed_charges"].as_array().unwrap().is_empty());
        assert!(v["fixed_charge_totals"]["by_currency"]
            .as_object()
            .unwrap()
            .is_empty());

        let resp = get_req(&api, "/api/v1/usage/snapshots");
        assert_eq!(resp.status, 200);
        let v = json_body(&resp);
        assert!(v["snapshots"].as_array().unwrap().is_empty());
        assert_eq!(v["count"], 0);

        let resp = get_req(&api, "/api/v1/usage/fixed-charges");
        assert_eq!(resp.status, 200);
        let v = json_body(&resp);
        assert!(v["fixed_charges"].as_array().unwrap().is_empty());
        assert_eq!(v["count"], 0);

        let resp = get_req(&api, "/api/v1/usage/outcomes");
        assert_eq!(resp.status, 200);
        let v = json_body(&resp);
        assert!(v["outcomes"].as_array().unwrap().is_empty());
        assert_eq!(v["count"], 0);

        let resp = get_req(&api, "/api/v1/usage/adapter-events");
        assert_eq!(resp.status, 200);
        let v = json_body(&resp);
        assert!(v["adapter_events"].as_array().unwrap().is_empty());

        let resp = get_req(&api, "/api/v1/usage/compare?period=daily");
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["combined"]["requests"], 0);
        assert!(v["total_spend"]["by_currency"]
            .as_object()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn seeded_ledger_summary_reports_compare_and_currency_separation() {
        let (_dir, api) = usage_api("seeded");
        seed_ledger(&api);

        // Summary: facts, inferred, aliases and currency separation.
        let resp = get_req(&api, "/api/v1/usage/summary");
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["facts"]["event_count"], 2);
        assert_eq!(v["facts"]["request_count"], 2);
        assert_eq!(v["facts"]["input_tokens"], 500);
        assert_eq!(v["facts"]["output_tokens"], 150);
        assert_eq!(v["facts"]["cache_read_tokens"], 100);
        assert_eq!(v["facts"]["total_tokens"], 650);
        let ratio = v["facts"]["input_output_ratio"].as_f64().unwrap();
        assert!((ratio - 500.0 / 150.0).abs() < 1e-9);
        let cache = v["facts"]["cache_hit_rate"].as_f64().unwrap();
        assert!((cache - 100.0 / 600.0).abs() < 1e-9);

        // Actual spend is PAYG USD only; estimate keeps USD/EUR separate.
        assert_eq!(
            v["facts"]["actual_spend"]["by_currency"]["USD"]["nanos"],
            1_200_000
        );
        assert!(v["facts"]["actual_spend"]["by_currency"]
            .get("EUR")
            .is_none());
        assert_eq!(
            v["facts"]["estimated_list"]["by_currency"]["USD"]["nanos"],
            5_000
        );
        assert_eq!(
            v["facts"]["estimated_list"]["by_currency"]["EUR"]["nanos"],
            700_000_000
        );
        assert_eq!(
            v["facts"]["fixed_charges"]["by_currency"]["USD"]["nanos"],
            10_000_000_000_i64
        );
        // Combined currency_totals = actual + fixed (USD only; no EUR estimate).
        assert_eq!(
            v["currency_totals"]["by_currency"]["USD"]["nanos"],
            10_001_200_000_i64
        );
        assert!(v["currency_totals"]["by_currency"].get("EUR").is_none());

        // Outcomes + inferred cost/task (single USD currency).
        assert_eq!(v["facts"]["outcomes"]["task_completed"], 1);
        assert_eq!(v["facts"]["outcomes"]["completed"], 1);
        assert_eq!(v["facts"]["outcomes"]["total"], 1);
        let cpt = v["inferred"]["cost_per_completed_task"].as_f64().unwrap();
        assert!((cpt - 10.0012).abs() < 1e-6);
        assert_eq!(v["inferred"]["cost_per_task"].as_f64().unwrap(), cpt);
        assert_eq!(v["inferred"]["cost_per_completed_task_currency"], "USD");
        assert_eq!(v["inferred"]["requests_per_completed_task"], 2.0);
        assert_eq!(
            v["inferred"]["cost_per_task"],
            v["inferred"]["cost_per_completed_task"]
        );

        // Reports by provider daily.
        let resp = get_req(
            &api,
            "/api/v1/usage/reports?dimension=provider&period=daily",
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        let groups = v["groups"].as_array().unwrap();
        assert_eq!(groups.len(), 2);
        let or = groups
            .iter()
            .find(|g| g["key"] == "openrouter")
            .expect("openrouter group");
        assert_eq!(or["group"], "openrouter");
        assert_eq!(or["facts"]["input_tokens"], 300);
        assert_eq!(or["facts"]["output_tokens"], 100);
        assert_eq!(or["periods"][0]["key"], "2026-12-20");
        let go = groups
            .iter()
            .find(|g| g["key"] == "opencode-go")
            .expect("go group");
        assert_eq!(go["facts"]["input_tokens"], 200);
        assert_eq!(go["facts"]["output_tokens"], 50);
        assert_eq!(go["periods"][0]["key"], "2026-12-21");
        assert_eq!(
            go["facts"]["fixed_charges"]["by_currency"]["USD"]["nanos"],
            10_000_000_000_i64
        );

        // Reports by task with outcome attribution and inferred metrics.
        let resp = get_req(&api, "/api/v1/usage/reports?dimension=task&period=daily");
        let v = json_body(&resp);
        let task1 = v["groups"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["key"] == "task-1")
            .expect("task-1 group");
        assert_eq!(task1["facts"]["outcomes"]["completed"], 1);

        // Model/weekly grouping merges both providers under one model key.
        let resp = get_req(&api, "/api/v1/usage/reports?dimension=model&period=weekly");
        let v = json_body(&resp);
        let model = &v["groups"][0];
        assert_eq!(model["key"], "glm-5");
        assert_eq!(model["facts"]["total_tokens"], 650);
        assert!(model["periods"][0]["key"]
            .as_str()
            .unwrap()
            .starts_with("2026-W"));

        // Currency filter excludes EUR estimates/events.
        let resp = get_req(
            &api,
            "/api/v1/usage/reports?dimension=provider&period=daily&currency=usd",
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        let groups = v["groups"].as_array().unwrap();
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0]["key"], "openrouter");
        assert!(v["totals"]["facts"]["estimated_list"]["by_currency"]
            .get("EUR")
            .is_none());

        // Compare: Go vs OpenRouter, no double count, mixed currency warning.
        let resp = get_req(&api, "/api/v1/usage/compare?period=daily");
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["openrouter"]["requests"], 1);
        assert_eq!(v["opencode_go"]["requests"], 1);
        assert_eq!(v["combined"]["requests"], 2);
        assert_eq!(
            v["openrouter"]["actual_spend"]["by_currency"]["USD"]["nanos"],
            1_200_000
        );
        assert_eq!(
            v["opencode_go"]["estimated_list_value"]["by_currency"]["EUR"]["nanos"],
            700_000_000
        );
        assert_eq!(
            v["opencode_go"]["fixed_charges"]["by_currency"]["USD"]["nanos"],
            10_000_000_000_i64
        );
        assert_eq!(
            v["total_spend"]["by_currency"]["USD"]["nanos"],
            10_001_200_000_i64
        );
        assert!(v["total_spend"]["by_currency"].get("EUR").is_none());
        assert_eq!(v["comparable"], false);
        assert!(v["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap().contains("incomparable currencies")));
        assert!(v["mixed_usage_warning"].is_string());
        assert!(v["no_double_count_note"].is_string());
        assert_eq!(v["opencode_go"]["allowance_percent"], 42.5);
        assert_eq!(v["fixed_charges_by_period"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn empty_outcomes_are_null_not_zero_and_inferred_has_reason() {
        let (_dir, api) = usage_api("no-outcomes");
        let resp = post_json(
            &api,
            "/api/v1/usage/events",
            json!({"confirm": true, "events": [payg_event()]}),
        );
        assert_eq!(resp.status, 200);

        let v = json_body(&get_req(&api, "/api/v1/usage/summary"));
        assert_eq!(v["facts"]["outcomes"]["total"], 0);
        assert!(v["facts"]["outcomes"]["completed"].is_null());
        assert!(v["facts"]["outcomes"]["failed"].is_null());
        assert!(v["inferred"]["cost_per_completed_task"].is_null());
        assert!(v["inferred"]["requests_per_completed_task"].is_null());
        let reason = v["inferred"]["reason"].as_str().unwrap();
        assert!(reason.contains("no completed-task outcomes"));
        assert_eq!(v["inferred"]["confidence"], "unknown");

        let v = json_body(&get_req(
            &api,
            "/api/v1/usage/reports?dimension=overall&period=daily",
        ));
        let group = &v["groups"][0];
        assert!(group["inferred"]["cost_per_task"].is_null());
        assert!(group["facts"]["outcomes"]["completed"].is_null());
    }

    #[test]
    fn invalid_params_return_400() {
        let (_dir, api) = usage_api("invalid");
        for path in [
            "/api/v1/usage/reports?dimension=bogus",
            "/api/v1/usage/reports?period=hourly",
            "/api/v1/usage/reports?from=not-a-date",
            "/api/v1/usage/reports?from=2026-12-21&to=2026-12-20",
            "/api/v1/usage/reports?currency=us",
            "/api/v1/usage/reports?unknown=1",
            "/api/v1/usage/summary?currency=US",
            "/api/v1/usage/summary?bogus=1",
            "/api/v1/usage/compare?period=yearly",
            "/api/v1/usage/allowances?window=hourly",
            "/api/v1/usage/allowances?limit=abc",
            "/api/v1/usage/snapshots?window=nope",
            "/api/v1/usage/fixed-charges?limit=-1",
            "/api/v1/usage/outcomes?outcome_kind=nope",
            "/api/v1/usage/outcomes?from=bad",
            "/api/v1/usage/adapter-events?bogus=1",
        ] {
            let resp = get_req(&api, path);
            assert_eq!(resp.status, 400, "path {path}: {}", body_text(&resp));
        }
    }

    #[test]
    fn fixed_charge_validation_confirm_dedupe_and_currency_mismatch() {
        let (_dir, api) = usage_api("fixed");

        let base = json!({
            "provider_id": "opencode-go",
            "period_start": "2026-12-01",
            "period_end": "2026-12-31",
            "amount_nanos": 10_000_000_000_i64,
            "currency": "usd",
            "charge_kind": "subscription_fixed",
            "source": "manual"
        });

        // Confirmation required -> 400 and nothing written.
        let resp = post_json(&api, "/api/v1/usage/fixed-charges", base.clone());
        assert_eq!(resp.status, 400);
        assert_eq!(json_body(&resp)["error"]["type"], "confirmation_required");

        let mut body = base.clone();
        body["confirm"] = json!(true);
        let resp = post_json(&api, "/api/v1/usage/fixed-charges", body.clone());
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["recorded"], true);
        assert_eq!(v["inserted"], true);
        assert_eq!(v["duplicate"], false);
        assert_eq!(v["fixed_charge"]["currency"], "USD");
        assert_eq!(v["fixed_charge"]["period_start"], "2026-12-01T00:00:00Z");
        assert_eq!(v["fixed_charge"]["period_end"], "2026-12-31T23:59:59Z");

        // Re-post identical -> duplicate, still one row.
        let resp = post_json(&api, "/api/v1/usage/fixed-charges", body);
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["inserted"], false);
        assert_eq!(v["duplicate"], true);

        let resp = get_req(&api, "/api/v1/usage/fixed-charges");
        let v = json_body(&resp);
        assert_eq!(v["count"], 1);
        assert_eq!(v["fixed_charges"][0]["currency"], "USD");
        assert_eq!(
            v["totals"]["by_currency"]["USD"]["nanos"],
            10_000_000_000_i64
        );

        // Same period/kind defaults to the same idempotency key: different
        // currency is refused instead of silently mixing.
        let mut mismatch = base.clone();
        mismatch["currency"] = json!("EUR");
        mismatch["confirm"] = json!(true);
        let resp = post_json(&api, "/api/v1/usage/fixed-charges", mismatch);
        assert_eq!(resp.status, 409, "{}", body_text(&resp));
        assert_eq!(json_body(&resp)["error"]["type"], "conflict_error");

        // Validation failures.
        for bad in [
            json!({"confirm": true, "period_start": "2026-12-01", "amount_nanos": 1, "currency": "USD", "charge_kind": "subscription_fixed"}),
            json!({"confirm": true, "provider_id": "opencode-go", "amount_nanos": 1, "currency": "US", "charge_kind": "subscription_fixed"}),
            json!({"confirm": true, "provider_id": "opencode-go", "amount_nanos": 1, "currency": "", "charge_kind": "subscription_fixed"}),
            json!({"confirm": true, "provider_id": "opencode-go", "amount_nanos": -5, "currency": "USD", "charge_kind": "subscription_fixed"}),
            json!({"confirm": true, "provider_id": "opencode-go", "amount_nanos": 0, "currency": "USD", "charge_kind": "subscription_fixed"}),
            json!({"confirm": true, "provider_id": "opencode-go", "amount_nanos": 1, "currency": "USD", "charge_kind": "bogus"}),
            json!({"confirm": true, "provider_id": "opencode-go", "amount_nanos": 1, "currency": "USD", "charge_kind": "subscription_fixed", "period_start": "bad"}),
            json!({"confirm": true, "provider_id": "opencode-go", "amount_nanos": 1, "currency": "USD", "charge_kind": "subscription_fixed", "period_start": "2026-12-10", "period_end": "2026-12-01"}),
            json!({"confirm": true, "provider_id": "opencode-go", "amount_nanos": "100", "currency": "USD", "charge_kind": "subscription_fixed"}),
        ] {
            let resp = post_json(&api, "/api/v1/usage/fixed-charges", bad.clone());
            assert_eq!(resp.status, 400, "body {bad}: {}", body_text(&resp));
        }

        // Credit may be negative; still same currency check applies.
        let credit = json!({
            "confirm": true,
            "provider_id": "openrouter",
            "amount_nanos": -500_000,
            "currency": "USD",
            "charge_kind": "credit",
            "recorded_at": "2026-12-05T00:00:00Z"
        });
        let resp = post_json(&api, "/api/v1/usage/fixed-charges", credit);
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        assert_eq!(json_body(&resp)["inserted"], true);
    }

    #[test]
    fn outcomes_ingest_validation_confirm_and_dedupe() {
        let (_dir, api) = usage_api("outcomes");

        let outcome = json!({
            "task_id": "t1",
            "session_id": "s1",
            "project_id": "p1",
            "outcome_kind": "task_completed",
            "observed_at": "2026-12-20T12:00:00Z",
            "source": "manual"
        });
        let resp = post_json(&api, "/api/v1/usage/outcomes", outcome.clone());
        assert_eq!(resp.status, 400);
        assert_eq!(json_body(&resp)["error"]["type"], "confirmation_required");

        let mut body = outcome.clone();
        body["confirm"] = json!(true);
        let resp = post_json(&api, "/api/v1/usage/outcomes", body.clone());
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["recorded"], true);
        assert_eq!(v["inserted"], 1);
        assert_eq!(v["duplicates"], 0);
        assert!(v["outcomes"][0]["idempotency_key"].is_string());

        let resp = post_json(&api, "/api/v1/usage/outcomes", body);
        assert_eq!(resp.status, 200);
        let v = json_body(&resp);
        assert_eq!(v["inserted"], 0);
        assert_eq!(v["duplicates"], 1);

        let resp = get_req(&api, "/api/v1/usage/outcomes");
        let v = json_body(&resp);
        assert_eq!(v["count"], 1);
        assert_eq!(v["outcomes"][0]["task_id"], "t1");

        let resp = get_req(&api, "/api/v1/usage/outcomes?outcome_kind=task_completed");
        assert_eq!(json_body(&resp)["count"], 1);
        let resp = get_req(&api, "/api/v1/usage/outcomes?outcome_kind=retry");
        assert_eq!(json_body(&resp)["count"], 0);
        let resp = get_req(&api, "/api/v1/usage/outcomes?session_id=nope");
        assert_eq!(json_body(&resp)["count"], 0);

        // Whole batch validated before writing.
        let resp = post_json(
            &api,
            "/api/v1/usage/outcomes",
            json!({
                "confirm": true,
                "outcomes": [
                    {"outcome_kind": "test_passed", "observed_at": "2026-12-20T12:00:00Z", "source": "ci", "task_id": "t2"},
                    {"outcome_kind": "bogus", "observed_at": "2026-12-20T12:00:00Z", "source": "ci"}
                ]
            }),
        );
        assert_eq!(resp.status, 400);
        let resp = get_req(&api, "/api/v1/usage/outcomes?task_id=t2");
        assert_eq!(json_body(&resp)["count"], 0);

        // Missing observed_at/source default safely; blank source still fails.
        let resp = post_json(
            &api,
            "/api/v1/usage/outcomes",
            json!({"confirm": true, "outcome_kind": "test_failed", "task_id": "t3"}),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let resp = post_json(
            &api,
            "/api/v1/usage/outcomes",
            json!({"confirm": true, "outcome_kind": "test_failed", "task_id": "t4", "source": ""}),
        );
        assert_eq!(resp.status, 400);
        let resp = post_json(
            &api,
            "/api/v1/usage/outcomes",
            json!({"confirm": true, "outcome_kind": "task_completed", "task_id": "t5", "observed_at": "bad"}),
        );
        assert_eq!(resp.status, 400);
    }

    #[test]
    fn master_switch_blocks_fixed_charges_and_outcomes_but_reads_still_work() {
        let (_dir, api) = usage_api("master");
        assert_eq!(
            post_json(
                &api,
                "/api/v1/usage/events",
                json!({"confirm": true, "events": [payg_event()]})
            )
            .status,
            200
        );
        let resp = put_json(
            &api,
            "/api/v1/settings",
            json!({"confirm": true, "record_usage_history": false}),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));

        let resp = post_json(
            &api,
            "/api/v1/usage/fixed-charges",
            json!({
                "confirm": true,
                "provider_id": "opencode-go",
                "amount_nanos": 10_000_000_000_i64,
                "currency": "USD",
                "charge_kind": "subscription_fixed",
                "recorded_at": "2026-12-01T00:00:00Z"
            }),
        );
        assert_eq!(resp.status, 200);
        let v = json_body(&resp);
        assert_eq!(v["recorded"], false);
        assert_eq!(v["inserted"], false);

        let resp = post_json(
            &api,
            "/api/v1/usage/outcomes",
            json!({"confirm": true, "outcome_kind": "task_completed", "source": "manual"}),
        );
        assert_eq!(resp.status, 200);
        let v = json_body(&resp);
        assert_eq!(v["recorded"], false);
        assert_eq!(v["inserted"], 0);

        assert_eq!(
            json_body(&get_req(&api, "/api/v1/usage/fixed-charges"))["count"],
            0
        );
        assert_eq!(
            json_body(&get_req(&api, "/api/v1/usage/outcomes"))["count"],
            0
        );
        // Existing rows remain readable in summary/reports.
        let v = json_body(&get_req(&api, "/api/v1/usage/summary"));
        assert_eq!(v["facts"]["event_count"], 1);
        assert_eq!(v["facts"]["request_count"], 1);
    }

    #[test]
    fn allowances_and_snapshots_return_latest_per_window_and_history() {
        let (_dir, api) = usage_api("allowances");
        let snaps = vec![
            AllowanceSnapshot {
                id: String::new(),
                idempotency_key: Some("snap-roll-old".into()),
                provider_id: "opencode-go".into(),
                window: AllowanceWindow::Rolling5h,
                percent_consumed: 10.0,
                resets_at: Some("2026-12-20T15:00:00Z".into()),
                status: Some("ok".into()),
                rate_limit_status: Some("normal".into()),
                observed_at: "2026-12-20T10:00:00Z".into(),
                adapter_id: "opencode-go".into(),
                raw_source_json: None,
            },
            AllowanceSnapshot {
                id: String::new(),
                idempotency_key: Some("snap-roll-new".into()),
                provider_id: "opencode-go".into(),
                window: AllowanceWindow::Rolling5h,
                percent_consumed: 75.0,
                resets_at: Some("2026-12-20T15:00:00Z".into()),
                status: Some("warning".into()),
                rate_limit_status: Some("near_limit".into()),
                observed_at: "2026-12-20T11:00:00Z".into(),
                adapter_id: "opencode-go".into(),
                raw_source_json: Some(json!({"safe": true})),
            },
            AllowanceSnapshot {
                id: String::new(),
                idempotency_key: Some("snap-week".into()),
                provider_id: "opencode-go".into(),
                window: AllowanceWindow::Weekly,
                percent_consumed: 5.5,
                resets_at: Some("2026-12-27T00:00:00Z".into()),
                status: Some("ok".into()),
                rate_limit_status: None,
                observed_at: "2026-12-20T10:00:00Z".into(),
                adapter_id: "opencode-go".into(),
                raw_source_json: None,
            },
        ];
        assert_eq!(
            api.usage_store().insert_allowance_snapshots(snaps).unwrap(),
            3
        );

        let v = json_body(&get_req(&api, "/api/v1/usage/allowances"));
        let list = v["allowances"].as_array().unwrap();
        assert_eq!(list.len(), 2);
        let rolling = list
            .iter()
            .find(|s| s["window"] == "rolling_5h")
            .expect("rolling snapshot");
        assert_eq!(rolling["percent_consumed"], 75.0);
        assert_eq!(rolling["status"], "warning");
        assert_eq!(rolling["observed_at"], "2026-12-20T11:00:00Z");
        assert_eq!(rolling["resets_at"], "2026-12-20T15:00:00Z");
        let weekly = list
            .iter()
            .find(|s| s["window"] == "weekly")
            .expect("weekly snapshot");
        assert_eq!(weekly["percent_consumed"], 5.5);

        let v = json_body(&get_req(&api, "/api/v1/usage/allowances?window=weekly"));
        assert_eq!(v["allowances"].as_array().unwrap().len(), 1);
        assert_eq!(v["allowances"][0]["window"], "weekly");

        let v = json_body(&get_req(&api, "/api/v1/usage/allowances?provider_id=nope"));
        assert!(v["allowances"].as_array().unwrap().is_empty());

        let v = json_body(&get_req(&api, "/api/v1/usage/snapshots?window=rolling_5h"));
        assert_eq!(v["count"], 2);
        assert_eq!(v["snapshots"][0]["observed_at"], "2026-12-20T11:00:00Z");
        assert_eq!(v["snapshots"][1]["observed_at"], "2026-12-20T10:00:00Z");
    }

    #[test]
    fn adapter_events_are_listable_after_envelope_ingest() {
        let (_dir, api) = usage_api("adapter-events");
        let resp = post_json(
            &api,
            "/api/v1/usage/events",
            json!({
                "confirm": true,
                "events": [{
                    "adapter_id": "opencode",
                    "adapter_schema_version": "opencode-v1",
                    "event_kind": "tool_execution",
                    "occurred_at": "2026-12-20T10:00:00Z",
                    "payload": {"session_id": "s1", "task_id": "t1"}
                }]
            }),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&get_req(&api, "/api/v1/usage/adapter-events?limit=10"));
        assert_eq!(v["count"], 1);
        assert_eq!(v["adapter_events"][0]["event_kind"], "tool_execution");
        assert_eq!(v["adapter_events"][0]["session_id"], "s1");
    }

    #[test]
    fn prune_requires_confirm_and_honors_settings_retention() {
        let (_dir, api) = usage_api("prune");
        let mut old_ev = payg_event();
        old_ev["id"] = json!("old");
        old_ev["occurred_at"] = json!("2000-01-01T00:00:00Z");
        let mut new_ev = payg_event();
        new_ev["id"] = json!("new");
        new_ev["occurred_at"] = json!("2999-01-01T00:00:00Z");
        let resp = post_json(
            &api,
            "/api/v1/usage/events",
            json!({"confirm": true, "events": [old_ev, new_ev]}),
        );
        assert_eq!(resp.status, 200);
        assert_eq!(
            api.usage_store()
                .insert_allowance_snapshots(vec![
                    AllowanceSnapshot {
                        id: String::new(),
                        idempotency_key: Some("old-snap".into()),
                        provider_id: "opencode-go".into(),
                        window: AllowanceWindow::Monthly,
                        percent_consumed: 1.0,
                        resets_at: None,
                        status: None,
                        rate_limit_status: None,
                        observed_at: "2000-01-01T00:00:00Z".into(),
                        adapter_id: "opencode-go".into(),
                        raw_source_json: None,
                    },
                    AllowanceSnapshot {
                        id: String::new(),
                        idempotency_key: Some("new-snap".into()),
                        provider_id: "opencode-go".into(),
                        window: AllowanceWindow::Monthly,
                        percent_consumed: 2.0,
                        resets_at: None,
                        status: None,
                        rate_limit_status: None,
                        observed_at: "2999-01-01T00:00:00Z".into(),
                        adapter_id: "opencode-go".into(),
                        raw_source_json: None,
                    },
                ])
                .unwrap(),
            2
        );

        let resp = put_json(
            &api,
            "/api/v1/settings",
            json!({
                "confirm": true,
                "usage": {"retention_days": 30, "snapshot_retention_days": 365}
            }),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));

        // Missing confirm -> 400, nothing pruned.
        let resp = post_json(&api, "/api/v1/usage/prune", json!({}));
        assert_eq!(resp.status, 400);
        assert_eq!(json_body(&resp)["error"]["type"], "confirmation_required");
        assert_eq!(
            json_body(&get_req(&api, "/api/v1/usage/events"))["count"],
            2
        );

        let resp = post_json(&api, "/api/v1/usage/prune", json!({"confirm": true}));
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["events_pruned"], 1);
        assert_eq!(v["snapshots_pruned"], 1);
        assert_eq!(v["adapter_events_pruned"], 0);
        assert_eq!(v["total_pruned"], 2);
        assert_eq!(v["policy"]["retention_days"], 30);
        assert_eq!(v["policy"]["snapshot_retention_days"], 365);

        let events = json_body(&get_req(&api, "/api/v1/usage/events"));
        assert_eq!(events["count"], 1);
        assert_eq!(events["events"][0]["id"], "new");
        let snaps = json_body(&get_req(&api, "/api/v1/usage/snapshots"));
        assert_eq!(snaps["count"], 1);
        assert_eq!(snaps["snapshots"][0]["observed_at"], "2999-01-01T00:00:00Z");
    }

    fn usage_fixture_text(name: &str) -> String {
        let source = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../umr-adapters/tests/fixtures/usage")
            .join(name);
        fs::read_to_string(&source).expect("read usage fixture")
    }

    fn stage_file(home: &std::path::Path, relative: &str, content: &str) {
        let path = home.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create fixture parent");
        }
        fs::write(path, content).expect("write fixture");
    }

    fn stage_pi_main(home: &std::path::Path) {
        stage_file(
            home,
            ".pi/agent/sessions/--home-dev-demo-project--/2026-12-20T09-00-00-000Z_11111111-1111-4111-8111-111111111111.jsonl",
            &usage_fixture_text("pi_v3_main.jsonl"),
        );
    }

    fn enable_import_agent_sessions(api: &Api) {
        let resp = put_json(
            api,
            "/api/v1/settings",
            json!({"confirm": true, "usage": {"import_agent_sessions": true}}),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
    }

    #[test]
    fn ingest_run_dry_run_apply_dedupe_and_gates() {
        let (dir, api) = usage_api("ingest-run");
        stage_pi_main(&dir.path);

        // Dry run needs no confirm and writes nothing, even with opt-in off.
        let resp = post_json(
            &api,
            "/api/v1/usage/ingest/run",
            json!({"adapter": "pi", "dry_run": true}),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["dry_run"], true);
        assert_eq!(v["recorded"], false);
        let adapters = v["adapters"].as_array().unwrap();
        assert_eq!(adapters.len(), 1);
        assert_eq!(adapters[0]["adapter_id"], "pi");
        assert_eq!(adapters[0]["detection"]["status"], "available");
        assert_eq!(adapters[0]["events_parsed"], 5);
        assert_eq!(adapters[0]["inserted"], 0);
        assert_eq!(adapters[0]["duplicates"], 0);
        assert_eq!(adapters[0]["skipped"], 5);
        assert_eq!(adapters[0]["malformed"], 0);
        assert_eq!(v["totals"]["parsed"], 5);
        assert_eq!(v["totals"]["inserted"], 0);
        assert_eq!(
            json_body(&get_req(&api, "/api/v1/usage/events"))["count"],
            0
        );

        // Non-dry-run without confirm -> 400, nothing written.
        let resp = post_json(&api, "/api/v1/usage/ingest/run", json!({"adapter": "pi"}));
        assert_eq!(resp.status, 400);
        assert_eq!(json_body(&resp)["error"]["type"], "confirmation_required");
        assert_eq!(
            json_body(&get_req(&api, "/api/v1/usage/events"))["count"],
            0
        );

        // Opt-in setting disabled -> 409 with clear message, no writes.
        let resp = post_json(
            &api,
            "/api/v1/usage/ingest/run",
            json!({"adapter": "pi", "confirm": true}),
        );
        assert_eq!(resp.status, 409);
        let err = json_body(&resp);
        assert_eq!(err["error"]["type"], "import_agent_sessions_disabled");
        assert!(err["error"]["message"]
            .as_str()
            .unwrap()
            .contains("import_agent_sessions"));
        assert_eq!(
            json_body(&get_req(&api, "/api/v1/usage/events"))["count"],
            0
        );

        enable_import_agent_sessions(&api);

        // Apply -> events inserted, health + compatibility recorded.
        let resp = post_json(
            &api,
            "/api/v1/usage/ingest/run",
            json!({"adapter": "pi", "confirm": true}),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let text = body_text(&resp);
        assert!(!text.contains("UMR_PROMPT_CANARY_SYNTHETIC"));
        let v = json_body(&resp);
        assert_eq!(v["dry_run"], false);
        assert_eq!(v["recorded"], true);
        assert_eq!(v["adapters"][0]["inserted"], 5);
        assert_eq!(v["adapters"][0]["duplicates"], 0);
        assert_eq!(v["adapters"][0]["health"]["status"], "ok");
        assert_eq!(
            v["adapters"][0]["health"]["schema_version"],
            "pi-session-jsonl-v3"
        );
        assert_eq!(v["totals"]["inserted"], 5);
        assert_eq!(
            json_body(&get_req(&api, "/api/v1/usage/events"))["count"],
            5
        );
        let health = api
            .usage_store()
            .get_adapter_health("pi")
            .unwrap()
            .expect("stored adapter health");
        assert_eq!(health.status.as_deref(), Some("ok"));
        assert_eq!(health.ok_count, 5);
        assert!(api.usage_store().get_compatibility("pi").unwrap().is_some());

        // Re-run -> duplicates only, counts stable.
        let resp = post_json(
            &api,
            "/api/v1/usage/ingest/run",
            json!({"adapter": "pi", "confirm": true}),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["adapters"][0]["events_parsed"], 5);
        assert_eq!(v["adapters"][0]["inserted"], 0);
        assert_eq!(v["adapters"][0]["duplicates"], 5);
        assert_eq!(
            json_body(&get_req(&api, "/api/v1/usage/events"))["count"],
            5
        );

        // Canary never reaches the operational DB bytes or events API.
        let db_bytes = fs::read(api.operations_db_path()).expect("read ops db");
        assert!(!String::from_utf8_lossy(&db_bytes).contains("UMR_PROMPT_CANARY_SYNTHETIC"));
        assert!(!body_text(&get_req(&api, "/api/v1/usage/events"))
            .contains("UMR_PROMPT_CANARY_SYNTHETIC"));
    }

    #[test]
    fn ingest_run_unknown_adapter_missing_home_and_malformed_counts() {
        let (dir, api) = usage_api("ingest-run-validation");
        let resp = post_json(
            &api,
            "/api/v1/usage/ingest/run",
            json!({"adapter": "nope", "dry_run": true}),
        );
        assert_eq!(resp.status, 400);
        let msg = json_body(&resp)["error"]["message"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(msg.contains("pi") && msg.contains("claude-code") && msg.contains("antigravity"));

        // All adapters on an empty home -> NoData entries, zero events.
        let empty = TempDir::new("ingest-empty-home");
        let resp = post_json(
            &api,
            "/api/v1/usage/ingest/run",
            json!({"adapter": "all", "home": empty.path.to_string_lossy(), "dry_run": true}),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        let adapters = v["adapters"].as_array().unwrap();
        assert_eq!(adapters.len(), adapter_ids().len());
        for adapter in adapters {
            let id = adapter["adapter_id"].as_str().unwrap_or_default();
            if id == "devin" {
                // Cloud-only agent: no local log source implemented.
                assert_eq!(adapter["detection"]["status"], "unsupported", "{id}");
            } else {
                assert_eq!(adapter["detection"]["status"], "no_data", "{id}");
            }
            assert!(adapter["detection"]["reason"].is_string(), "{id}");
            assert_eq!(adapter["events_parsed"], 0, "{id}");
        }
        assert_eq!(v["totals"]["parsed"], 0);

        // Malformed Pi fixture -> parsed 2, skipped 4, malformed 2.
        stage_file(
            &dir.path,
            ".pi/agent/sessions/--home-dev-demo-project--/malformed.jsonl",
            &usage_fixture_text("pi_v3_malformed.jsonl"),
        );
        let resp = post_json(
            &api,
            "/api/v1/usage/ingest/run",
            json!({"adapter": "pi", "dry_run": true}),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["adapters"][0]["events_parsed"], 2);
        assert_eq!(v["adapters"][0]["skipped"], 4);
        assert_eq!(v["adapters"][0]["malformed"], 2);
    }

    #[test]
    fn ingest_run_respects_record_usage_history_master_switch() {
        let (dir, api) = usage_api("ingest-run-master-switch");
        stage_pi_main(&dir.path);
        enable_import_agent_sessions(&api);
        let resp = put_json(
            &api,
            "/api/v1/settings",
            json!({"confirm": true, "record_usage_history": false}),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));

        let resp = post_json(
            &api,
            "/api/v1/usage/ingest/run",
            json!({"adapter": "pi", "confirm": true}),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["recorded"], false);
        assert_eq!(v["adapters"][0]["events_parsed"], 5);
        assert_eq!(v["adapters"][0]["inserted"], 0);
        assert_eq!(v["adapters"][0]["duplicates"], 0);
        assert_eq!(
            json_body(&get_req(&api, "/api/v1/usage/events"))["count"],
            0
        );
        assert!(api
            .usage_store()
            .get_adapter_health("pi")
            .unwrap()
            .is_none());
    }

    #[test]
    fn integrations_include_all_registered_adapters() {
        let (_dir, api) = usage_api("integrations-all-adapters");
        let resp = get_req(&api, "/api/v1/usage/integrations");
        assert_eq!(resp.status, 200);
        let v = json_body(&resp);
        let list = v["integrations"].as_array().expect("integrations array");
        assert_eq!(v["count"], list.len());
        assert_eq!(list.len(), 24, "expected 8 adapters + 16 ecosystem rows");
        let ids: BTreeSet<&str> = list.iter().filter_map(|r| r["agent_id"].as_str()).collect();
        assert_eq!(ids.len(), 24, "duplicate agent ids in integrations");
        for expected in adapter_ids() {
            assert!(ids.contains(expected), "missing adapter {expected}");
        }
        assert!(ids.contains("copilot-cli"));
        assert!(ids.contains("antigravity"));
        assert!(ids.contains("cursor"));
        assert!(ids.contains("qwen-code"));
        for rec in list {
            assert!(!rec["integration_methods"].as_array().unwrap().is_empty());
            assert!(!rec["operating_systems"].as_array().unwrap().is_empty());
            assert!(!rec["supported_versions"].as_array().unwrap().is_empty());
            assert!(!rec["telemetry_fields"].as_array().unwrap().is_empty());
            assert!(!rec["docs_links"].as_array().unwrap().is_empty());
            let record: umr_usage::compat::CompatibilityRecord =
                serde_json::from_value(rec.clone()).expect("compatibility record shape");
            assert!(
                record.validate().is_ok(),
                "invalid record {}",
                record.agent_id
            );
        }

        // Stored records override built-in/ecosystem rows by adapter id.
        let mut cursor_override = umr_adapters::usage::all_compatibility_records()
            .into_iter()
            .find(|r| r.agent_id == "cursor")
            .expect("cursor row");
        cursor_override.last_verified = Some("2999-01-01".to_string());
        api.usage_store()
            .upsert_compatibility(cursor_override)
            .expect("store override");
        let resp = get_req(&api, "/api/v1/usage/integrations");
        let v = json_body(&resp);
        let list = v["integrations"].as_array().expect("integrations array");
        assert_eq!(v["count"], 24);
        assert_eq!(list.len(), 24);
        let cursor = list
            .iter()
            .find(|r| r["agent_id"] == "cursor")
            .expect("cursor row");
        assert_eq!(cursor["last_verified"], "2999-01-01");
    }

    // -- OpenRouter API route tests -----------------------------------------

    #[derive(Debug, Clone)]
    struct FakeReq {
        method: String,
        url: String,
        headers: Vec<(String, String)>,
        body: Value,
    }

    struct OrFakeHttp {
        routes: Mutex<Vec<(String, u16, String)>>,
        requests: Mutex<Vec<FakeReq>>,
    }

    impl OrFakeHttp {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                routes: Mutex::new(Vec::new()),
                requests: Mutex::new(Vec::new()),
            })
        }

        fn set_route(&self, pattern: &str, status: u16, body: &str) {
            let mut routes = self.routes.lock().unwrap();
            if let Some(route) = routes.iter_mut().find(|r| r.0 == pattern) {
                route.1 = status;
                route.2 = body.to_string();
            } else {
                routes.push((pattern.to_string(), status, body.to_string()));
            }
        }

        fn requests(&self) -> Vec<FakeReq> {
            self.requests.lock().unwrap().clone()
        }

        fn request_count(&self) -> usize {
            self.requests.lock().unwrap().len()
        }

        fn handle(
            &self,
            method: &str,
            url: &str,
            headers: &[(String, String)],
            body: Value,
        ) -> Result<BillingHttpResponse, BillingError> {
            self.requests.lock().unwrap().push(FakeReq {
                method: method.to_string(),
                url: url.to_string(),
                headers: headers.to_vec(),
                body,
            });
            let routes = self.routes.lock().unwrap();
            let Some(route) = routes.iter().find(|r| url.contains(r.0.as_str())) else {
                return Err(BillingError::Http(
                    "unexpected request in fake OpenRouter http".to_string(),
                ));
            };
            Ok(BillingHttpResponse {
                status: route.1,
                headers: Vec::new(),
                body: route.2.clone(),
            })
        }
    }

    impl BillingHttp for OrFakeHttp {
        fn get(
            &self,
            url: &str,
            headers: &[(String, String)],
        ) -> Result<BillingHttpResponse, BillingError> {
            self.handle("GET", url, headers, Value::Null)
        }

        fn post_json(
            &self,
            url: &str,
            headers: &[(String, String)],
            body: &Value,
        ) -> Result<BillingHttpResponse, BillingError> {
            self.handle("POST", url, headers, body.clone())
        }
    }

    fn or_api(label: &str) -> (TempDir, Api, Arc<OrFakeHttp>, Arc<InMemorySecretStore>) {
        let dir = TempDir::new(label);
        let reg_path = dir.path.join("registry.jsonc");
        umr_config::save_registry(&reg_path, &Registry::new(), "  ").expect("save registry");
        let http = OrFakeHttp::new();
        let backend = Arc::new(InMemorySecretStore::new());
        let api = Api::with_home(&reg_path, &dir.path)
            .with_openrouter_http(http.clone())
            .with_secrets_backend(backend.clone());
        (dir, api, http, backend)
    }

    fn or_seed_secret(backend: &InMemorySecretStore, key: &str, value: &str) {
        SecretStoreBackend::write(backend, SecretStore::Keychain, key, value)
            .expect("write secret");
    }

    fn or_connect(api: &Api, secret_ref: &str, kind: &str) -> HttpResponse {
        post_json(
            api,
            "/api/v1/usage/openrouter/connect",
            json!({"secret_ref": secret_ref, "kind": kind, "confirm": true}),
        )
    }

    #[test]
    fn opencode_go_poll_stores_snapshots_and_health() {
        let (dir, api, http, _backend) = or_api("opencode-go-poll");
        let cred_dir = dir
            .path
            .join(".local")
            .join("share")
            .join("opencode-console");
        std::fs::create_dir_all(&cred_dir).unwrap();
        std::fs::write(
            cred_dir.join("credential.json"),
            r#"{"access":"oc_test_token","expires":9999999999999}"#,
        )
        .unwrap();
        http.set_route(
            "inference/go/v1/usage",
            200,
            include_str!("../../umr-adapters/tests/fixtures/usage/opencode_go_usage.json"),
        );
        let resp = post_json(&api, "/api/v1/usage/opencode-go/poll", json!({}));
        assert_eq!(
            resp.status,
            200,
            "body: {}",
            String::from_utf8_lossy(&resp.body)
        );
        let v = json_body(&resp);
        assert_eq!(v["recorded"], true);
        assert_eq!(v["snapshots"], 3);
        assert_eq!(v["inserted"], 3);
        assert!(v["error"].is_null());
        assert!(v["health"].is_object());
        assert!(http.request_count() >= 1);
        let snaps = api
            .usage_store()
            .latest_allowance_snapshots("opencode-go")
            .unwrap();
        assert!(!snaps.is_empty());
    }

    fn delete_json(api: &Api, path: &str, body: Value) -> HttpResponse {
        let bytes = body.to_string().into_bytes();
        let headers = vec![
            ("content-length".to_string(), bytes.len().to_string()),
            ("content-type".to_string(), "application/json".to_string()),
        ];
        api.handle(&HttpRequest {
            method: "DELETE".to_string(),
            path: path.to_string(),
            headers,
            body: bytes,
        })
    }

    fn yesterday_utc() -> String {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let day = secs / 86_400 - 1;
        umr_usage::event::format_rfc3339_utc(day * 86_400)[..10].to_string()
    }

    #[test]
    fn openrouter_status_connect_secret_ref_only_and_env_ref() {
        let (dir, api, http, backend) = or_api("or-status-connect");
        http.set_route("/key", 200, OR_FIX_KEY);
        let canary = "sk-or-v1-OR_API_CONNECT_CANARY_9f3a";

        // Unconfigured status: 200 with explicit not-connected shape.
        let resp = get_req(&api, "/api/v1/usage/openrouter/status");
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["configured"], false);
        assert!(v["secret_ref"].is_null());
        assert_eq!(v["auth_status"], "not_connected");
        assert!(v["note"].as_str().unwrap().contains("optional"));
        assert_eq!(http.request_count(), 0);

        // Alias GET /connection returns the same unconfigured shape.
        let resp = get_req(&api, "/api/v1/usage/openrouter/connection");
        assert_eq!(resp.status, 200);
        assert_eq!(json_body(&resp)["configured"], false);

        // Confirmation required on connect.
        let resp = post_json(
            &api,
            "/api/v1/usage/openrouter/connect",
            json!({"secret_ref": "keychain:umr/test/or", "kind": "inference"}),
        );
        assert_eq!(resp.status, 400);
        assert_eq!(json_body(&resp)["error"]["type"], "confirmation_required");

        // Raw key rejected before any secret write or network call.
        let resp = post_json(
            &api,
            "/api/v1/usage/openrouter/connect",
            json!({"secret_ref": canary, "kind": "inference", "confirm": true}),
        );
        assert_eq!(resp.status, 400);
        assert!(!body_text(&resp).contains(canary));
        assert_eq!(http.request_count(), 0);

        // Keychain SecretRef: secret resolved in memory, only ref stored.
        or_seed_secret(&backend, "umr/test/or-inference", canary);
        let resp = or_connect(&api, "keychain:umr/test/or-inference", "inference");
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["configured"], true);
        assert_eq!(v["secret_ref"], "keychain:umr/test/or-inference");
        assert_eq!(v["credential_ref"], "keychain:umr/test/or-inference");
        assert_eq!(v["kind"], "inference");
        assert_eq!(v["auth_status"], "ok");
        assert_eq!(v["status"], "active");
        assert!(v["last_checked"].is_string());
        assert!(!body_text(&resp).contains(canary));
        assert_eq!(http.request_count(), 1);
        let req = &http.requests()[0];
        assert_eq!(req.method, "GET");
        assert!(req.url.ends_with("/key"));
        assert!(req
            .headers
            .iter()
            .any(|(k, val)| k == "Authorization" && val == &format!("Bearer {canary}")));
        assert!(req.body.is_null());

        // Persisted connection stores only the reference; DB bytes have no key.
        let stored = api.usage_store().list_openrouter_connections().unwrap();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].secret_ref, "keychain:umr/test/or-inference");
        let db_bytes = fs::read(api.operations_db_path()).expect("read ops db");
        assert!(!String::from_utf8_lossy(&db_bytes).contains(canary));

        // Status read is read-only (no extra network request).
        let before = http.request_count();
        let resp = get_req(&api, "/api/v1/usage/openrouter/status");
        assert_eq!(resp.status, 200);
        let v = json_body(&resp);
        assert_eq!(v["auth_status"], "ok");
        assert!(!v["last_checked"].as_str().unwrap().is_empty());
        assert!(!body_text(&resp).contains(canary));
        assert_eq!(http.request_count(), before);

        // Environment ref rotates to a new env variable resolved directly.
        let env_name = format!("UMR_API_TEST_OR_ENV_{}", std::process::id());
        let env_canary = "sk-or-v1-OR_API_ENV_CANARY_7b2c";
        std::env::set_var(&env_name, env_canary);
        let resp = post_json(
            &api,
            "/api/v1/usage/openrouter/rotate",
            json!({
                "secret_ref": format!("environment:{env_name}"),
                "kind": "inference",
                "confirm": true
            }),
        );
        std::env::remove_var(&env_name);
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["secret_ref"], format!("environment:{env_name}"));
        assert_eq!(v["auth_status"], "ok");
        assert!(v["rotated_at"].is_string());
        assert!(!body_text(&resp).contains(env_canary));
        assert!(!body_text(&resp).contains(canary));
        let last_req = http.requests().last().cloned().unwrap();
        assert!(last_req
            .headers
            .iter()
            .any(|(k, val)| k == "Authorization" && val == &format!("Bearer {env_canary}")));
        let db_bytes = fs::read(dir.path.join("operations.sqlite")).unwrap_or_default();
        assert!(!String::from_utf8_lossy(&db_bytes).contains(env_canary));
    }

    #[test]
    fn openrouter_connect_auth_health_missing_unauthorized_insufficient_scope() {
        let (_dir, api, http, backend) = or_api("or-auth-health");
        let canary = "sk-or-v1-OR_API_AUTH_CANARY_5c1d";
        or_seed_secret(&backend, "umr/test/or-401", canary);
        or_seed_secret(&backend, "umr/test/or-403", canary);

        // Missing secret: stored connection reports missing auth status, no network call.
        let resp = or_connect(&api, "keychain:umr/test/or-missing", "inference");
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["auth_status"], "missing");
        assert_eq!(v["status"], "auth_error");
        assert!(v["last_error"].is_string());
        assert!(!body_text(&resp).contains(canary));
        assert_eq!(http.request_count(), 0);

        // 401 -> unauthorized.
        http.set_route("/key", 401, r#"{"error":{"message":"canary body"}}"#);
        let resp = or_connect(&api, "keychain:umr/test/or-401", "inference");
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["auth_status"], "unauthorized");
        assert_eq!(v["status"], "auth_error");
        assert!(!body_text(&resp).contains(canary));
        assert!(!body_text(&resp).contains("canary body"));

        // 403 -> insufficient_scope (management key).
        http.set_route("/key", 403, r#"{"error":{"message":"scope"}}"#);
        let resp = or_connect(&api, "keychain:umr/test/or-403", "management");
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["auth_status"], "insufficient_scope");
        assert_eq!(v["status"], "auth_error");
        assert_eq!(v["kind"], "management");
        assert!(!body_text(&resp).contains(canary));
    }

    #[test]
    fn openrouter_rotate_revoke_blocks_calls_and_secrets_never_leak() {
        let (dir, api, http, backend) = or_api("or-rotate-revoke");
        http.set_route("/key", 200, OR_FIX_KEY);
        http.set_route("/generation", 200, OR_FIX_GENERATION);
        let canary1 = "sk-or-v1-OR_API_ROTATE_ONE_1111";
        let canary2 = "sk-or-v1-OR_API_ROTATE_TWO_2222";
        or_seed_secret(&backend, "umr/test/or-one", canary1);
        or_seed_secret(&backend, "umr/test/or-two", canary2);

        let resp = or_connect(&api, "keychain:umr/test/or-one", "inference");
        assert_eq!(resp.status, 200, "{}", body_text(&resp));

        // Read generation works with the configured connection.
        let resp = get_req(
            &api,
            "/api/v1/usage/openrouter/generation?id=gen-synth-or-credit-0001",
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        assert!(!body_text(&resp).contains(canary1));

        // Rotate requires confirm; updates reference and revalidates.
        let resp = post_json(
            &api,
            "/api/v1/usage/openrouter/rotate",
            json!({"secret_ref": "keychain:umr/test/or-two", "kind": "inference"}),
        );
        assert_eq!(resp.status, 400);
        let resp = post_json(
            &api,
            "/api/v1/usage/openrouter/rotate",
            json!({"secret_ref": "keychain:umr/test/or-two", "kind": "inference", "confirm": true}),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["secret_ref"], "keychain:umr/test/or-two");
        assert_eq!(v["auth_status"], "ok");
        assert!(v["rotated_at"].is_string());
        assert!(!body_text(&resp).contains(canary1));
        assert!(!body_text(&resp).contains(canary2));
        let last = http.requests().last().cloned().unwrap();
        assert!(last
            .headers
            .iter()
            .any(|(k, val)| k == "Authorization" && val == &format!("Bearer {canary2}")));

        // Revoke requires confirm; DELETE /connection alias also works.
        let resp = delete_json(&api, "/api/v1/usage/openrouter/connection", json!({}));
        assert_eq!(resp.status, 400);
        let resp = delete_json(
            &api,
            "/api/v1/usage/openrouter/connection",
            json!({"confirm": true}),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["status"], "revoked");
        assert_eq!(v["revoked"], true);
        assert!(v["revoked_at"].is_string());
        assert!(v["note"]
            .as_str()
            .unwrap()
            .contains("no OpenRouter-side key"));
        assert!(!body_text(&resp).contains(canary1));
        assert!(!body_text(&resp).contains(canary2));

        // Subsequent calls are blocked without any network call.
        let before = http.request_count();
        let resp = get_req(
            &api,
            "/api/v1/usage/openrouter/generation?id=gen-synth-or-credit-0001",
        );
        assert_eq!(resp.status, 409, "{}", body_text(&resp));
        assert_eq!(json_body(&resp)["error"]["type"], "connection_revoked");
        assert!(!body_text(&resp).contains(canary2));
        let resp = post_json(
            &api,
            "/api/v1/usage/openrouter/rotate",
            json!({"secret_ref": "keychain:umr/test/or-one", "confirm": true}),
        );
        assert_eq!(resp.status, 409);
        assert_eq!(http.request_count(), before);

        // Status reports revoked; POST /revoke alias also handled.
        let resp = get_req(&api, "/api/v1/usage/openrouter/status");
        let v = json_body(&resp);
        assert_eq!(v["status"], "revoked");
        assert_eq!(v["auth_status"], "revoked");
        assert_eq!(v["revoked"], true);
        let resp = post_json(
            &api,
            "/api/v1/usage/openrouter/revoke",
            json!({"confirm": true}),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        assert_eq!(http.request_count(), before);

        let db_bytes = fs::read(dir.path.join("operations.sqlite")).unwrap_or_default();
        let text = String::from_utf8_lossy(&db_bytes);
        assert!(!text.contains(canary1));
        assert!(!text.contains(canary2));
    }

    #[test]
    fn openrouter_generation_get_read_only_and_lookup_enrich_idempotent() {
        let (_dir, api, http, backend) = or_api("or-generation");
        http.set_route("/key", 200, OR_FIX_KEY);
        http.set_route("/generation", 200, OR_FIX_GENERATION);
        let canary = "sk-or-v1-OR_API_GEN_CANARY_3333";
        or_seed_secret(&backend, "umr/test/or-gen", canary);
        let resp = or_connect(&api, "keychain:umr/test/or-gen", "inference");
        assert_eq!(resp.status, 200, "{}", body_text(&resp));

        // GET generation is read-only (no event/link writes).
        let resp = get_req(
            &api,
            "/api/v1/usage/openrouter/generation?id=gen-synth-or-credit-0001",
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["generation"]["model"], "example/model-beta");
        assert_eq!(v["generation"]["provider_name"], "Example Provider Alpha");
        assert_eq!(v["generation"]["native_tokens_prompt"], 1500);
        assert_eq!(v["generation"]["native_tokens_completion"], 420);
        assert!(v["generation"]["provider_responses"].is_array());
        assert!(!body_text(&resp).contains(canary));
        assert_eq!(
            api.usage_store()
                .query_events(&UsageQuery::default())
                .unwrap()
                .len(),
            0
        );
        assert!(api
            .usage_store()
            .list_generation_links(None, 10)
            .unwrap()
            .is_empty());

        // Missing id -> 400; upstream 404 maps to structured 404.
        let resp = get_req(&api, "/api/v1/usage/openrouter/generation");
        assert_eq!(resp.status, 400);
        http.set_route("/generation", 404, r#"{"error":{"message":"not found"}}"#);
        let resp = get_req(
            &api,
            "/api/v1/usage/openrouter/generation?id=gen-synth-missing",
        );
        assert_eq!(resp.status, 404, "{}", body_text(&resp));
        assert_eq!(json_body(&resp)["error"]["type"], "not_found_error");
        assert!(!body_text(&resp).contains(canary));
        http.set_route("/generation", 200, OR_FIX_GENERATION);

        // Dry-run lookup (enrich:false) needs no confirm and writes nothing.
        let resp = post_json(
            &api,
            "/api/v1/usage/openrouter/generation/lookup",
            json!({"generation_id": "gen-synth-or-credit-0001", "enrich": false}),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["dry_run"], true);
        assert_eq!(v["generation"]["id"], "gen-synth-or-credit-0001");
        assert_eq!(
            api.usage_store()
                .query_events(&UsageQuery::default())
                .unwrap()
                .len(),
            0
        );
        assert!(api
            .usage_store()
            .list_generation_links(None, 10)
            .unwrap()
            .is_empty());

        // Enriching lookup requires confirm.
        let resp = post_json(
            &api,
            "/api/v1/usage/openrouter/generation/lookup",
            json!({"generation_id": "gen-synth-or-credit-0001"}),
        );
        assert_eq!(resp.status, 400);
        assert_eq!(json_body(&resp)["error"]["type"], "confirmation_required");

        let resp = post_json(
            &api,
            "/api/v1/usage/openrouter/generation/lookup",
            json!({"generation_id": "gen-synth-or-credit-0001", "confirm": true}),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["outcome"], "created");
        assert_eq!(v["created_event"], true);
        assert_eq!(v["lookup_status"], "enriched");
        assert!(!body_text(&resp).contains(canary));
        assert_eq!(
            api.usage_store()
                .query_events(&UsageQuery::default())
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            api.usage_store()
                .list_generation_links(None, 10)
                .unwrap()
                .len(),
            1
        );

        // Duplicate lookup is idempotent: no duplicate event or link.
        let resp = post_json(
            &api,
            "/api/v1/usage/openrouter/generation/lookup",
            json!({"generation_id": "gen-synth-or-credit-0001", "confirm": true}),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        assert_eq!(
            api.usage_store()
                .query_events(&UsageQuery::default())
                .unwrap()
                .len(),
            1
        );
        let links = api.usage_store().list_generation_links(None, 10).unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].lookup_status, "enriched");
    }

    #[test]
    fn openrouter_activity_sync_confirm_aggregates_and_outside_window() {
        let (_dir, api, http, backend) = or_api("or-activity");
        http.set_route("/key", 200, OR_FIX_KEY);
        http.set_route("/activity", 200, OR_FIX_ACTIVITY);
        let canary = "sk-or-v1-OR_API_ACTIVITY_CANARY_4444";
        or_seed_secret(&backend, "umr/test/or-mgmt", canary);

        // Inference connection cannot call management-only activity endpoints.
        let resp = or_connect(&api, "keychain:umr/test/or-mgmt", "inference");
        assert_eq!(resp.status, 200);
        let resp = post_json(
            &api,
            "/api/v1/usage/openrouter/activity/sync",
            json!({"confirm": true, "from": "2026-12-19", "to": "2026-12-19"}),
        );
        assert_eq!(resp.status, 403, "{}", body_text(&resp));
        assert_eq!(json_body(&resp)["error"]["type"], "insufficient_scope");

        // Management connection: activity sync requires confirm.
        let resp = post_json(
            &api,
            "/api/v1/usage/openrouter/rotate",
            json!({"secret_ref": "keychain:umr/test/or-mgmt", "kind": "management", "confirm": true}),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        assert_eq!(json_body(&resp)["kind"], "management");
        let resp = post_json(
            &api,
            "/api/v1/usage/openrouter/activity/sync",
            json!({"from": "2026-12-19", "to": "2026-12-19"}),
        );
        assert_eq!(resp.status, 400);
        assert_eq!(json_body(&resp)["error"]["type"], "confirmation_required");

        let day = yesterday_utc();
        let resp = post_json(
            &api,
            "/api/v1/usage/openrouter/activity/sync",
            json!({"confirm": true, "from": day, "to": day}),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["status"], "ok");
        assert_eq!(v["imported"], 4);
        assert_eq!(v["duplicates"], 0);
        assert_eq!(v["is_aggregate_only"], true);
        assert_eq!(v["range"]["from"], day);
        assert!(!body_text(&resp).contains(canary));
        // Aggregates never become request events.
        assert_eq!(
            api.usage_store()
                .query_events(&UsageQuery::default())
                .unwrap()
                .len(),
            0
        );

        // GET /activity lists stored aggregates with is_aggregate=true.
        let resp = get_req(&api, "/api/v1/usage/openrouter/activity");
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        let rows = v["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(v["is_aggregate_only"], true);
        assert!(rows.iter().all(|r| r["is_aggregate"] == true));
        assert_eq!(v["aggregates"].as_array().unwrap().len(), 4);
        let total_requests: u64 = rows.iter().filter_map(|r| r["requests"].as_u64()).sum();
        assert_eq!(total_requests, 8);
        let resp = get_req(
            &api,
            "/api/v1/usage/openrouter/activity?from=2026-12-18&to=2026-12-18",
        );
        assert_eq!(json_body(&resp)["rows"].as_array().unwrap().len(), 2);

        // Re-sync dedupes (no growth).
        let resp = post_json(
            &api,
            "/api/v1/usage/openrouter/activity/sync",
            json!({"confirm": true, "from": day, "to": day}),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["imported"], 0);
        assert_eq!(v["duplicates"], 4);
        assert_eq!(
            api.usage_store()
                .query_activity_aggregates(&OpenRouterAggregateQuery::default())
                .unwrap()
                .len(),
            4
        );

        // Out-of-window range is explicit, never an empty success; no network call.
        let before = http.request_count();
        let resp = post_json(
            &api,
            "/api/v1/usage/openrouter/sync-activity",
            json!({"confirm": true, "from": "2020-01-01", "to": "2020-01-02"}),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["status"], "outside_api_window");
        assert_eq!(v["imported"], 0);
        assert_eq!(v["outside_window"].as_array().unwrap().len(), 2);
        assert_eq!(http.request_count(), before);
    }

    #[test]
    fn openrouter_credits_sync_snapshot_dedupe_and_grants() {
        let (_dir, api, http, backend) = or_api("or-credits");
        http.set_route("/key", 200, OR_FIX_KEY);
        http.set_route("/credits", 200, OR_FIX_CREDITS);
        let canary = "sk-or-v1-OR_API_CREDITS_CANARY_5555";
        or_seed_secret(&backend, "umr/test/or-cred", canary);
        let resp = or_connect(&api, "keychain:umr/test/or-cred", "inference");
        assert_eq!(resp.status, 200, "{}", body_text(&resp));

        let resp = get_req(&api, "/api/v1/usage/openrouter/credits");
        assert_eq!(resp.status, 200);
        let v = json_body(&resp);
        assert!(v["snapshots"].as_array().unwrap().is_empty());
        assert!(v["latest"].is_null());
        assert_eq!(v["snapshot_count"], 0);

        let resp = post_json(&api, "/api/v1/usage/openrouter/credits/sync", json!({}));
        assert_eq!(resp.status, 400);
        assert_eq!(json_body(&resp)["error"]["type"], "confirmation_required");

        let resp = post_json(
            &api,
            "/api/v1/usage/openrouter/credits/sync",
            json!({"confirm": true}),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["inserted"], true);
        assert_eq!(v["duplicate"], false);
        assert_eq!(v["snapshot"]["currency"], "USD");
        assert_eq!(v["snapshot"]["total_credits_nanos"], 100_000_000_000_i64);
        assert_eq!(v["snapshot"]["total_usage_nanos"], 42_500_000_000_i64);
        assert_eq!(v["snapshot"]["remaining_credit_nanos"], 57_500_000_000_i64);
        assert_eq!(v["snapshot"]["grant_credits_nanos"], 5_000_000_000_i64);
        assert_eq!(v["snapshot"]["grant_usage_nanos"], 1_250_000_000_i64);
        assert_eq!(v["key"]["inserted"], true);
        assert!(!body_text(&resp).contains(canary));

        let resp = get_req(&api, "/api/v1/usage/openrouter/credits");
        let v = json_body(&resp);
        assert_eq!(v["snapshots"].as_array().unwrap().len(), 1);
        assert_eq!(v["latest"]["remaining_credit_nanos"], 57_500_000_000_i64);
        assert_eq!(v["latest"]["grant_credits_nanos"], 5_000_000_000_i64);
        assert_eq!(v["has_grants"], true);
        assert_eq!(v["snapshot_count"], 1);
        assert!(!body_text(&resp).contains(canary));

        // Same-minute re-sync is deduped (no growth).
        let resp = post_json(
            &api,
            "/api/v1/usage/openrouter/credits/sync",
            json!({"confirm": true}),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["inserted"], false);
        assert_eq!(v["duplicate"], true);
        let resp = get_req(&api, "/api/v1/usage/openrouter/credits");
        assert_eq!(json_body(&resp)["snapshots"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn openrouter_purchases_validation_list_and_currency_separation() {
        let (_dir, api, _http, _backend) = or_api("or-purchases");

        let resp = post_json(
            &api,
            "/api/v1/usage/openrouter/purchases",
            json!({"purchased_at": "2026-12-20", "credit_amount_nanos": 1000, "currency": "USD"}),
        );
        assert_eq!(resp.status, 400);
        assert_eq!(json_body(&resp)["error"]["type"], "confirmation_required");

        for bad in [
            json!({"confirm": true, "purchased_at": "2026-12-20", "credit_amount_nanos": 0, "currency": "USD"}),
            json!({"confirm": true, "purchased_at": "2026-12-20", "credit_amount_nanos": 1000, "platform_fee_nanos": -1, "currency": "USD"}),
            json!({"confirm": true, "purchased_at": "2026-12-20", "credit_amount_nanos": 1000, "currency": ""}),
            json!({"confirm": true, "purchased_at": "not-a-date", "credit_amount_nanos": 1000, "currency": "USD"}),
            json!({"confirm": true, "purchased_at": "2026-12-20", "credit_amount_nanos": 1000, "currency": "USD", "source": "bogus"}),
        ] {
            let resp = post_json(&api, "/api/v1/usage/openrouter/purchases", bad);
            assert_eq!(resp.status, 400, "{}", body_text(&resp));
        }

        // Valid manual purchase with fee; total derived by the service.
        let resp = post_json(
            &api,
            "/api/v1/usage/openrouter/purchases",
            json!({
                "confirm": true,
                "purchased_at": "2026-12-20",
                "credit_amount_nanos": 10_000_000_000_i64,
                "platform_fee_nanos": 500_000_000_i64,
                "currency": "usd",
                "source": "manual",
                "external_id": "inv-1",
                "note": "manual top-up"
            }),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["inserted"], true);
        assert_eq!(v["purchase"]["currency"], "USD");
        assert_eq!(v["purchase"]["credit_amount_nanos"], 10_000_000_000_i64);
        assert_eq!(v["purchase"]["platform_fee_nanos"], 500_000_000_i64);
        assert_eq!(v["purchase"]["total_charged_nanos"], 10_500_000_000_i64);
        assert_eq!(v["purchase"]["purchased_at"], "2026-12-20T00:00:00Z");
        assert_eq!(v["purchase"]["notes"], "manual top-up");

        // UI shape with source "mpp" -> "mpp_purchase", EUR kept separate.
        let resp = post_json(
            &api,
            "/api/v1/usage/openrouter/purchases",
            json!({
                "confirm": true,
                "purchased_at": "2026-12-19",
                "credit_amount_nanos": 2_000_000_000_i64,
                "platform_fee_nanos": 0,
                "total_charged_nanos": 2_000_000_000_i64,
                "currency": "EUR",
                "source": "mpp",
                "external_id": "mpp-9"
            }),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["inserted"], true);
        assert_eq!(v["purchase"]["source"], "mpp_purchase");
        assert_eq!(v["purchase"]["currency"], "EUR");

        // Duplicate external id is deduped.
        let resp = post_json(
            &api,
            "/api/v1/usage/openrouter/purchases",
            json!({
                "confirm": true,
                "purchased_at": "2026-12-19",
                "credit_amount_nanos": 2_000_000_000_i64,
                "platform_fee_nanos": 0,
                "total_charged_nanos": 2_000_000_000_i64,
                "currency": "EUR",
                "source": "mpp",
                "external_id": "mpp-9"
            }),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        assert_eq!(json_body(&resp)["duplicate"], true);

        let resp = get_req(&api, "/api/v1/usage/openrouter/purchases");
        assert_eq!(resp.status, 200);
        let v = json_body(&resp);
        assert_eq!(v["purchases"].as_array().unwrap().len(), 2);
        assert_eq!(v["rows"].as_array().unwrap().len(), 2);
        assert_eq!(v["count"], 2);

        let resp = get_req(
            &api,
            "/api/v1/usage/openrouter/purchases?from=2026-12-20&to=2026-12-20",
        );
        let v = json_body(&resp);
        assert_eq!(v["purchases"].as_array().unwrap().len(), 1);
        assert_eq!(v["purchases"][0]["currency"], "USD");

        let resp = get_req(&api, "/api/v1/usage/openrouter/purchases?from=bad");
        assert_eq!(resp.status, 400);
    }

    #[test]
    fn openrouter_reconciliation_totals_discrepancies_currency_and_no_double_count() {
        let (_dir, api, http, backend) = or_api("or-reconcile");
        http.set_route("/key", 200, OR_FIX_KEY);
        http.set_route("/generation", 200, OR_FIX_GENERATION);
        http.set_route("/activity", 200, OR_FIX_ACTIVITY);
        http.set_route("/credits", 200, OR_FIX_CREDITS);
        let canary = "sk-or-v1-OR_API_RECONCILE_CANARY_6666";
        or_seed_secret(&backend, "umr/test/or-rec", canary);
        let resp = or_connect(&api, "keychain:umr/test/or-rec", "inference");
        assert_eq!(resp.status, 200, "{}", body_text(&resp));

        // Generation lookup creates the PAYG ledger event (inference key).
        let resp = post_json(
            &api,
            "/api/v1/usage/openrouter/generation/lookup",
            json!({"generation_id": "gen-synth-or-credit-0001", "confirm": true}),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));

        // Switch to a management key for activity/credits management endpoints.
        let resp = post_json(
            &api,
            "/api/v1/usage/openrouter/rotate",
            json!({"secret_ref": "keychain:umr/test/or-rec", "kind": "management", "confirm": true}),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        assert_eq!(json_body(&resp)["kind"], "management");

        let resp = post_json(
            &api,
            "/api/v1/usage/openrouter/activity/sync",
            json!({"confirm": true, "from": "2026-12-19", "to": "2026-12-19"}),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let resp = post_json(
            &api,
            "/api/v1/usage/openrouter/credits/sync",
            json!({"confirm": true}),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let resp = post_json(
            &api,
            "/api/v1/usage/openrouter/purchases",
            json!({
                "confirm": true,
                "purchased_at": "2026-12-19",
                "credit_amount_nanos": 10_000_000_000_i64,
                "platform_fee_nanos": 500_000_000_i64,
                "currency": "USD",
                "source": "manual",
                "external_id": "inv-rec-1"
            }),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let resp = post_json(
            &api,
            "/api/v1/usage/openrouter/purchases",
            json!({
                "confirm": true,
                "purchased_at": "2026-12-19",
                "credit_amount_nanos": 2_000_000_000_i64,
                "platform_fee_nanos": 0,
                "currency": "EUR",
                "source": "manual",
                "external_id": "inv-rec-eur"
            }),
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));

        let resp = get_req(
            &api,
            "/api/v1/usage/openrouter/reconciliation?from=2026-12-19&to=2026-12-19",
        );
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let text = body_text(&resp);
        assert!(!text.contains(canary));
        let v = json_body(&resp);

        // Per-currency sections; currencies never mixed.
        assert_eq!(
            v["activity"]["usage"]["by_currency"]["USD"]["nanos"],
            4_750_400_i64
        );
        assert!(
            v["activity"]["byok_usage_inference"]["by_currency"]["USD"]["nanos"]
                .as_i64()
                .map(|n| n == 0)
                .unwrap_or(true)
        );
        assert_eq!(
            v["generations"]["recorded_cost"]["by_currency"]["USD"]["nanos"],
            650_400_i64
        );
        assert_eq!(
            v["financials"]["credits_consumed"]["by_currency"]["USD"]["nanos"],
            650_400_i64
        );
        assert_eq!(
            v["credits"]["consumed"]["by_currency"]["USD"]["nanos"],
            650_400_i64
        );
        assert_eq!(
            v["credits"]["remaining_credit"]["by_currency"]["USD"]["nanos"],
            57_500_000_000_i64
        );
        // Anti-double-count: total_spend = credits consumed + BYOK actual
        // (BYOK actual is absent here); purchases/estimates excluded.
        assert_eq!(
            v["financials"]["total_spend"]["by_currency"]["USD"]["nanos"],
            650_400_i64
        );
        assert_eq!(v["total_spend"]["by_currency"]["USD"]["nanos"], 650_400_i64);
        assert!(v["financials"]["total_spend"]["by_currency"]
            .get("EUR")
            .is_none());
        assert_eq!(
            v["financials"]["purchases_total_charged"]["by_currency"]["USD"]["nanos"],
            10_500_000_000_i64
        );
        assert_eq!(
            v["financials"]["purchases_total_charged"]["by_currency"]["EUR"]["nanos"],
            2_000_000_000_i64
        );
        assert_eq!(
            v["financials"]["purchases_platform_fees"]["by_currency"]["USD"]["nanos"],
            500_000_000_i64
        );
        assert_eq!(v["balanced"], false);

        // Discrepancy classes present, including period mismatch and currency mismatch.
        let kinds: Vec<DiscrepancyKind> = v["discrepancies"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|d| serde_json::from_value::<DiscrepancyKind>(d["kind"].clone()).ok())
            .collect();
        assert!(
            kinds.contains(&DiscrepancyKind::PeriodMismatch),
            "{kinds:?}"
        );
        assert!(
            kinds.contains(&DiscrepancyKind::CurrencyMismatch),
            "{kinds:?}"
        );
        assert!(v["comparable_currencies"] == false);

        // Alias /reconcile route works and currency filter echoes.
        let resp = get_req(&api, "/api/v1/usage/openrouter/reconcile?currency=EUR");
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["currency_filter"], "EUR");
    }

    #[test]
    fn openrouter_analytics_meta_cached_and_route_methods() {
        let (_dir, api, http, backend) = or_api("or-analytics-meta");
        http.set_route("/key", 200, OR_FIX_KEY);
        http.set_route("/analytics/meta", 200, OR_FIX_META);
        let canary = "sk-or-v1-OR_API_META_CANARY_7777";
        or_seed_secret(&backend, "umr/test/or-meta", canary);
        let resp = or_connect(&api, "keychain:umr/test/or-meta", "management");
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let before = http.request_count();
        let resp = get_req(&api, "/api/v1/usage/openrouter/analytics/meta");
        assert_eq!(resp.status, 200, "{}", body_text(&resp));
        let v = json_body(&resp);
        assert_eq!(v["cached"], false);
        assert!(v["meta"]["metrics"].is_array());
        assert!(!body_text(&resp).contains(canary));
        assert_eq!(http.request_count(), before + 1);
        // Second call is served from the cross-request cache (no network).
        let resp = get_req(&api, "/api/v1/usage/openrouter/analytics/meta");
        assert_eq!(resp.status, 200);
        assert_eq!(json_body(&resp)["cached"], true);
        assert_eq!(http.request_count(), before + 1);

        // Method not allowed and unknown route shapes.
        let resp = post_json(&api, "/api/v1/usage/openrouter/status", json!({}));
        assert_eq!(resp.status, 405);
        let resp = get_req(&api, "/api/v1/usage/openrouter/nope");
        assert_eq!(resp.status, 404);
    }
}
