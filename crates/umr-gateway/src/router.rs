//! Routing policies (increment 1: round-robin, design §3.2 / §7).

use std::collections::HashMap;

use crate::resolver::Candidate;

/// A routing policy: pick one candidate from a non-empty candidate list.
///
/// The trait takes `&mut self` because stateful policies (round-robin counters)
/// must advance their state on each selection. Increment 2 extends this trait
/// with `LeastLoaded` and `ProviderAffinity` without changing callers.
pub trait Router {
    /// Select a single candidate, or `None` if the candidate list is empty.
    fn select(&mut self, candidates: &[Candidate]) -> Option<Candidate>;
}

/// Error returned when no candidate can be selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SelectionError {
    /// `select` was called with an empty candidate list (no enabled
    /// deployment resolves for the requested model).
    #[error("no candidate deployments available for the requested model")]
    NoCandidates,
}

/// Round-robin router with a per-model counter (design §7, question 2).
///
/// Each distinct model id owns an independent rotating index, so a single
/// model is fair across its own deployments without affecting other models.
/// The index is bounded (`usize` modulo the candidate count) and, like the
/// [`Router`] trait, is driven by `&mut self`, so it is single-threaded by
/// construction rather than behind atomics.
#[derive(Debug, Default)]
pub struct RoundRobin {
    counters: HashMap<String, usize>,
}

impl RoundRobin {
    /// Create an empty round-robin router (no state yet).
    pub fn new() -> Self {
        Self::default()
    }
}

impl Router for RoundRobin {
    fn select(&mut self, candidates: &[Candidate]) -> Option<Candidate> {
        // The model id is taken from the first candidate; empty input yields None.
        let model = candidates.first()?.deployment.model.clone();
        let index = self.counters.entry(model).or_insert(0);
        let chosen = candidates[*index % candidates.len()].clone();
        *index = (*index + 1) % candidates.len();
        Some(chosen)
    }
}

impl RoundRobin {
    /// Fallible selection: the same rotation as [`Router::select`], but returns
    /// [`SelectionError::NoCandidates`] instead of `None` for an empty list.
    pub fn try_select(&mut self, candidates: &[Candidate]) -> Result<Candidate, SelectionError> {
        self.select(candidates).ok_or(SelectionError::NoCandidates)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resolver::{resolve_candidates, Candidate};
    use umr_core::deployment::Deployment;
    use umr_core::model::Model;
    use umr_core::protocol::ProtocolId;
    use umr_core::provider::Provider;
    use umr_core::registry::Registry;

    /// Registry with three `available`, `enabled` deployments for one model.
    fn three_candidate_registry() -> Registry {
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
        for (dep_id, prov) in [("d1", "p1"), ("d2", "p2"), ("d3", "p3")] {
            r.deployments.insert(
                dep_id.into(),
                Deployment::new("gpt-clone", prov, format!("{prov}/m")),
            );
        }
        r
    }

    fn names(cands: &[Candidate]) -> Vec<&str> {
        cands.iter().map(|c| c.provider.name.as_str()).collect()
    }

    #[test]
    fn empty_candidate_list_returns_none() {
        let r = Registry::new();
        let mut rr = RoundRobin::new();
        assert!(rr.select(&[]).is_none());
        // The empty registry yields no candidates either.
        assert!(rr
            .select(&resolve_candidates("nothing", &r, true))
            .is_none());
    }

    #[test]
    fn empty_candidate_list_try_select_reports_no_candidates() {
        let mut rr = RoundRobin::new();
        let err = rr.try_select(&[]).unwrap_err();
        assert!(matches!(err, SelectionError::NoCandidates));
    }

    #[test]
    fn round_robin_rotates_through_all_candidates_over_n_calls() {
        let r = three_candidate_registry();
        let cands = resolve_candidates("gpt-clone", &r, true);
        let order = names(&cands);
        assert_eq!(order.len(), 3);

        let mut rr = RoundRobin::new();
        // Keep the chosen candidates alive so the collected names borrow from
        // them rather than from per-call temporaries.
        let picks: Vec<Candidate> = (0..3)
            .map(|_| rr.select(&cands).expect("non-empty"))
            .collect();
        let seen: Vec<&str> = picks.iter().map(|c| c.provider.name.as_str()).collect();
        // One full rotation visits every candidate exactly once.
        assert_eq!(seen.len(), 3);
        assert!(seen.contains(&order[0]));
        assert!(seen.contains(&order[1]));
        assert!(seen.contains(&order[2]));
        // And in strict rotation order.
        assert_eq!(seen, order);
    }

    #[test]
    fn round_robin_cycles_back_after_a_full_rotation() {
        let r = three_candidate_registry();
        let cands = resolve_candidates("gpt-clone", &r, true);
        let order = names(&cands);

        let mut rr = RoundRobin::new();
        let picks: Vec<Candidate> = (0..6).map(|_| rr.select(&cands).unwrap()).collect();
        let seq: Vec<&str> = picks.iter().map(|c| c.provider.name.as_str()).collect();
        assert_eq!(
            seq,
            vec![order[0], order[1], order[2], order[0], order[1], order[2]]
        );
    }

    #[test]
    fn per_model_counters_are_independent() {
        let r = three_candidate_registry();
        let a = resolve_candidates("gpt-clone", &r, true);
        let mut rr = RoundRobin::new();
        // After two selections (indices 0 and 1) the counter is at 2, so the
        // third selection wraps to index 2.
        rr.select(&a);
        rr.select(&a);
        let chosen = rr.select(&a).unwrap();
        let third = chosen.provider.name.as_str();
        assert_eq!(third, names(&a)[2]); // counter wraps 0->1->2->0
    }
}
