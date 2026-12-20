//! Shared in-memory store + mock HTTP helpers for the OpenRouter service tests.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};

use serde_json::Value;

use crate::billing::openrouter::{
    OpenRouterClient, OpenRouterCredential, OpenRouterCredentialResolver, OpenRouterKeyKind,
};
use crate::billing::{BillingError, BillingHttp, BillingHttpResponse};
use crate::event::{
    AllowanceSnapshot, AllowanceWindow, FixedCharge, IntegrationEvent, OutcomeRecord, UsageEvent,
};
use crate::health::AdapterHealth;
use crate::ingest::{apply_cost_enrichment, prepare_integration_event, PreparedItem};
use crate::openrouter::{
    OpenRouterActivityAggregate, OpenRouterAggregateQuery, OpenRouterConnection,
    OpenRouterCreditPurchase, OpenRouterCreditsSnapshot, OpenRouterGenerationLink,
    OpenRouterKeySnapshot, OpenRouterStore,
};
use crate::retention::{PruneReport, RetentionPolicy};
use crate::store::{
    AdapterEventRecord, IngestReport, StoreError, StoreResult, UsageQuery, UsageStore,
};
use umr_core::secret::{SecretRef, SecretStore};
use umr_secrets::{InMemorySecretStore, SecretStoreBackend};

// ---------------------------------------------------------------------------
// Credentials
// ---------------------------------------------------------------------------

/// Build an in-memory keychain backend entry + resolved credential for tests.
pub fn test_credential(secret: &str) -> (Arc<InMemorySecretStore>, OpenRouterCredential) {
    let backend = Arc::new(InMemorySecretStore::new());
    SecretStoreBackend::write(
        backend.as_ref(),
        SecretStore::Keychain,
        "umr/test/openrouter-credential",
        secret,
    )
    .expect("write test secret");
    let resolver = OpenRouterCredentialResolver::new(backend.clone())
        .with_refs(vec![SecretRef::new(
            SecretStore::Keychain,
            "umr/test/openrouter-credential",
        )])
        .with_kind(OpenRouterKeyKind::Inference);
    let cred = resolver.resolve().expect("resolve test credential");
    (backend, cred)
}

/// Convenience client constructor for tests.
pub fn test_client(http: &Arc<MockHttp>) -> OpenRouterClient {
    OpenRouterClient::new(http.clone())
}

// ---------------------------------------------------------------------------
// Mock HTTP
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Value,
}

struct Route {
    pattern: String,
    responses: VecDeque<(u16, String)>,
}

pub struct MockHttp {
    routes: Mutex<Vec<Route>>,
    requests: Mutex<Vec<RecordedRequest>>,
}

impl MockHttp {
    pub fn new() -> Self {
        Self {
            routes: Mutex::new(Vec::new()),
            requests: Mutex::new(Vec::new()),
        }
    }

    /// Add/replace a persistent route: every matching request receives the
    /// response (unless queued one-shot responses remain).
    pub fn add_persistent(&self, pattern: &str, status: u16, body: &str) {
        let mut routes = self.routes.lock().unwrap();
        if let Some(route) = routes.iter_mut().find(|r| r.pattern == pattern) {
            route.responses.clear();
            route.responses.push_back((status, body.to_string()));
        } else {
            routes.push(Route {
                pattern: pattern.to_string(),
                responses: VecDeque::from([(status, body.to_string())]),
            });
        }
    }

