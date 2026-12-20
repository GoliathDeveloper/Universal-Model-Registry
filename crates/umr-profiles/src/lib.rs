//! Profile selection and resolution.
//!
//! Profiles are agent-independent. Resolution turns a profile + registry into
//! an ordered list of candidate deployments (primary, then fallbacks), so a
//! caller can try the primary and fall back without guessing (spec §8).

use umr_core::registry::Registry;

/// The ordered candidate deployments a profile resolves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedProfile {
    /// The profile name.
    pub name: String,
    /// Primary deployment id.
    pub primary: String,
    /// Fallback deployment ids, in priority order.
    pub fallbacks: Vec<String>,
}

impl ResolvedProfile {
    /// Try candidates in order; return the first that satisfies `predicate`.
    pub fn find<F>(&self, predicate: F) -> Option<&str>
    where
        F: Fn(&str) -> bool,
    {
        if predicate(&self.primary) {
            return Some(&self.primary);
        }
        self.fallbacks.iter().find_map(|fb| {
            if predicate(fb) {
                Some(fb.as_str())
            } else {
                None
            }
        })
    }
}

/// Resolve a profile name against the registry.
///
/// Returns `None` if the profile id is unknown. The registry's referential
/// integrity is assumed already validated by the caller.
pub fn resolve(registry: &Registry, profile_name: &str) -> Option<ResolvedProfile> {
    let profile = registry.profiles.get(profile_name)?;
    Some(ResolvedProfile {
        name: profile.name.clone(),
        primary: profile.deployment.clone(),
        fallbacks: profile.fallbacks.clone(),
    })
}

/// Resolve the registry default profile, falling back to the first defined one.
pub fn resolve_default(registry: &Registry) -> Option<ResolvedProfile> {
    match &registry.settings.default_profile {
        Some(name) => resolve(registry, name),
        None => registry
            .profiles
            .iter()
            .next()
            .map(|(_id, p)| ResolvedProfile {
                name: p.name.clone(),
                primary: p.deployment.clone(),
                fallbacks: p.fallbacks.clone(),
            }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use umr_models::sample::sample_registry;

    #[test]
    fn resolve_profile_orders_primary_then_fallbacks() {
        let reg = sample_registry();
        let resolved = resolve(&reg, "coding").unwrap();
        assert_eq!(resolved.primary, "glm-53-flash-openrouter");
        assert_eq!(resolved.fallbacks, vec!["ornith-15-mlx"]);
    }

    #[test]
    fn find_returns_first_matching_candidate() {
        let reg = sample_registry();
        let resolved = resolve(&reg, "coding").unwrap();
        // Primary is OpenAI-compatible; fallback is not.
        let chosen = resolved.find(|id| id == "ornith-15-mlx");
        assert_eq!(chosen, Some("ornith-15-mlx"));
    }

    #[test]
    fn default_profile_resolves() {
        let reg = sample_registry();
        let resolved = resolve_default(&reg).unwrap();
        assert_eq!(resolved.name, "Coding");
    }
}
