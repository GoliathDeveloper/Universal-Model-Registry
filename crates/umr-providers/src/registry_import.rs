//! Turn discovered local servers into registry entries.
//!
//! [`discovery`] finds OpenAI-compatible inference servers on the local machine
//! and reports the models they serve as [`LocalServer`] values. This module
//! converts those raw discoveries into canonical registry fragments — a
//! [`Provider`] of [`ProviderKind::Local`] plus one [`Deployment`] per model —
//! so a caller can register the found servers as first-class registry entries.
//!
//! The core transform [`local_server_to_registry_entry`] is pure: it allocates
//! no registry state and touches no filesystem, so it is fully unit-testable.
//! [`import_local_servers`] is the thin mutating helper that folds those
//! entries into a [`Registry`], and [`local_servers_to_entries`] is the pure
//! bulk variant for callers that only want the fragments.

use std::collections::HashSet;

use serde_json::json;
use umr_core::deployment::Deployment;
use umr_core::protocol::ProtocolId;
use umr_core::provider::{Authentication, Provider, ProviderKind};
use umr_core::registry::Registry;

use crate::discovery::LocalServer;

/// A registry fragment for one discovered local server: a [`Provider`] of kind
/// [`ProviderKind::Local`] plus one [`Deployment`] per model it serves.
#[derive(Debug, Clone, PartialEq)]
pub struct LocalRegistryEntry {
    /// The local provider, keyed in a registry by its discovery URL.
    pub provider: Provider,
    /// One deployment per (de-duplicated) model the server serves.
    pub deployments: Vec<Deployment>,
}

/// Ensure `url` ends with a `/v1` path segment.
///
/// Local servers expose their OpenAI-compatible endpoints under `/v1`, but a
/// discovered URL may omit it, so append it unless already present.
fn ensure_v1(url: &str) -> String {
    let trimmed = url.trim_end_matches('/');
    if trimmed.ends_with("/v1") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/v1")
    }
}

/// Derive the conceptual model key a deployment serves.
///
/// Local servers report a single flat id, so the conceptual key is the id as
/// is; a future multi-owner server could strip a `<owner>/` prefix here.
fn model_key(model_id: &str) -> String {
    model_id.to_string()
}