    /// Queue one more response for a pattern (used for sequential retry
    /// scenarios). When more than one response is queued, each call consumes
    /// the front; the last response is then reused persistently.
    pub fn push_response(&self, pattern: &str, status: u16, body: &str) {
        let mut routes = self.routes.lock().unwrap();
        if let Some(route) = routes.iter_mut().find(|r| r.pattern == pattern) {
            route.responses.push_back((status, body.to_string()));
        } else {
            routes.push(Route {
                pattern: pattern.to_string(),
                responses: VecDeque::from([(status, body.to_string())]),
            });
        }
    }

    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.requests.lock().unwrap().clone()
    }

    fn handle(
        &self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: Value,
    ) -> Result<BillingHttpResponse, BillingError> {
        self.requests.lock().unwrap().push(RecordedRequest {
            method: method.to_string(),
            url: url.to_string(),
            headers: headers.to_vec(),
            body,
        });
        let mut routes = self.routes.lock().unwrap();
        let Some(route) = routes.iter_mut().find(|r| url.contains(&r.pattern)) else {
            return Err(BillingError::Http(
                "unexpected request in mock http".to_string(),
            ));
        };
        let response = if route.responses.len() > 1 {
            route.responses.pop_front().unwrap()
        } else {
            route
                .responses
                .front()
                .cloned()
                .unwrap_or((500, String::new()))
        };
        Ok(BillingHttpResponse {
            status: response.0,
            headers: Vec::new(),
            body: response.1,
        })
    }
}

impl Default for MockHttp {
    fn default() -> Self {
        Self::new()
    }
}

impl BillingHttp for MockHttp {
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

// ---------------------------------------------------------------------------
// In-memory FakeStore implementing OpenRouterStore + UsageStore
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FakeState {
    connections: BTreeMap<String, OpenRouterConnection>,
    links: BTreeMap<String, OpenRouterGenerationLink>,
    aggregates: Vec<OpenRouterActivityAggregate>,
    credits: Vec<OpenRouterCreditsSnapshot>,
    key_snapshots: Vec<OpenRouterKeySnapshot>,
    purchases: Vec<OpenRouterCreditPurchase>,
    events: Vec<UsageEvent>,
    snapshots: Vec<AllowanceSnapshot>,
    fixed_charges: Vec<FixedCharge>,
}

pub struct FakeStore {
    state: Mutex<FakeState>,
}

impl Default for FakeStore {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeStore {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(FakeState::default()),
        }
    }

    pub fn events(&self) -> Vec<UsageEvent> {
        self.state.lock().unwrap().events.clone()
    }

    pub fn links(&self) -> Vec<OpenRouterGenerationLink> {
        self.state.lock().unwrap().links.values().cloned().collect()
    }

    pub fn aggregates(&self) -> Vec<OpenRouterActivityAggregate> {
        self.state.lock().unwrap().aggregates.clone()
    }

    pub fn credits_snapshots(&self) -> Vec<OpenRouterCreditsSnapshot> {
        self.state.lock().unwrap().credits.clone()
    }

    pub fn key_snapshots(&self) -> Vec<OpenRouterKeySnapshot> {
        self.state.lock().unwrap().key_snapshots.clone()
    }

    pub fn purchases(&self) -> Vec<OpenRouterCreditPurchase> {
        self.state.lock().unwrap().purchases.clone()
    }

    pub fn connections(&self) -> Vec<OpenRouterConnection> {
        self.state
            .lock()
            .unwrap()
            .connections
            .values()
            .cloned()
            .collect()
    }
}

