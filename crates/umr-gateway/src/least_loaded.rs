//! Least-loaded routing policy (design §3.2).
//!
//! Uses the server telemetry `ServerStats::busy_tokens` (`Option<u64>`) when it
//! is available: the candidate with the **smallest** number of busy tokens is
//! selected (a `None` busy count means "unbounded capacity", so it is treated
//! as `0`, i.e. the emptiest possible queue).
//!
//! When **no** candidate carries telemetry, there is nothing to compare, so the
//! router falls back to round-robin selection over the full candidate list.

use std::collections::HashMap;

use crate::resolver::Candidate;
use crate::router::{RoundRobin, Router};

/// Least-loaded router (design §3.2).
///
/// Holds a per-provider busy-token reading. A provider present in `busy` has
/// telemetry (its value is `busy_tokens`, with `None` normalised to `0`); a
/// provider absent from `busy` has no telemetry for the moment. When no
/// candidate has telemetry at selection time, a [`RoundRobin`] fallback rotates
/// instead of guessing.
#[derive(Debug, Default)]
pub struct LeastLoaded {
    /// provider name -> busy tokens (`0` means the server reported no queue).
    busy: HashMap<String, u64>,
    /// Round-robin fallback engine, reused when telemetry is absent.
    fallback: RoundRobin,
}

impl LeastLoaded {
    /// Create an empty router with no telemetry yet.
    pub fn new() -> Self {
        Self {
            busy: HashMap::new(),
            fallback: RoundRobin::new(),
        }
    }

    /// Builder-style constructor from a ready-made busy-token map.
    pub fn from_busy(busy: HashMap<String, u64>) -> Self {
        Self {
            busy,
            fallback: RoundRobin::new(),
        }
    }

    /// Record/refresh the busy-token reading for a provider name.
    ///
    /// Pass `0` when the server reports no queue (i.e. `busy_tokens` was
    /// `None` / unbounded).
    pub fn attach(&mut self, provider_name: impl Into<String>, busy_tokens: u64) -> &mut Self {
        self.busy.insert(provider_name.into(), busy_tokens);
        self
    }

    /// Whether any telemetry is currently known.
    pub fn has_telemetry(&self) -> bool {
        !self.busy.is_empty()
    }

    /// The busy-token reading known for a provider name (if any).
    pub fn busy_of(&self, provider_name: &str) -> Option<u64> {
        self.busy.get(provider_name).copied()
    }
}

impl Router for LeastLoaded {
    fn select(&mut self, candidates: &[Candidate]) -> Option<Candidate> {
        // Candidates that carry a telemetry reading.
        let measured: Vec<&Candidate> = candidates
            .iter()
            .filter(|c| self.busy.contains_key(&c.provider.name))
            .collect();

        // No telemetry for anyone: fall back to round-robin over all candidates.
        if measured.is_empty() {
            return self.fallback.select(candidates);
        }

        // Smallest busy_tokens wins; `min_by_key` keeps the earliest candidate on
        // ties, giving a stable, deterministic choice.
        measured
            .into_iter()
            .min_by_key(|c| self.busy[&c.provider.name])
            .cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolver::resolve_candidates;
    use umr_core::deployment::Deployment;
    use umr_core::model::Model;
    use umr_core::protocol::ProtocolId;
    use umr_core::provider::Provider;
    use umr_core::registry::Registry;

    fn registry_with_busy() -> (Registry, Vec<String>) {
        let mut r = Registry::new();
        for (id, name) in [("p1", "One"), ("p2", "Two"), ("p3", "Three")] {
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
        r.models
            .insert("gpt-clone".into(), Model::new("GPT Clone", ["coding"]));
        for (dep, prov) in [("d1", "p1"), ("d2", "p2"), ("d3", "p3")] {
            r.deployments.insert(
                dep.into(),
                Deployment::new("gpt-clone", prov, format!("{prov}/m")),
            );
        }
        (r, vec!["One".into(), "Two".into(), "Three".into()])
    }

    #[test]
    fn smallest_busy_tokens_is_selected() {
        let (r, _names) = registry_with_busy();
        let cands = resolve_candidates("gpt-clone", &r, true);

        let mut lr = LeastLoaded::new();
        // p2 ("Two") is the least loaded.
        lr.attach("One", 10).attach("Two", 5).attach("Three", 20);

        let chosen = lr.select(&cands).expect("non-empty");
        assert_eq!(chosen.provider.name, "Two");
    }

    #[test]
    fn ties_break_to_earliest_candidate() {
        let (r, _names) = registry_with_busy();
        let cands = resolve_candidates("gpt-clone", &r, true);

        let mut lr = LeastLoaded::new();
        lr.attach("One", 7).attach("Two", 7).attach("Three", 7);

        // All equal: `min_by_key` keeps the first (registry order).
        let chosen = lr.select(&cands).expect("non-empty");
        assert_eq!(chosen.provider.name, "One");
    }

    #[test]
    fn absent_busy_tokens_treated_as_zero_and_wins() {
        let (r, _names) = registry_with_busy();
        let cands = resolve_candidates("gpt-clone", &r, true);

        let mut lr = LeastLoaded::new();
        // "Two" reported telemetry but an empty/absent queue (`busy_tokens ==
        // None`), so it is normalised to 0 (unbounded capacity) and becomes the
        // emptiest. "One" and "Three" are heavily loaded.
        lr.attach("One", 100).attach("Two", 0).attach("Three", 100);

        let chosen = lr.select(&cands).expect("non-empty");
        assert_eq!(chosen.provider.name, "Two");
    }

    #[test]
    fn partial_telemetry_ranks_measured_candidates_only() {
        let (r, _names) = registry_with_busy();
        let cands = resolve_candidates("gpt-clone", &r, true);

        let mut lr = LeastLoaded::new();
        // "Three" is the lightest *measured* provider, but "Two" carries no
        // telemetry at all. Least-loaded ranks the measured candidates and
        // ignores the unmeasured one (telemetry-absence only triggers the
        // round-robin fallback when nobody is measured).
        lr.attach("One", 50).attach("Three", 10);

        let chosen = lr.select(&cands).expect("non-empty");
        assert_eq!(chosen.provider.name, "Three");
    }

    #[test]
    fn no_telemetry_falls_back_to_round_robin_rotation() {
        let (r, names) = registry_with_busy();
        let cands = resolve_candidates("gpt-clone", &r, true);

        let mut lr = LeastLoaded::new();
        assert!(!lr.has_telemetry());

        // With no telemetry recorded, every call rotates through the candidates.
        let picks: Vec<String> = (0..3)
            .map(|_| lr.select(&cands).expect("non-empty").provider.name)
            .collect();
        assert_eq!(picks, names);
    }

    #[test]
    fn fallback_uses_independent_per_model_counter() {
        let (r, _names) = registry_with_busy();
        let cands = resolve_candidates("gpt-clone", &r, true);

        let mut lr = LeastLoaded::new();
        lr.select(&cands); // index 0
        let chosen = lr.select(&cands).expect("non-empty");
        assert_eq!(chosen.provider.name, "Two"); // index 1
    }

    #[test]
    fn empty_list_returns_none() {
        let mut lr = LeastLoaded::new();
        assert!(lr.select(&[]).is_none());
    }
}
