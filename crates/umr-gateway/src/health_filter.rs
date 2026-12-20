//! Health-aware pre-filter (design §3.3).
//!
//! A routing policy only ever sees *viable* candidates, so selection never
//! wastes a request on a provider that is known to be down. This module turns
//! the raw candidate list plus a per-provider health classification into a
//! filtered, **ranked** list:
//!
//! * [`ProviderHealth::Unreachable`] candidates are **excluded**.
//! * [`ProviderHealth::Slow`] candidates are **kept but ranked last**, so the
//!   least-loaded / round-robin policies still see them as a degraded fallback.
//! * [`ProviderHealth::Healthy`] candidates keep their original relative order.
//!
//! Everything here is pure and synchronous: the classification is injected as a
//! function (`&Provider -> ProviderHealth`), so no probe ever touches the
//! network inside the gateway. The [`probe_prefilter`] helper wires in the real
//! [`umr_providers::health::probe_provider`] for the live gateway, while tests
//! inject a deterministic classification.

use std::collections::HashMap;

use umr_core::provider::Provider;
use umr_providers::health::ProbeConnector;
use umr_providers::{probe_provider, ProviderHealth, ProviderHealthReport};

use crate::resolver::Candidate;

/// Classify a candidate's provider into a health outcome.
///
/// A boxed closure so `classifier_from_reports` can inject a strategy that
/// captures a probe-result map, without the gateway depending on a concrete
/// probe transport. [`prefilter_by_health`] is generic over `Fn`, so both this
/// boxed closure and a plain `fn` pointer are accepted.
pub type HealthClassifier<'a> = Box<dyn Fn(&Provider) -> ProviderHealth + 'a>;

/// Return the candidates that are safe to route to.
///
/// The `classify` closure maps each provider to its [`ProviderHealth`].
/// [`ProviderHealth::Unreachable`] candidates are dropped; [`ProviderHealth::Slow`]
/// candidates are retained but moved to the end (preserving their relative
/// order); [`ProviderHealth::Healthy`] candidates keep their original position.
/// Input order is otherwise preserved.
pub fn prefilter_by_health<F>(candidates: &[Candidate], classify: F) -> Vec<Candidate>
where
    F: Fn(&Provider) -> ProviderHealth,
{
    let mut healthy: Vec<Candidate> = Vec::new();
    let mut slow: Vec<Candidate> = Vec::new();

    for c in candidates {
        match classify(&c.provider) {
            ProviderHealth::Unreachable { .. } => {}
            ProviderHealth::Slow { .. } => slow.push(c.clone()),
            ProviderHealth::Healthy { .. } => healthy.push(c.clone()),
        }
    }

    healthy.append(&mut slow);
    healthy
}

/// Convenience wrapper over [`prefilter_by_health`] that probes each provider
/// through `connector` (design §3.3) instead of taking a pre-classified map.
///
/// Still pure from the gateway's point of view: the transport is the injected
/// `connector`, exactly as `health.rs` does, so this remains unit-testable with
/// a fake.
pub fn probe_prefilter<C: ProbeConnector>(
    candidates: &[Candidate],
    connector: &C,
) -> Vec<Candidate> {
    prefilter_by_health(candidates, |p| probe_provider(p, connector))
}