fn merge_link(existing: &mut OpenRouterGenerationLink, incoming: OpenRouterGenerationLink) {
    macro_rules! take_opt {
        ($field:ident) => {
            if incoming.$field.is_some() {
                existing.$field = incoming.$field;
            }
        };
    }
    if !incoming.provider_id.trim().is_empty() {
        existing.provider_id = incoming.provider_id;
    }
    if incoming.cost_source != "unknown" {
        existing.cost_source = incoming.cost_source;
    }
    take_opt!(request_id);
    take_opt!(parent_generation_id);
    take_opt!(event_id);
    take_opt!(event_idempotency_key);
    take_opt!(requested_model);
    take_opt!(resolved_model);
    take_opt!(model_variant);
    take_opt!(upstream_provider);
    take_opt!(upstream_endpoint_id);
    take_opt!(is_byok);
    take_opt!(byok_status);
    take_opt!(actual_cost_nanos);
    take_opt!(upstream_inference_cost_nanos);
    take_opt!(upstream_inference_input_cost_nanos);
    take_opt!(upstream_inference_output_cost_nanos);
    take_opt!(upstream_inference_request_cost_nanos);
    take_opt!(cache_discount_nanos);
    take_opt!(estimated_upstream_cost_nanos);
    take_opt!(currency);
    take_opt!(finish_reason);
    take_opt!(native_finish_reason);
    take_opt!(status);
    take_opt!(latency_ms);
    take_opt!(generation_time_ms);
    take_opt!(moderation_latency_ms);
    take_opt!(ttft_ms);
    take_opt!(tokens_per_second);
    take_opt!(streamed);
    take_opt!(cancelled);
    take_opt!(session_id);
    take_opt!(external_user);
    take_opt!(api_key_id);
    take_opt!(workspace_id);
    take_opt!(trace_id);
    take_opt!(app_id);
    take_opt!(router);
    take_opt!(service_tier);
    take_opt!(data_region);
    take_opt!(service_tier_billed);
    take_opt!(provider_responses_json);
    take_opt!(raw_generation_json);
    if existing.first_seen_at.trim().is_empty() {
        existing.first_seen_at = incoming.first_seen_at;
    }
    existing.last_synced_at = incoming.last_synced_at;
    existing.lookup_status = incoming.lookup_status;
}

impl OpenRouterStore for FakeStore {
    fn upsert_openrouter_connection(&self, conn: OpenRouterConnection) -> StoreResult<bool> {
        let conn = conn.normalize().map_err(StoreError::Invalid)?;
        let mut state = self.state.lock().unwrap();
        state.connections.insert(conn.id.clone(), conn);
        Ok(true)
    }

    fn get_openrouter_connection(&self, id: &str) -> StoreResult<Option<OpenRouterConnection>> {
        Ok(self.state.lock().unwrap().connections.get(id).cloned())
    }

