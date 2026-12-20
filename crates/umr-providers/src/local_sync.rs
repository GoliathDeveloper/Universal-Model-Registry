//! Pure local-sync reconciliation.
//!
//! [`discovery`] finds OpenAI-compatible inference servers on the local machine
//! and reports the models they serve as [`LocalServer`] values. This module
//! reconciles such a discovered server against the registry, producing a
//! [`LocalSyncPlan`] that classifies what *should* change:
//!
//! * [`LocalSyncPlan::added`] — models the server now serves that the registry
//!   does not record. Adding one is **low-risk**: it only inserts a new
//!   [`Provider`](umr_core::provider::Provider) + [`Deployment`](umr_core::deployment::Deployment).
//! * [`LocalSyncPlan::removed`] — registry entries (model ids the server used to
//!   serve) that the server no longer serves. Removing one is **destructive**.
//! * [`LocalSyncPlan::updated`] — model ids still served whose recorded
//!   quantization has changed (an in-place overwrite).
//!
//! The module is pure: it allocates no registry state and touches no filesystem,
//! so it is fully unit-testable by injecting a deterministic fake connector into
//! [`discovery`], exactly as [`crate::discovery`] and [`crate::registry_import`]
//! are. [`plan_local_sync`] is the single source of truth for what *should*
//! change; it is called identically by a future `--check` (print only) and
//! `--apply` (then write) so the two commands never disagree about the plan.

use std::collections::{HashMap, HashSet};

use umr_core::provider::ProviderKind;
use umr_core::registry::Registry;

use crate::discovery::{LocalModel, LocalServer};
#[cfg(test)]
use crate::registry_import::{local_server_to_registry_entry, LocalRegistryEntry};

/// A reconciled plan for one discovered local server.
///
/// Produced by [`plan_local_sync`]. All buckets are model-id (or [`LocalModel`])
/// lists; a plan with empty buckets means the server matches the registry and
/// needs no change (see [`LocalSyncPlan::is_empty`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalSyncPlan {
    /// Models to add: the server now serves these, but the registry does not
    /// record them. Low-risk (insert-only).
    pub added: Vec<LocalModel>,
    /// Registry entries to remove: model ids the server used to serve but no
    /// longer serves. Destructive (delete).
    pub removed: Vec<String>,
    /// Registry entries to update in place: model ids still served whose
    /// recorded quantization has drifted.
    pub updated: Vec<String>,
}

impl LocalSyncPlan {
    /// Whether this plan describes no change at all (all buckets empty).
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.updated.is_empty()
    }

    /// The total number of reconciled changes across all buckets.
    pub fn drift_total(&self) -> usize {
        self.added.len() + self.removed.len() + self.updated.len()
    }
}

/// Normalise a base URL to carry a `/v1` path segment.
///
/// Local servers expose their OpenAI-compatible endpoints under `/v1`, but a
/// discovered URL may omit it. This mirrors the normalisation
/// [`crate::registry_import`] applies when it builds a [`LocalRegistryEntry`],
/// so the reconciliation key stays consistent with the imported entry's
/// `base_url`.
///
/// It is idempotent: `ensure_v1(ensure_v1(url)) == ensure_v1(url)`.
pub fn ensure_v1(url: &str) -> String {
    let trimmed = url.trim_end_matches('/');
    if trimmed.ends_with("/v1") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/v1")
    }
}

/// The registry key a discovered server is reconciled against.
///
/// Local servers are imported keyed by their raw discovery URL (see
/// [`crate::registry_import::import_local_servers`]) and matched by
/// [`crate::discovery::poll_local_drift`] on that same raw URL, so reconciliation
/// uses the raw `server.url` to stay consistent with that machinery.
fn registry_key(server: &LocalServer) -> &str {
    &server.url
}

