//! Request-time fallback across ranked candidates (design §3.4 / §5.1).
//!
//! When a request to the selected candidate fails (non-2xx, timeout, transport
//! error), the gateway advances to the next viable candidate in a ranked order
//! and retries. This module implements that iteration as a **pure** helper so it
//! can be unit-tested without any I/O: the "attempt" is an injected closure that
//! returns [`Ok`] on success or [`Err`] on a retryable failure.
//!
//! The gateway drives retries itself (backoff lives in the HTTP layer, increment
//! 3); this helper only defines *which* candidate to try next and *how many*
//! were attempted.

use std::fmt::Debug;

use crate::resolver::Candidate;

/// Outcome of a single candidate attempt.
///
/// The gateway distinguishes a successful response from a retryable failure so
/// it can advance down the ranked list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Attempt<T> {
    /// The provider returned a usable response.
    Success(T),
    /// The provider failed in a retryable way (timeout, transport, 5xx).
    Failed,
}

/// Error returned when every candidate has been exhausted.
///
/// Carries the number of attempts made (for the `x-umr-attempts` header, design
/// §5.3) and the last error, so the gateway can surface the most recent failure.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FallbackError<E> {
    /// Number of candidates tried before giving up.
    pub attempts: usize,
    /// The most recent failure, if any.
    pub last_error: Option<E>,
}

impl<E: Debug> FallbackError<E> {
    /// Human-readable summary including the attempt count.
    pub fn summary(&self) -> String {
        match &self.last_error {
            Some(e) => format!("all {} candidates failed: {:?}", self.attempts, e),
            None => format!("all {} candidates failed", self.attempts),
        }
    }
}

/// Try the candidates in the given order, returning the first success.
///
/// Candidates are attempted left-to-right (the *ranked* order, typically health
/// / affinity / least-loaded). The closure is invoked once per candidate until
/// one returns [`Attempt::Success`]; if every attempt fails the returned
/// [`FallbackError`] reports how many were tried.
pub fn try_in_order<T, E, F>(
    candidates: &[Candidate],
    mut attempt: F,
) -> Result<T, FallbackError<E>>
where
    F: FnMut(&Candidate) -> Result<T, E>,
{
    let mut last_error: Option<E> = None;
    for c in candidates.iter() {
        match attempt(c) {
            Ok(v) => return Ok(v),
            Err(e) => last_error = Some(e),
        }
    }
    Err(FallbackError {
        attempts: candidates.len(),
        last_error,
    })
}

/// Rank the candidates starting at a round-robin `start` offset.
///
/// A gateway keeps a per-model round-robin position so the *next* request is
// tried starting from a different candidate each time. This rotates the ranked
/// slice to begin at `start % candidates.len()` while keeping the remaining
/// candidates in their original (preferred) order.
pub fn rotate_ranking(candidates: &[Candidate], start: usize) -> Vec<&Candidate> {
    if candidates.is_empty() {
        return Vec::new();
    }
    let offset = start % candidates.len();
    (0..candidates.len())
        .map(|i| &candidates[(offset + i) % candidates.len()])
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use umr_core::deployment::Deployment;
    use umr_core::model::Model;
    use umr_core::protocol::ProtocolId;
    use umr_core::provider::Provider;
    use umr_core::registry::Registry;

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
        r.models.insert("m".into(), Model::new("M", ["misc"]));
        for (dep, prov) in [("d1", "p1"), ("d2", "p2"), ("d3", "p3")] {
            r.deployments
                .insert(dep.into(), Deployment::new("m", prov, format!("{prov}/m")));
        }
        r
    }

    #[test]
    fn stops_at_first_success_in_order() {
        let r = three_candidate_registry();
        let cands: Vec<Candidate> = r
            .deployments
            .iter()
            .map(|(k, d)| Candidate {
                key: k.clone(),
                deployment: d.clone(),
                provider: r.providers[&d.provider].clone(),
            })
            .collect();

        // First candidate fails, second succeeds -> it wins, third is never tried.
        let result: Result<String, FallbackError<String>> = try_in_order(&cands, |c| {
            if c.provider.name == "One" {
                Err("boom".to_string())
            } else {
                Ok(c.provider.name.clone())
            }
        });
        assert_eq!(result.unwrap(), "Two");
    }

    #[test]
    fn iterates_all_candidates_in_order_when_all_fail() {
        let r = three_candidate_registry();
        let cands: Vec<Candidate> = r
            .deployments
            .iter()
            .map(|(k, d)| Candidate {
                key: k.clone(),
                deployment: d.clone(),
                provider: r.providers[&d.provider].clone(),
            })
            .collect();

        let err =
            try_in_order::<String, String, _>(&cands, |_| Err("down".to_string())).unwrap_err();
        assert_eq!(err.attempts, 3);
        assert_eq!(err.last_error.as_deref(), Some("down"));
        assert!(err.summary().contains("3"));
    }

    #[test]
    fn empty_candidate_list_fails_immediately() {
        let err = try_in_order::<String, String, _>(&[], |_| Err("x".to_string())).unwrap_err();
        assert_eq!(err.attempts, 0);
        assert!(err.last_error.is_none());
    }

    #[test]
    fn rotate_ranking_starts_at_offset_and_keeps_remaining_order() {
        let r = three_candidate_registry();
        let cands: Vec<Candidate> = r
            .deployments
            .iter()
            .map(|(k, d)| Candidate {
                key: k.clone(),
                deployment: d.clone(),
                provider: r.providers[&d.provider].clone(),
            })
            .collect();
        let order: Vec<String> = cands.iter().map(|c| c.provider.name.clone()).collect();
        assert_eq!(order, vec!["One", "Two", "Three"]);

        // Starting at offset 2 rotates so the list begins at "Three".
        let rotated = rotate_ranking(&cands, 2);
        let names: Vec<&str> = rotated.iter().map(|c| c.provider.name.as_str()).collect();
        assert_eq!(names, vec!["Three", "One", "Two"]);

        // Offset beyond the list wraps (modulo).
        let wrapped = rotate_ranking(&cands, 4);
        let names: Vec<&str> = wrapped.iter().map(|c| c.provider.name.as_str()).collect();
        assert_eq!(names, vec!["Two", "Three", "One"]);
    }
}