    fn list_openrouter_connections(&self) -> StoreResult<Vec<OpenRouterConnection>> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .connections
            .values()
            .cloned()
            .collect())
    }

    fn upsert_generation_link(&self, link: OpenRouterGenerationLink) -> StoreResult<bool> {
        let incoming = link.normalize().map_err(StoreError::Invalid)?;
        let mut state = self.state.lock().unwrap();
        let key = incoming.generation_id.clone();
        if let Some(existing) = state.links.get_mut(&key) {
            merge_link(existing, incoming);
        } else {
            state.links.insert(key, incoming);
        }
        Ok(true)
    }

    fn get_generation_link(
        &self,
        generation_id: &str,
    ) -> StoreResult<Option<OpenRouterGenerationLink>> {
        Ok(self.state.lock().unwrap().links.get(generation_id).cloned())
    }

    fn list_generation_links(
        &self,
        lookup_status: Option<&str>,
        limit: usize,
    ) -> StoreResult<Vec<OpenRouterGenerationLink>> {
        let cap = if limit == 0 { 100 } else { limit };
        let state = self.state.lock().unwrap();
        Ok(state
            .links
            .values()
            .filter(|link| {
                lookup_status
                    .map(|status| link.lookup_status == status)
                    .unwrap_or(true)
            })
            .take(cap)
            .cloned()
            .collect())
    }

    fn update_generation_link_status(
        &self,
        generation_id: &str,
        lookup_status: &str,
        last_synced_at: &str,
    ) -> StoreResult<bool> {
        let mut state = self.state.lock().unwrap();
        let Some(link) = state.links.get_mut(generation_id) else {
            return Ok(false);
        };
        link.lookup_status = lookup_status.to_string();
        link.last_synced_at = last_synced_at.to_string();
        Ok(true)
    }

    fn upsert_activity_aggregates(
        &self,
        rows: Vec<OpenRouterActivityAggregate>,
    ) -> StoreResult<IngestReport> {
        let mut report = IngestReport::default();
        let mut prepared = Vec::with_capacity(rows.len());
        for row in rows {
            prepared.push(row.normalize().map_err(StoreError::Invalid)?);
        }
        let mut state = self.state.lock().unwrap();
        for row in prepared {
            let key = row.idempotency_key.clone().unwrap_or_default();
            if let Some(idx) = state
                .aggregates
                .iter()
                .position(|r| r.idempotency_key.as_deref() == Some(key.as_str()))
            {
                let mut existing = state.aggregates[idx].clone();
                let mut candidate = row.clone();
                existing.imported_at.clear();
                candidate.imported_at.clear();
                if existing == candidate {
                    report.duplicates += 1;
                } else {
                    state.aggregates[idx] = row;
                    report.updated += 1;
                }
            } else {
                state.aggregates.push(row);
                report.inserted += 1;
            }
        }
        Ok(report)
    }

    fn query_activity_aggregates(
        &self,
        q: &OpenRouterAggregateQuery,
    ) -> StoreResult<Vec<OpenRouterActivityAggregate>> {
        let limit = if q.limit == 0 {
            100
        } else {
            q.limit.min(10_000)
        };
        let state = self.state.lock().unwrap();
        let mut rows: Vec<OpenRouterActivityAggregate> = state
            .aggregates
            .iter()
            .filter(|r| {
                q.activity_date
                    .as_deref()
                    .map(|d| r.activity_date == d)
                    .unwrap_or(true)
                    && q.date_from
                        .as_deref()
                        .map(|d| r.activity_date.as_str() >= d)
                        .unwrap_or(true)
                    && q.date_to
                        .as_deref()
                        .map(|d| r.activity_date.as_str() <= d)
                        .unwrap_or(true)
                    && q.model.as_deref().map(|v| r.model == v).unwrap_or(true)
                    && q.model_permaslug
                        .as_deref()
                        .map(|v| r.model_permaslug.as_deref() == Some(v))
                        .unwrap_or(true)
                    && q.endpoint_id
                        .as_deref()
                        .map(|v| r.endpoint_id.as_deref() == Some(v))
                        .unwrap_or(true)
                    && q.provider_name
                        .as_deref()
                        .map(|v| r.provider_name.as_deref() == Some(v))
                        .unwrap_or(true)
                    && q.workspace_id
                        .as_deref()
                        .map(|v| r.workspace_id.as_deref() == Some(v))
                        .unwrap_or(true)
            })
            .cloned()
            .collect();
        rows.sort_by(|a, b| {
            a.activity_date
                .cmp(&b.activity_date)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(rows.into_iter().skip(q.offset).take(limit).collect())
    }

    fn insert_credits_snapshot(&self, snap: OpenRouterCreditsSnapshot) -> StoreResult<bool> {
        let snap = snap.normalize().map_err(StoreError::Invalid)?;
        let mut state = self.state.lock().unwrap();
        if state
            .credits
            .iter()
            .any(|s| s.idempotency_key == snap.idempotency_key)
        {
            return Ok(false);
        }
        state.credits.push(snap);
        Ok(true)
    }

    fn latest_credits_snapshot(&self) -> StoreResult<Option<OpenRouterCreditsSnapshot>> {
        let state = self.state.lock().unwrap();
        Ok(state
            .credits
            .iter()
            .max_by(|a, b| {
                a.observed_at
                    .cmp(&b.observed_at)
                    .then_with(|| a.id.cmp(&b.id))
            })
            .cloned())
    }

    fn list_credits_snapshots(&self, limit: usize) -> StoreResult<Vec<OpenRouterCreditsSnapshot>> {
        let cap = if limit == 0 { 100 } else { limit };
        let mut rows = self.state.lock().unwrap().credits.clone();
        rows.sort_by(|a, b| {
            b.observed_at
                .cmp(&a.observed_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        rows.truncate(cap);
        Ok(rows)
    }

    fn insert_key_snapshot(&self, snap: OpenRouterKeySnapshot) -> StoreResult<bool> {
        let snap = snap.normalize().map_err(StoreError::Invalid)?;
        let mut state = self.state.lock().unwrap();
        if state
            .key_snapshots
            .iter()
            .any(|s| s.idempotency_key == snap.idempotency_key)
        {
            return Ok(false);
        }
        state.key_snapshots.push(snap);
        Ok(true)
    }

    fn latest_key_snapshot(
        &self,
        key_hash: Option<&str>,
    ) -> StoreResult<Option<OpenRouterKeySnapshot>> {
        let state = self.state.lock().unwrap();
        Ok(state
            .key_snapshots
            .iter()
            .filter(|s| {
                key_hash
                    .map(|hash| s.key_hash.as_deref() == Some(hash))
                    .unwrap_or(true)
            })
            .max_by(|a, b| {
                a.observed_at
                    .cmp(&b.observed_at)
                    .then_with(|| a.id.cmp(&b.id))
            })
            .cloned())
    }

    fn insert_purchase(&self, purchase: OpenRouterCreditPurchase) -> StoreResult<bool> {
        let purchase = purchase.normalize().map_err(StoreError::Invalid)?;
        let mut state = self.state.lock().unwrap();
        if state
            .purchases
            .iter()
            .any(|p| p.idempotency_key == purchase.idempotency_key)
        {
            return Ok(false);
        }
        state.purchases.push(purchase);
        Ok(true)
    }

    fn list_purchases(
        &self,
        from: Option<&str>,
        to: Option<&str>,
    ) -> StoreResult<Vec<OpenRouterCreditPurchase>> {
        let state = self.state.lock().unwrap();
        let mut rows: Vec<OpenRouterCreditPurchase> = state
            .purchases
            .iter()
            .filter(|p| {
                from.map(|f| p.purchased_at.as_str() >= f).unwrap_or(true)
                    && to.map(|t| p.purchased_at.as_str() <= t).unwrap_or(true)
            })
            .cloned()
            .collect();
        rows.sort_by(|a, b| {
            a.purchased_at
                .cmp(&b.purchased_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(rows)
    }
}

impl UsageStore for FakeStore {
    fn ingest(&self, events: Vec<IntegrationEvent>) -> StoreResult<IngestReport> {
        let mut report = IngestReport::default();
        let mut state = self.state.lock().unwrap();
        for envelope in events {
            match prepare_integration_event(envelope).map_err(|err| match err {
                crate::UsageError::Validation(m) | crate::UsageError::Parse(m) => {
                    StoreError::Invalid(m)
                }
                other => StoreError::Internal(other.to_string()),
            })? {
                PreparedItem::Usage { key, event } => {
                    if let Some(existing) = state
                        .events
                        .iter_mut()
                        .find(|e| e.idempotency_key.as_deref() == Some(key.as_str()))
                    {
                        if event.cost_provenance.rank() > existing.cost_provenance.rank() {
                            apply_cost_enrichment(existing, &event);
                            report.updated += 1;
                        } else {
                            report.duplicates += 1;
                        }
                    } else {
                        state.events.push(*event);
                        report.inserted += 1;
                    }
                }
                PreparedItem::AdapterEvent { .. } => {
                    report.inserted += 1;
                }
            }
        }
        Ok(report)
    }

    fn query_events(&self, q: &UsageQuery) -> StoreResult<Vec<UsageEvent>> {
        let limit = if q.limit == 0 {
            100
        } else {
            q.limit.min(10_000)
        };
        let state = self.state.lock().unwrap();
        let rows: Vec<UsageEvent> = state
            .events
            .iter()
            .filter(|e| {
                q.day
                    .as_deref()
                    .map(|d| e.occurred_at.get(..10) == Some(d))
                    .unwrap_or(true)
                    && q.from
                        .as_deref()
                        .map(|f| e.occurred_at.as_str() >= f)
                        .unwrap_or(true)
                    && q.to
                        .as_deref()
                        .map(|t| e.occurred_at.as_str() <= t)
                        .unwrap_or(true)
                    && q.provider_id
                        .as_deref()
                        .map(|v| e.provider_id.as_deref() == Some(v))
                        .unwrap_or(true)
                    && q.model_id
                        .as_deref()
                        .map(|v| e.model_id.as_deref() == Some(v))
                        .unwrap_or(true)
                    && q.agent_id
                        .as_deref()
                        .map(|v| e.agent_id.as_deref() == Some(v))
                        .unwrap_or(true)
                    && q.project_id
                        .as_deref()
                        .map(|v| e.project_id.as_deref() == Some(v))
                        .unwrap_or(true)
                    && q.session_id
                        .as_deref()
                        .map(|v| e.session_id.as_deref() == Some(v))
                        .unwrap_or(true)
                    && q.task_id
                        .as_deref()
                        .map(|v| e.task_id.as_deref() == Some(v))
                        .unwrap_or(true)
                    && q.source.as_deref().map(|v| e.source == v).unwrap_or(true)
                    && q.billing_source
                        .as_deref()
                        .map(|v| e.billing_source.as_str() == v)
                        .unwrap_or(true)
            })
            .cloned()
            .collect();
        Ok(rows.into_iter().skip(q.offset).take(limit).collect())
    }

    fn insert_allowance_snapshots(&self, snaps: Vec<AllowanceSnapshot>) -> StoreResult<usize> {
        let count = snaps.len();
        self.state.lock().unwrap().snapshots.extend(snaps);
        Ok(count)
    }

    fn list_allowance_snapshots(
        &self,
        _provider_id: Option<&str>,
        _window: Option<AllowanceWindow>,
        _limit: usize,
    ) -> StoreResult<Vec<AllowanceSnapshot>> {
        Ok(Vec::new())
    }

    fn latest_allowance_snapshots(
        &self,
        _provider_id: &str,
    ) -> StoreResult<Vec<AllowanceSnapshot>> {
        Ok(Vec::new())
    }

    fn insert_fixed_charge(&self, charge: FixedCharge) -> StoreResult<bool> {
        let mut state = self.state.lock().unwrap();
        if state.fixed_charges.iter().any(|c| {
            c.idempotency_key == charge.idempotency_key && charge.idempotency_key.is_some()
        }) {
            return Ok(false);
        }
        state.fixed_charges.push(charge);
        Ok(true)
    }

    fn list_fixed_charges(
        &self,
        provider_id: Option<&str>,
        limit: usize,
    ) -> StoreResult<Vec<FixedCharge>> {
        let cap = if limit == 0 { 100 } else { limit };
        let state = self.state.lock().unwrap();
        Ok(state
            .fixed_charges
            .iter()
            .filter(|c| provider_id.map(|p| c.provider_id == p).unwrap_or(true))
            .take(cap)
            .cloned()
            .collect())
    }

    fn record_outcome(&self, _outcome: OutcomeRecord) -> StoreResult<bool> {
        Ok(false)
    }

    fn list_outcomes(&self, _limit: usize) -> StoreResult<Vec<OutcomeRecord>> {
        Ok(Vec::new())
    }

    fn list_adapter_events(&self, _limit: usize) -> StoreResult<Vec<AdapterEventRecord>> {
        Ok(Vec::new())
    }

    fn upsert_compatibility(&self, _rec: crate::compat::CompatibilityRecord) -> StoreResult<()> {
        Ok(())
    }

    fn list_compatibility(&self) -> StoreResult<Vec<crate::compat::CompatibilityRecord>> {
        Ok(Vec::new())
    }

    fn get_compatibility(
        &self,
        _agent_id: &str,
    ) -> StoreResult<Option<crate::compat::CompatibilityRecord>> {
        Ok(None)
    }

    fn upsert_adapter_health(&self, _health: AdapterHealth) -> StoreResult<()> {
        Ok(())
    }

    fn list_adapter_health(&self) -> StoreResult<Vec<AdapterHealth>> {
        Ok(Vec::new())
    }

    fn get_adapter_health(&self, _adapter_id: &str) -> StoreResult<Option<AdapterHealth>> {
        Ok(None)
    }

    fn prune(&self, _policy: &RetentionPolicy) -> StoreResult<PruneReport> {
        Ok(PruneReport::default())
    }
}