/// Build a [`HealthClassifier`] from an already-probed report per provider name.
///
/// Providers absent from `reports` are treated as [`ProviderHealth::Healthy`]
/// (i.e. unknown health is never a reason to drop a candidate from *listing* —
/// only live `Unreachable` excludes, per design §3.3).
pub fn classifier_from_reports(
    reports: &HashMap<String, ProviderHealthReport>,
) -> HealthClassifier<'_> {
    Box::new(move |p: &Provider| {
        reports
            .get(&p.name)
            .map(|r| r.health.clone())
            .unwrap_or(ProviderHealth::Healthy { latency_ms: 0 })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolver::resolve_candidates;
    use umr_core::model::Model;
    use umr_core::protocol::ProtocolId;
    use umr_core::provider::Provider;
    use umr_core::registry::Registry;

    /// Three providers so we can exercise every health branch.
    fn three_provider_registry() -> Registry {
        let mut r = Registry::new();
        for (id, name) in [("keep", "Keep"), ("slow", "Slow"), ("down", "Down")] {
            r.providers.insert(
                id.into(),
                Provider::hosted(
                    name,
                    ProtocolId::openai_chat(),
                    format!("https://{id}.example/v1"),
                    umr_core::provider::Authentication::None,
                ),
            );
        }
        r.models.insert("m".into(), Model::new("M", ["misc"]));
        for (dep, prov) in [("d1", "keep"), ("d2", "slow"), ("d3", "down")] {
            r.deployments
                .insert(dep.into(), Deployment::new("m", prov, format!("{prov}/m")));
        }
        r
    }

    use umr_core::deployment::Deployment;

    /// A classifier that marks one provider `Slow`, one `Unreachable`, rest `Healthy`.
    fn selective_classifier(p: &Provider) -> ProviderHealth {
        match p.name.as_str() {
            "Slow" => ProviderHealth::Slow {
                latency_ms: umr_providers::health::SLOW_THRESHOLD_MS + 1,
            },
            "Down" => ProviderHealth::Unreachable {
                reason: "connection refused".to_string(),
            },
            _ => ProviderHealth::Healthy { latency_ms: 5 },
        }
    }

    #[test]
    fn unreachable_candidates_are_excluded() {
        let r = three_provider_registry();
        let cands = resolve_candidates("m", &r, true);
        assert_eq!(cands.len(), 3);

        let kept = prefilter_by_health(&cands, selective_classifier);
        let names: Vec<&str> = kept.iter().map(|c| c.provider.name.as_str()).collect();
        // "Down" is excluded entirely.
        assert!(!names.contains(&"Down"));
        assert_eq!(names.len(), 2);
    }

    #[test]
    fn slow_candidates_are_kept_but_ranked_last() {
        let r = three_provider_registry();
        let cands = resolve_candidates("m", &r, true);

        let kept = prefilter_by_health(&cands, selective_classifier);
        let names: Vec<&str> = kept.iter().map(|c| c.provider.name.as_str()).collect();
        // Healthy "Keep" stays first, Slow "Slow" is deprioritised to the end.
        assert_eq!(names, vec!["Keep", "Slow"]);
    }

    #[test]
    fn all_healthy_preserves_order() {
        let r = three_provider_registry();
        let cands = resolve_candidates("m", &r, true);
        let kept = prefilter_by_health(&cands, |_| ProviderHealth::Healthy { latency_ms: 1 });
        let names: Vec<&str> = kept.iter().map(|c| c.provider.name.as_str()).collect();
        assert_eq!(names, vec!["Keep", "Slow", "Down"]);
    }

    #[test]
    fn empty_input_yields_no_candidates() {
        let kept = prefilter_by_health(&[], selective_classifier);
        assert!(kept.is_empty());
    }

    #[test]
    fn probe_prefilter_excludes_unreachable_via_fake_connector() {
        // URL-keyed fake connector: the "slow" provider is Slow, the "down"
        // provider refuses connection (Unreachable), everything else Healthy.
        struct Connector;
        impl ProbeConnector for Connector {
            fn probe(
                &self,
                url: &str,
            ) -> Result<
                Option<umr_providers::health::ProbeResponse>,
                umr_providers::health::ProbeError,
            > {
                if url.contains("slow") {
                    Ok(Some(umr_providers::health::ProbeResponse {
                        status_code: 200,
                        elapsed_ms: umr_providers::health::SLOW_THRESHOLD_MS + 1,
                    }))
                } else if url.contains("down") {
                    Ok(None) // connection refused -> Unreachable
                } else {
                    Ok(Some(umr_providers::health::ProbeResponse {
                        status_code: 200,
                        elapsed_ms: 5,
                    }))
                }
            }
        }

        let r = three_provider_registry();
        let cands = resolve_candidates("m", &r, true);
        let kept = probe_prefilter(&cands, &Connector);
        let names: Vec<&str> = kept.iter().map(|c| c.provider.name.as_str()).collect();
        // "Down" is Unreachable (dropped), "Slow" is Slow (kept but last),
        // "Keep" is Healthy (first).
        assert_eq!(names, vec!["Keep", "Slow"]);
    }

    #[test]
    fn classifier_from_reports_treats_unknown_as_healthy() {
        let mut reports = HashMap::new();
        reports.insert(
            "Down".to_string(),
            ProviderHealthReport {
                health: ProviderHealth::Unreachable { reason: "x".into() },
                stats: None,
            },
        );
        // "Keep" is absent from the map and defaults to Healthy.
        let classify = classifier_from_reports(&reports);
        let keep = Provider::hosted(
            "Keep",
            ProtocolId::openai_chat(),
            "https://keep.example/v1",
            umr_core::provider::Authentication::None,
        );
        assert!(classify(&keep).is_healthy());
    }
}