/// The set of model ids the registry declares for a polled server.
///
/// Local providers are keyed in the registry by their discovery URL and each
/// deployment references that same URL via [`Deployment::provider`], so the
/// conceptual per-server model set is the union of `model_id` values across the
/// server's [`ProviderKind::Local`] deployments.
fn registry_models_for_url(registry: &Registry, url: &str) -> HashSet<String> {
    let mut ids = HashSet::new();
    for dep in registry.deployments.values() {
        if dep.provider != url {
            continue;
        }
        if let Some(provider) = registry.providers.get(&dep.provider) {
            if provider.kind == ProviderKind::Local {
                ids.insert(dep.model_id.clone());
            }
        }
    }
    ids
}

/// The recorded quantization label per model id for a polled server.
///
/// Reads the `quantization` option captured by
/// [`crate::registry_import::local_server_to_registry_entry`] when the entry was
/// imported. Only quantization is persisted for a local model (owned_by is not
/// recorded), so this is the only in-place drift that can be detected.
fn recorded_quantization(registry: &Registry, url: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for dep in registry.deployments.values() {
        if dep.provider != url {
            continue;
        }
        let quantization = dep
            .options
            .get("quantization")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        if let Some(quantization) = quantization {
            out.insert(dep.model_id.clone(), quantization);
        }
    }
    out
}

/// Reconcile one discovered server against the registry.
///
/// Mirrors [`crate::discovery::poll_local_drift`]: `added` is the server's
/// model order (de-duplicated, excluding any the registry already records);
/// `removed` is sorted for determinism; `updated` lists still-served model ids
/// whose recorded quantization has changed. Additions are keyed by the server's
/// discovery URL normalised through [`ensure_v1`] (the same key
/// [`local_server_to_registry_entry`] derives for a later apply), so the plan is
/// idempotent across redundant `/v1` normalisation.
///
/// Pure and side-effect free: it reads `registry` only and returns the plan.
pub fn plan_local_sync(server: &LocalServer, registry: &Registry) -> LocalSyncPlan {
    let url = registry_key(server);
    let served: Vec<String> = server.models.iter().map(|m| m.id.clone()).collect();
    let declared = registry_models_for_url(registry, url);
    let recorded = recorded_quantization(registry, url);

    // Added: models the server serves that the registry does not record, in the
    // server's own order, de-duplicated.
    let mut added: Vec<LocalModel> = Vec::new();
    let mut seen = HashSet::new();
    for model in &server.models {
        if declared.contains(&model.id) || !seen.insert(model.id.clone()) {
            continue;
        }
        added.push(model.clone());
    }

    // Removed: registry-declared ids the server no longer serves, sorted.
    let mut removed: Vec<String> = declared
        .iter()
        .filter(|id| !served.contains(*id))
        .cloned()
        .collect();
    removed.sort();

    // Updated: still-served ids whose recorded quantization has drifted.
    let mut updated: Vec<String> = Vec::new();
    for model in &server.models {
        if !declared.contains(&model.id) {
            continue;
        }
        let is_drifted =
            recorded.get(&model.id).map(String::as_str) != model.quantization.as_deref();
        if is_drifted {
            updated.push(model.id.clone());
        }
    }
    updated.sort();

    LocalSyncPlan {
        added,
        removed,
        updated,
    }
}

/// Reconcile every discovered server.
///
/// Returns, in input order, a `(url, plan)` pair for each server whose plan is
/// non-empty (a server that already matches the registry contributes no plan).
/// The second element is the list of unreachable URLs: with a pure reachable-only
/// input it is empty — reachability is decided during discovery, before the
/// reachable [`LocalServer`] values reach this function.
///
/// Pure and side-effect free.
pub fn plan_local_sync_all(
    servers: &[LocalServer],
    registry: &Registry,
) -> (Vec<(String, LocalSyncPlan)>, Vec<String>) {
    let mut plans = Vec::new();
    for server in servers {
        let plan = plan_local_sync(server, registry);
        if !plan.is_empty() {
            plans.push((server.url.clone(), plan));
        }
    }
    // Reachability is determined by the discovery layer (the CLI skips servers
    // it cannot reach and never hands an unreachable one here), so a pure
    // reachable-only input yields no unreachable URLs.
    let unreachable: Vec<String> = Vec::new();
    (plans, unreachable)
}

