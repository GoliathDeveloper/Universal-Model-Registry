//! Pure model-id → deployment resolver (increment 1, design §3.1).

use umr_core::deployment::Deployment;
use umr_core::protocol::ProtocolId;
use umr_core::provider::Provider;
use umr_core::registry::Registry;
use umr_core::tristate::TriState;

/// A resolved "model + provider + settings" triple: a `Deployment` joined to
/// the `Provider` that serves it.
#[derive(Debug, Clone)]
pub struct Candidate {
    /// Registry key of the deployment (`deployments.<key>`).
    pub key: String,
    /// The deployment being considered.
    pub deployment: Deployment,
    /// The provider backing the deployment.
    pub provider: Provider,
}

impl Candidate {
    /// Resolved wire contract for this candidate.
    ///
    /// `Deployment.protocol`, when `Some`, **overrides** `Provider.protocol`;
    /// otherwise the provider's own protocol is used (design §3.1).
    pub fn protocol(&self) -> &ProtocolId {
        self.deployment
            .protocol
            .as_ref()
            .unwrap_or(&self.provider.protocol)
    }
}

/// Resolve a requested model id to the candidate `(Deployment, Provider)` pairs.
///
/// Pure filter over the registry (design §3.1). A deployment is kept when it:
///
/// 1. serves the requested model (`d.model == requested_model_id`, or
///    `d.model_id == requested_model_id` as an implicit alias — oMLX audit A.4),
/// 2. is currently `available`,
/// 3. resolves to a **known** provider (`registry.providers`), and
/// 4. that provider is `enabled`.
///
/// When `streaming` is `true`, any candidate whose
/// `Deployment.capabilities.streaming == TriState::Unsupported` is dropped.
/// `TriState::Unknown` never disqualifies. Registry order (`BTreeMap` key
/// order) is preserved.
pub fn resolve_candidates(
    requested_model_id: &str,
    registry: &Registry,
    streaming: bool,
) -> Vec<Candidate> {
    registry
        .deployments
        .iter()
        .filter(|(_, d)| d.model == requested_model_id || d.model_id == requested_model_id)
        .filter(|(_, d)| d.available)
        // A model marked disabled in the registry is not routable.
        .filter(|(_, d)| {
            registry
                .models
                .get(&d.model)
                .map(|m| m.enabled)
                .unwrap_or(true)
        })
        .filter_map(|(key, d)| {
            // Join to the provider; unknown references cannot form a candidate.
            let provider = registry.providers.get(&d.provider)?;
            // Skip providers that are disabled.
            if !provider.enabled {
                return None;
            }
            // Drop unsupported-streaming candidates for streaming requests.
            if streaming && d.capabilities.streaming == TriState::Unsupported {
                return None;
            }
            Some(Candidate {
                key: key.clone(),
                deployment: d.clone(),
                provider: provider.clone(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use umr_core::deployment::Capabilities;
    use umr_core::model::Model;
    use umr_core::provider::ProviderKind;
    use umr_core::secret::SecretRef;

    /// Build a registry with two conceptual models and several deployments.
    ///
    /// Model `gpt-clone` is served by four deployments exercising every filter:
    ///
    /// * `alpha`  — available, provider enabled, streaming `Unknown`  -> kept
    /// * `beta`   — available, provider **disabled**                   -> dropped
    /// * `gamma`  — available, provider enabled, streaming `Unsupported` -> dropped
    /// * `alpha2` — **unavailable**, provider enabled, streaming `Unknown` -> dropped
    ///
    /// Model `other` is served by a single `alpha` deployment for the
    /// model-id filter test.
    fn sample_registry() -> Registry {
        let mut r = Registry::new();

        let mut alpha = Provider::hosted(
            "Alpha",
            ProtocolId::openai_chat(),
            "https://alpha.example/v1",
            umr_core::provider::Authentication::Bearer {
                secret_ref: SecretRef::keychain("alpha"),
            },
        );
        alpha.kind = ProviderKind::Local;
        r.providers.insert("alpha".into(), alpha);

        let mut beta = Provider::hosted(
            "Beta",
            ProtocolId::openai_chat(),
            "https://beta.example/v1",
            umr_core::provider::Authentication::None,
        );
        beta.enabled = false;
        r.providers.insert("beta".into(), beta);

        let gamma = Provider::hosted(
            "Gamma",
            ProtocolId::openai_chat(),
            "https://gamma.example/v1",
            umr_core::provider::Authentication::None,
        );
        r.providers.insert("gamma".into(), gamma);

        r.models
            .insert("gpt-clone".into(), Model::new("GPT Clone", ["coding"]));
        r.models
            .insert("other".into(), Model::new("Other", ["misc"]));

        // available + provider enabled + streaming Unknown  -> kept
        let mut d1 = Deployment::new("gpt-clone", "alpha", "alpha/gpt-clone");
        d1.capabilities.streaming = TriState::Unknown;
        r.deployments.insert("d1".into(), d1);

        // available + provider DISABLED  -> dropped
        let mut d2 = Deployment::new("gpt-clone", "beta", "beta/gpt-clone");
        d2.capabilities.streaming = TriState::Unknown;
        r.deployments.insert("d2".into(), d2);

        // available + provider enabled + streaming Unsupported  -> dropped (streaming)
        let mut d3 = Deployment::new("gpt-clone", "gamma", "gamma/gpt-clone");
        d3.capabilities.streaming = TriState::Unsupported;
        r.deployments.insert("d3".into(), d3);

        // UNAVAILABLE + provider enabled  -> dropped
        let mut d4 = Deployment::new("gpt-clone", "alpha", "alpha/gpt-clone-v2");
        d4.available = false;
        d4.capabilities.streaming = TriState::Unknown;
        r.deployments.insert("d4".into(), d4);

        // A different model, so we can assert the model-id filter.
        let d5 = Deployment::new("other", "alpha", "alpha/other");
        r.deployments.insert("d5".into(), d5);

        // Deployment referencing an UNKNOWN provider -> cannot form a candidate.
        let d6 = Deployment::new("gpt-clone", "ghost", "alpha/gpt-clone-ghost");
        r.deployments.insert("d6".into(), d6);

        r
    }

    #[test]
    fn deployment_model_id_acts_as_implicit_alias() {
        let r = sample_registry();
        // `d1` has model `gpt-clone` and model_id `alpha/gpt-clone`.
        let by_model_id = resolve_candidates("alpha/gpt-clone", &r, false);
        assert_eq!(by_model_id.len(), 1);
        assert_eq!(by_model_id[0].deployment.model, "gpt-clone");
        assert_eq!(by_model_id[0].provider.name, "Alpha");
        // Unknown ids still yield no candidates.
        assert!(resolve_candidates("alpha/does-not-exist", &r, false).is_empty());
    }

    #[test]
    fn empty_registry_yields_no_candidates() {
        let r = Registry::new();
        assert!(resolve_candidates("anything", &r, true).is_empty());
    }

    #[test]
    fn unknown_model_yields_no_candidates() {
        let r = sample_registry();
        assert!(resolve_candidates("does-not-exist", &r, true).is_empty());
    }

    #[test]
    fn filter_keeps_only_available_enabled_known_providers() {
        let r = sample_registry();
        let cands = resolve_candidates("gpt-clone", &r, true);
        // Only the `alpha`/`alpha/gpt-clone` deployment survives all four filters.
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].provider.name, "Alpha");
        assert_eq!(cands[0].deployment.model_id, "alpha/gpt-clone");
    }

    #[test]
    fn streaming_flag_gates_unsupported_capability_but_keeps_unknown() {
        let r = sample_registry();

        // With `streaming = false`, the `gamma` (Unsupported) and `d4`
        // (unavailable) deployments are still filtered, but the streaming
        // capability check does not drop `gamma`.
        let non_stream = resolve_candidates("gpt-clone", &r, false);
        let non_stream_provs: Vec<&str> = non_stream
            .iter()
            .map(|c| c.provider.name.as_str())
            .collect();
        assert!(non_stream_provs.contains(&"Alpha"));
        assert!(non_stream_provs.contains(&"Gamma"));
        assert!(!non_stream_provs.contains(&"Beta"));

        // With `streaming = true`, `gamma` (Unsupported) is additionally dropped.
        let stream = resolve_candidates("gpt-clone", &r, true);
        let stream_provs: Vec<&str> = stream.iter().map(|c| c.provider.name.as_str()).collect();
        assert!(stream_provs.contains(&"Alpha"));
        assert!(!stream_provs.contains(&"Gamma"));
        assert!(!stream_provs.contains(&"Beta"));
    }

    #[test]
    fn missing_provider_reference_cannot_form_candidate() {
        let r = sample_registry(); // `d6` points at provider `ghost` (unknown)
        let cands = resolve_candidates("gpt-clone", &r, true);
        assert!(cands.iter().all(|c| c.provider.name != "Ghost"));
        assert!(!cands
            .iter()
            .any(|c| c.deployment.model_id == "alpha/gpt-clone-ghost"));
    }

    #[test]
    fn protocol_override_wins_over_provider_protocol() {
        let mut r = sample_registry();
        // Give the surviving `alpha/gpt-clone` deployment an explicit protocol
        // that differs from the provider's default (`openai-chat`).
        r.deployments.get_mut("d1").unwrap().protocol = Some(ProtocolId::openai_responses());

        let cands = resolve_candidates("gpt-clone", &r, true);
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].protocol(), &ProtocolId::openai_responses());
    }

    #[test]
    fn missing_protocol_falls_back_to_provider_protocol() {
        let r = sample_registry(); // `d1` has `protocol: None`
        let cands = resolve_candidates("gpt-clone", &r, true);
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].protocol(), &ProtocolId::openai_chat());
    }

    #[test]
    fn candidate_fields_are_accessible() {
        let r = sample_registry();
        let cands = resolve_candidates("gpt-clone", &r, false);
        let c = &cands[0];
        assert_eq!(c.deployment.model, "gpt-clone");
        assert_eq!(c.provider.name, "Alpha");
        assert_eq!(c.deployment.capabilities, Capabilities::default());
    }
}
