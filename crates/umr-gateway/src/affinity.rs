//! Provider-affinity routing policy (design §3.2).
//!
//! Encodes "serve locally when you can" by preferring
//! [`ProviderKind::Local`] (this machine), then [`ProviderKind::Network`]
//! (LAN), then [`ProviderKind::Hosted`] (third-party). The candidate of the
//! best-available kind is chosen; ties (several candidates of the same kind)
//! keep the earliest registry position.

use umr_core::provider::ProviderKind;

use crate::resolver::Candidate;
use crate::router::Router;

/// Rank a [`ProviderKind`] for affinity: `0` is most preferred.
fn kind_rank(kind: ProviderKind) -> u8 {
    match kind {
        ProviderKind::Local => 0,
        ProviderKind::Network => 1,
        ProviderKind::Hosted => 2,
    }
}

/// Provider-affinity router (design §3.2).
///
/// Stateless: it always returns the highest-priority kind present in the
/// candidate list, breaking ties by earliest position.
#[derive(Debug, Default, Clone, Copy)]
pub struct ProviderAffinity;

impl ProviderAffinity {
    /// Create the affinity router.
    pub fn new() -> Self {
        Self
    }
}

impl Router for ProviderAffinity {
    fn select(&mut self, candidates: &[Candidate]) -> Option<Candidate> {
        candidates
            .iter()
            .min_by_key(|c| kind_rank(c.provider.kind))
            .cloned()
    }
}

/// Exposed so callers/tests can reason about the ordering directly: feed it the
/// providers' kinds and get them back sorted from most to least preferred.
pub fn preferred_order(providers: &[ProviderKind]) -> Vec<ProviderKind> {
    let mut kinds = providers.to_vec();
    kinds.sort_by_key(|kind: &ProviderKind| kind_rank(*kind));
    kinds
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolver::resolve_candidates;
    use umr_core::deployment::Deployment;
    use umr_core::model::Model;
    use umr_core::protocol::ProtocolId;
    use umr_core::provider::Provider;
    use umr_core::provider::ProviderKind;
    use umr_core::registry::Registry;

    /// Registry whose three deployments map to Local / Network / Hosted.
    fn mixed_kind_registry() -> Registry {
        let mut r = Registry::new();
        let local = Provider::hosted(
            "Local",
            ProtocolId::openai_chat(),
            "http://localhost:8000/v1",
            umr_core::provider::Authentication::None,
        );
        let local = with_kind(local, ProviderKind::Local);
        let network = with_kind(
            Provider::hosted(
                "Network",
                ProtocolId::openai_chat(),
                "http://lan.local/v1",
                umr_core::provider::Authentication::None,
            ),
            ProviderKind::Network,
        );
        let hosted = Provider::hosted(
            "Hosted",
            ProtocolId::openai_chat(),
            "https://hosted.example/v1",
            umr_core::provider::Authentication::None,
        );

        r.providers.insert("local".into(), local);
        r.providers.insert("network".into(), network);
        r.providers.insert("hosted".into(), hosted);

        r.models.insert("m".into(), Model::new("M", ["misc"]));
        r.deployments
            .insert("d1".into(), Deployment::new("m", "local", "local/m"));
        r.deployments
            .insert("d2".into(), Deployment::new("m", "network", "net/m"));
        r.deployments
            .insert("d3".into(), Deployment::new("m", "hosted", "hosted/m"));
        r
    }

    fn with_kind(p: Provider, kind: ProviderKind) -> Provider {
        let mut p = p;
        p.kind = kind;
        p
    }

    #[test]
    fn local_is_prefered_over_network_and_hosted() {
        let r = mixed_kind_registry();
        let cands = resolve_candidates("m", &r, true);
        let mut aff = ProviderAffinity::new();
        let chosen = aff.select(&cands).expect("non-empty");
        assert_eq!(chosen.provider.name, "Local");
    }

    #[test]
    fn network_is_prefered_over_hosted_when_no_local() {
        let mut r = mixed_kind_registry();
        // Turn the local deployment's provider off so only Network + Hosted remain.
        r.providers.get_mut("local").unwrap().enabled = false;

        let cands = resolve_candidates("m", &r, true);
        let names: Vec<&str> = cands.iter().map(|c| c.provider.name.as_str()).collect();
        assert_eq!(names, vec!["Network", "Hosted"]);

        let mut aff = ProviderAffinity::new();
        let chosen = aff.select(&cands).expect("non-empty");
        assert_eq!(chosen.provider.name, "Network");
    }

    #[test]
    fn hosted_when_it_is_the_only_option() {
        let mut r = mixed_kind_registry();
        r.providers.get_mut("local").unwrap().enabled = false;
        r.providers.get_mut("network").unwrap().enabled = false;

        let cands = resolve_candidates("m", &r, true);
        let mut aff = ProviderAffinity::new();
        let chosen = aff.select(&cands).expect("non-empty");
        assert_eq!(chosen.provider.name, "Hosted");
    }

    #[test]
    fn empty_list_returns_none() {
        let mut aff = ProviderAffinity::new();
        assert!(aff.select(&[]).is_none());
    }

    #[test]
    fn preferred_order_reflects_local_then_network_then_hosted() {
        let providers = [
            ProviderKind::Hosted,
            ProviderKind::Local,
            ProviderKind::Network,
        ];
        assert_eq!(
            preferred_order(&providers),
            vec![
                ProviderKind::Local,
                ProviderKind::Network,
                ProviderKind::Hosted
            ]
        );
    }
}