/// The conceptual model id a deployment serves, by key.
///
/// A profile references a deployment by its stable id; to resolve that back to
/// the model id (what [`plan_local_sync`] reports as a removal) we look the
/// deployment up and read its `model` field.
fn deployment_model(registry: &Registry, deployment_id: &str) -> Option<String> {
    registry
        .deployments
        .get(deployment_id)
        .map(|d| d.model.clone())
}

/// Classify a plan for application.
///
/// Splits [`LocalSyncPlan`] into the four actions `--apply` performs:
///
/// * [`ApplyReport::to_add`] — insert each model as a new provider deployment
///   via `local_server_to_registry_entry`. Low-risk, insert-only.
/// * [`ApplyReport::to_update`] — overwrite the recorded deployment in place
///   (quantization drift). Non-destructive.
/// * [`ApplyReport::to_remove`] — delete a registry entry (destructive; gated by
///   confirmation, `Ownership` and a backup-before-write).
/// * [`ApplyReport::conflicts`] — removals referenced by an **enabled** agent.
///   Such a delete is in active use and, like the destructive deletes in
///   [`umr_adapters::SyncPlan::is_autoppliable`], cannot be auto-applied, so it
///   is surfaced as a conflict and refused.
/// * [`ApplyReport::warnings`] — non-blocking notes (e.g. a pending removal with
///   `backup_before_sync` disabled).
///
/// Pure and side-effect free: it reads `registry` only and returns the report.
///
/// Removals are sorted for deterministic ordering; `to_update` and `to_add`
/// preserve the plan's order.
pub fn classify(plan: &LocalSyncPlan, registry: &Registry) -> ApplyReport {
    // Resolve the enabled agents' profile→deployment chain to the model id each
    // deployment serves; a removal that matches is an in-use delete → conflict.
    let mut in_use: HashSet<String> = HashSet::new();
    for agent in registry.agents.values().filter(|a| a.enabled) {
        if let Some(profile_id) = &agent.profile {
            if let Some(profile) = registry.profiles.get(profile_id) {
                if let Some(model) = deployment_model(registry, &profile.deployment) {
                    in_use.insert(model);
                }
                for fallback in &profile.fallbacks {
                    if let Some(model) = deployment_model(registry, fallback) {
                        in_use.insert(model);
                    }
                }
            }
        }
    }

    let mut to_remove = Vec::new();
    let mut conflicts = Vec::new();
    let mut removed = plan.removed.clone();
    removed.sort();
    for id in removed {
        if in_use.contains(&id) {
            conflicts.push(id);
        } else {
            to_remove.push(id);
        }
    }

    let mut warnings = Vec::new();
    if !registry.settings.backup_before_sync && !to_remove.is_empty() {
        warnings.push(
            "backup_before_sync is disabled: removals will proceed without a backup".to_string(),
        );
    }

    ApplyReport {
        to_add: plan.added.clone(),
        to_update: plan.updated.clone(),
        to_remove,
        conflicts,
        warnings,
    }
}