/// Normalise a string into a filesystem/URL-safe slug used as a stable id.
fn slug(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .split('-')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

/// Stable deployment id derived from the provider URL and model id.
fn deployment_key(url: &str, model_id: &str) -> String {
    format!("{}-{}", slug(url), slug(model_id))
}

/// Convert a discovered server into a [`LocalRegistryEntry`].
///
/// * Builds a [`ProviderKind::Local`] provider named `Local: <url>` speaking
///   [`ProtocolId::openai_chat()`], with `base_url` normalised to include a
///   `/v1` suffix, no authentication, and enabled.
/// * Builds one [`Deployment`] per model the server serves (`available`,
///   `protocol` inherited from the provider). The model's quantization label,
///   if any, is captured in the deployment's `options` JSON.
/// * De-duplicates deployments by `model_id`.
///
/// The provider is keyed in a registry by `url`; deployments reference that
/// same `url` as their provider id, preserving referential integrity.
pub fn local_server_to_registry_entry(url: &str, server: &LocalServer) -> LocalRegistryEntry {
    let base_url = ensure_v1(url);

    let provider = Provider {
        name: format!("Local: {url}"),
        kind: ProviderKind::Local,
        protocol: ProtocolId::openai_chat(),
        base_url,
        authentication: Authentication::None,
        enabled: true,
        options: serde_json::Value::Null,
        created_at: None,
    };

    let mut deployments = Vec::new();
    let mut seen_ids = HashSet::new();
    for model in &server.models {
        // De-duplicate: a server may report the same model id twice.
        if !seen_ids.insert(model.id.clone()) {
            continue;
        }
        let options = match &model.quantization {
            Some(quantization) => json!({ "quantization": quantization }),
            None => serde_json::Value::Null,
        };
        deployments.push(Deployment {
            model: model_key(&model.id),
            provider: url.to_string(),
            model_id: model.id.clone(),
            protocol: None,
            endpoint_override: None,
            available: true,
            limits: Default::default(),
            capabilities: Default::default(),
            pricing: None,
            options,
            metadata_source: None,
            verified_at: None,
        });
    }

    LocalRegistryEntry {
        provider,
        deployments,
    }
}

/// Convert every discovered server into its [`LocalRegistryEntry`].
///
/// Pure bulk variant of [`local_server_to_registry_entry`] for callers that
/// only want the fragments and decide themselves where to persist them.
pub fn local_servers_to_entries(servers: &[LocalServer]) -> Vec<LocalRegistryEntry> {
    servers
        .iter()
        .map(|server| local_server_to_registry_entry(&server.url, server))
        .collect()
}

/// Fold discovered local servers into `registry`, adding their providers and
/// deployments.
///
/// Each provider is keyed by its discovery URL and each deployment by a stable
/// `{slug(url)}-{slug(model_id)}` id. An entry whose id already exists is
/// skipped. Returns the number of items (providers plus deployments) newly
/// added.
pub fn import_local_servers(registry: &mut Registry, servers: &[LocalServer]) -> usize {
    let mut added = 0usize;

    for server in servers {
        let entry = local_server_to_registry_entry(&server.url, server);

        if registry
            .providers
            .insert(server.url.clone(), entry.provider)
            .is_none()
        {
            added += 1;
        }

        for deployment in entry.deployments {
            let key = deployment_key(&server.url, &deployment.model_id);
            if registry.deployments.insert(key, deployment).is_none() {
                added += 1;
            }
        }
    }

    added
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discovery::{DiscoveryError, V1ModelsConnector};

    /// Deterministic fake connector for offline tests (no network).
    struct FakeConnector {
        result: Result<String, DiscoveryError>,
    }

    impl V1ModelsConnector for FakeConnector {
        fn fetch_model_list(&self) -> Result<String, DiscoveryError> {
            self.result.clone()
        }
    }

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
        crate::discovery::discover_local_servers(url, &connector).expect("valid body")
    }

    #[test]
    fn builds_local_kind_provider_with_openai_protocol() {
        let entry = local_server_to_registry_entry(
            "http://localhost:8000",
            &server_at("http://localhost:8000", TWO_MODELS),
        );
        assert_eq!(entry.provider.kind, ProviderKind::Local);
        assert_eq!(entry.provider.protocol, ProtocolId::openai_chat());
        assert_eq!(entry.provider.authentication, Authentication::None);
        assert!(entry.provider.enabled);
        assert!(entry.provider.name.starts_with("Local: "));
    }

    #[test]
    fn base_url_gains_v1_suffix_when_absent() {
        let entry = local_server_to_registry_entry(
            "http://localhost:8000",
            &server_at("http://localhost:8000", TWO_MODELS),
        );
        assert_eq!(entry.provider.base_url, "http://localhost:8000/v1");
    }

    #[test]
    fn base_url_unchanged_when_v1_present() {
        let entry = local_server_to_registry_entry(
            "http://localhost:8000/v1",
            &server_at("http://localhost:8000/v1", TWO_MODELS),
        );
        assert_eq!(entry.provider.base_url, "http://localhost:8000/v1");
    }

    #[test]
    fn one_deployment_per_model() {
        let entry = local_server_to_registry_entry(
            "http://localhost:8000",
            &server_at("http://localhost:8000", TWO_MODELS),
        );
        assert_eq!(entry.deployments.len(), 2);
        let ids: Vec<&str> = entry
            .deployments
            .iter()
            .map(|d| d.model_id.as_str())
            .collect();
        assert!(ids.contains(&"Ornith-1.5-35B-A3B-MLX-4bit"));
        assert!(ids.contains(&"Llama-3-8B"));
    }

    #[test]
    fn dedups_same_model_id_twice() {
        let body = r#"{"object":"list","data":[
            {"id": "Ornith-1.5-35B-A3B-MLX-4bit"},
            {"id": "Ornith-1.5-35B-A3B-MLX-4bit"}
        ]}"#;
        let entry = local_server_to_registry_entry(
            "http://localhost:8000",
            &server_at("http://localhost:8000", body),
        );
        assert_eq!(entry.deployments.len(), 1);
    }

    #[test]
    fn quantization_captured_in_deployment_options() {
        let entry = local_server_to_registry_entry(
            "http://localhost:8000",
            &server_at("http://localhost:8000", TWO_MODELS),
        );
        let quant = &entry.deployments[0].options;
        assert_eq!(quant.get("quantization").unwrap(), "4bit");
    }

    #[test]
    fn empty_server_yields_provider_without_deployments() {
        let entry = local_server_to_registry_entry(
            "http://localhost:8000",
            &server_at("http://localhost:8000", r#"{"object":"list","data":[]}"#),
        );
        assert_eq!(entry.deployments.len(), 0);
        assert_eq!(entry.provider.kind, ProviderKind::Local);
    }

    #[test]
    fn import_inserts_providers_and_deployments_and_counts() {
        let mut registry = Registry::new();
        let servers = vec![server_at("http://localhost:8000", TWO_MODELS)];
        let added = import_local_servers(&mut registry, &servers);
        assert_eq!(added, 3); // one provider + two deployments
        assert!(registry.providers.contains_key("http://localhost:8000"));
        assert_eq!(registry.deployments.len(), 2);
    }

    #[test]
    fn import_is_idempotent_for_existing_ids() {
        let mut registry = Registry::new();
        let servers = vec![server_at("http://localhost:8000", TWO_MODELS)];
        assert_eq!(import_local_servers(&mut registry, &servers), 3);
        // Re-importing the same servers adds nothing new.
        assert_eq!(import_local_servers(&mut registry, &servers), 0);
    }

    #[test]
    fn import_preserves_deployment_provider_reference() {
        let mut registry = Registry::new();
        let servers = vec![server_at("http://localhost:8000", TWO_MODELS)];
        import_local_servers(&mut registry, &servers);
        for dep in registry.deployments.values() {
            assert_eq!(dep.provider, "http://localhost:8000");
            // Every deployment references a known provider.
            assert!(registry.providers.contains_key(&dep.provider));
        }
    }
}