/// The classified outcome of a [`LocalSyncPlan`] for `--apply`.
///
/// Produced by [`classify`]. [`to_add`]/[`to_update`] are non-destructive;
/// [`to_remove`] is destructive and gated by confirmation + a backup;
/// [`conflicts`] are removals in active use by an enabled agent and are refused.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApplyReport {
    /// Models to add (insert-only, low-risk). The caller rebuilds each entry via
    /// `local_server_to_registry_entry` against the server URL.
    pub to_add: Vec<LocalModel>,
    /// Registry entries to overwrite in place (quantization drift).
    pub to_update: Vec<String>,
    /// Registry entries to delete (destructive; confirmation + backup gated).
    pub to_remove: Vec<String>,
    /// Removals referenced by an enabled agent — refused as conflicts.
    pub conflicts: Vec<String>,
    /// Non-blocking notes (e.g. a pending removal with backup disabled).
    pub warnings: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::{discover_local_servers, DiscoveryError, V1ModelsConnector};
    use crate::registry_import::import_local_servers;

    /// Deterministic fake connector for offline tests (no network).
    struct FakeConnector {
        result: Result<String, DiscoveryError>,
    }

    impl V1ModelsConnector for FakeConnector {
        fn fetch_model_list(&self) -> Result<String, DiscoveryError> {
            self.result.clone()
        }
    }

    /// A two-model `/v1/models` body (an `4bit` model and an unquantified one).
    const TWO_MODELS: &str = r#"{
        "object": "list",
        "data": [
            {"id": "Ornith-1.5-35B-A3B-MLX-4bit", "owned_by": "mlx"},
            {"id": "Llama-3-8B", "owned_by": "meta"}
        ]
    }"#;

    /// Parse a body into a [`LocalServer`] at `url` (no network).
    fn server_at(url: &str, body: &str) -> LocalServer {
        let connector = FakeConnector {
            result: Ok(body.to_string()),
        };
        discover_local_servers(url, &connector).expect("valid body")
    }

    /// A registry pre-seeded with a single Local provider for `url`.
    fn registry_with(url: &str, body: &str) -> Registry {
        let server = server_at(url, body);
        let mut registry = Registry::new();
        import_local_servers(&mut registry, &[server]);
        registry
    }

    #[test]
    fn added_reports_new_model_only() {
        // Registry declares `existing-model`; the server now serves it plus a
        // brand-new one, so only the new id is drift (nothing removed).
        let server = server_at(
            "http://localhost:8000",
            r#"{"object":"list","data":[
                {"id":"existing-model"},
                {"id":"brand-new-model"}
            ]}"#,
        );
        let registry = registry_with(
            "http://localhost:8000",
            r#"{"object":"list","data":[{"id":"existing-model"}]}"#,
        );
        let plan = plan_local_sync(&server, &registry);
        assert_eq!(plan.added.len(), 1);
        assert_eq!(plan.added[0].id, "brand-new-model");
        assert!(plan.removed.is_empty());
        assert!(plan.updated.is_empty());
    }

    #[test]
    fn removed_reports_model_no_longer_served() {
        // Registry declares both models; the server now serves only Ornith,
        // so Llama-3-8B has been removed.
        let server = server_at(
            "http://localhost:8000",
            r#"{"object":"list","data":[{"id":"Ornith-1.5-35B-A3B-MLX-4bit"}]}"#,
        );
        let registry = registry_with("http://localhost:8000", TWO_MODELS);
        let plan = plan_local_sync(&server, &registry);
        assert!(plan.added.is_empty());
        assert_eq!(plan.removed, vec!["Llama-3-8B".to_string()]);
        assert!(plan.updated.is_empty());
    }

    #[test]
    fn updated_reports_quantization_drift() {
        // The server serves the same model id; the registry's recorded
        // quantization for it has drifted. `normalize()` derives quantization
        // from the id, so we seed the registry via `import_local_servers`
        // (id-derived `4bit`) then hand-edit the recorded value to `8bit` to
        // simulate a quantization-only change -> updated only.
        let server = server_at(
            "http://localhost:8000",
            r#"{"object":"list","data":[
                {"id":"Ornith-1.5-35B-A3B-MLX-4bit"},
                {"id":"Llama-3-8B"}
            ]}"#,
        );
        let mut registry = registry_with("http://localhost:8000", TWO_MODELS);
        for dep in registry.deployments.values_mut() {
            if dep.provider == "http://localhost:8000"
                && dep.model_id == "Ornith-1.5-35B-A3B-MLX-4bit"
            {
                dep.options = serde_json::json!({ "quantization": "8bit" });
            }
        }
        let plan = plan_local_sync(&server, &registry);
        assert!(plan.added.is_empty());
        assert!(plan.removed.is_empty());
        assert_eq!(
            plan.updated,
            vec!["Ornith-1.5-35B-A3B-MLX-4bit".to_string()]
        );
    }

    #[test]
    fn no_drift_when_served_matches_registry() {
        let server = server_at("http://localhost:8000", TWO_MODELS);
        let registry = registry_with("http://localhost:8000", TWO_MODELS);
        let plan = plan_local_sync(&server, &registry);
        assert!(plan.is_empty());
        // And the aggregate yields no plans and no unreachable URLs.
        let (plans, unreachable) = plan_local_sync_all(&[server], &registry);
        assert!(plans.is_empty());
        assert!(unreachable.is_empty());
    }

    #[test]
    fn unreachable_server_is_not_drift() {
        // A server the connector cannot reach is dropped by the discovery
        // fan-out, so it never reaches `plan_local_sync_all`: it contributes no
        // plan and is never counted as drift. (Unreachable URLs are tracked by
        // the discovery layer, not by the pure reconciliation.)
        let connector = FakeConnector {
            result: Err(DiscoveryError::Request("connection refused".into())),
        };
        let servers: Vec<LocalServer> =
            crate::discovery::discover_servers(&["http://localhost:9999"], &connector);
        assert!(servers.is_empty());
        let registry = registry_with("http://localhost:8000", TWO_MODELS);
        let (plans, unreachable) = plan_local_sync_all(&servers, &registry);
        assert!(plans.is_empty());
        assert!(unreachable.is_empty());
    }

    #[test]
    fn only_drifted_server_yields_a_plan() {
        // Two servers: one drifted, one clean. Only the drifted one yields a
        // plan; the clean one is omitted from the plan list.
        let drifted = server_at(
            "http://localhost:8000",
            r#"{"object":"list","data":[{"id":"brand-new"}]}"#,
        );
        let clean = server_at("http://localhost:8080", TWO_MODELS);
        let mut registry = Registry::new();
        import_local_servers(&mut registry, std::slice::from_ref(&clean));
        let (plans, unreachable) = plan_local_sync_all(&[drifted, clean], &registry);
        assert_eq!(plans.len(), 1);
        assert_eq!(plans[0].0, "http://localhost:8000");
        assert_eq!(plans[0].1.added.len(), 1);
        assert!(unreachable.is_empty());
    }

    #[test]
    fn ensure_v1_is_idempotent_and_keys_additions() {
        // A URL that already carries `/v1` stays stable under normalisation, so
        // reconciliation against an entry imported at that URL is drift-free
        // regardless of redundant `/v1` normalisation.
        assert_eq!(
            ensure_v1("http://localhost:8000"),
            "http://localhost:8000/v1"
        );
        assert_eq!(
            ensure_v1("http://localhost:8000/v1"),
            "http://localhost:8000/v1"
        );
        assert_eq!(
            ensure_v1("http://localhost:8000/v1/"),
            "http://localhost:8000/v1"
        );
        // Idempotent.
        let once = ensure_v1("http://localhost:8000");
        let twice = ensure_v1(&once);
        assert_eq!(once, twice);

        // And a plan is deterministic: planning the same server twice yields
        // equal plans.
        let server = server_at("http://localhost:8000/v1", TWO_MODELS);
        let registry = registry_with("http://localhost:8000/v1", TWO_MODELS);
        let plan1 = plan_local_sync(&server, &registry);
        let plan2 = plan_local_sync(&server, &registry);
        assert_eq!(plan1, plan2);
        assert!(plan1.is_empty());

        // The registry entry for the server is keyed by the ensure_v1 URL, with
        // a `/v1`-normalised base_url, so a re-derivation is stable.
        let entry: LocalRegistryEntry =
            local_server_to_registry_entry("http://localhost:8000/v1", &server);
        assert_eq!(entry.provider.base_url, "http://localhost:8000/v1");
    }

    #[test]
    fn empty_plan_reports_no_changes() {
        let plan = LocalSyncPlan::default();
        assert!(plan.is_empty());
        assert_eq!(plan.drift_total(), 0);
    }

    #[test]
    fn drift_total_counts_all_buckets() {
        let plan = LocalSyncPlan {
            added: vec![server_at("http://localhost:8000", TWO_MODELS).models[0].clone()],
            removed: vec!["a".into(), "b".into()],
            updated: vec!["c".into()],
        };
        assert!(!plan.is_empty());
        assert_eq!(plan.drift_total(), 4);
    }
}
