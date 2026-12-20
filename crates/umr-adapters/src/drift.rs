//! Baseline drift detection (Milestone 5 increment 5b).
//!
//! Compare a stored [`RegistrySnapshot`] against the current [`Registry`] and
//! report what changed (added / removed / changed). Pure and deterministic: no
//! I/O, no clock, no randomness, so repeated runs over the same inputs always
//! produce identical output.
//!
//! The terse string used to fingerprint each entity lives in exactly one place
//! ([`provider_key`] / [`model_key`] / …). [`snapshot_registry`] and
//! [`detect_drift`] both build their maps from those same helpers, so a
//! snapshot taken of a registry can never report that registry as "drifted".

use std::collections::BTreeMap;

use umr_core::model::{Modality, Model};
use umr_core::provider::{Provider, ProviderKind};
use umr_core::registry::Registry;

/// A point-in-time snapshot of a registry's key collections.
///
/// Each map is keyed by the entity's stable id and carries a terse,
/// deterministic string form of that entity, so two snapshots taken at
/// different times can be diffed cheaply.
#[derive(Debug, Clone, Default)]
pub struct RegistrySnapshot {
    /// Provider id -> terse provider string.
    pub providers: BTreeMap<String, String>,
    /// Model id -> terse model string.
    pub models: BTreeMap<String, String>,
    /// Agent id -> enabled flag as a string.
    pub agents: BTreeMap<String, String>,
    /// Profile id -> terse profile string.
    pub profiles: BTreeMap<String, String>,
}

/// The terse string form of a provider used for snapshotting.
fn provider_key(p: &Provider) -> String {
    format!(
        "{}|{}|{}|{}",
        provider_kind_str(p.kind),
        p.name,
        p.protocol,
        p.base_url
    )
}

/// The terse string form of a model used for snapshotting.
fn model_key(m: &Model) -> String {
    let modalities: Vec<&str> = m.modalities.iter().map(modality_str).collect();
    format!(
        "{}|{}|{}",
        m.name,
        m.publisher.as_deref().unwrap_or_default(),
        modalities.join(",")
    )
}

/// The terse string form of an agent (its enabled flag).
fn agent_enabled(a: &umr_core::agent::Agent) -> String {
    a.enabled.to_string()
}

/// The terse string form of a profile (`name -> deployment`).
fn profile_key(p: &umr_core::profile::Profile) -> String {
    format!("{}->{}", p.name, p.deployment)
}

/// [`ProviderKind`] as its `snake_case` serde string.
fn provider_kind_str(kind: ProviderKind) -> String {
    match kind {
        ProviderKind::Hosted => "hosted".to_string(),
        ProviderKind::Network => "network".to_string(),
        ProviderKind::Local => "local".to_string(),
    }
}

/// [`Modality`] as its `snake_case` serde string.
fn modality_str(m: &Modality) -> &'static str {
    match m {
        Modality::Text => "text",
        Modality::Image => "image",
        Modality::Audio => "audio",
        Modality::Video => "video",
    }
}

/// Capture the current registry into a snapshot (terse, deterministic strings).
pub fn snapshot_registry(registry: &Registry) -> RegistrySnapshot {
    RegistrySnapshot {
        providers: registry
            .providers
            .iter()
            .map(|(k, p)| (k.clone(), provider_key(p)))
            .collect(),
        models: registry
            .models
            .iter()
            .map(|(k, m)| (k.clone(), model_key(m)))
            .collect(),
        agents: registry
            .agents
            .iter()
            .map(|(k, a)| (k.clone(), agent_enabled(a)))
            .collect(),
        profiles: registry
            .profiles
            .iter()
            .map(|(k, p)| (k.clone(), profile_key(p)))
            .collect(),
    }
}

/// The nature of a diff between a snapshot entry and the current registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangeKind {
    /// Present in the current registry, absent from the snapshot.
    Added,
    /// Present in the snapshot, absent from the current registry.
    Removed,
    /// Present in both, but its terse form differs.
    Changed,
}

/// One recorded difference between a snapshot and the current registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriftEntry {
    /// Which collection changed: `"providers"`, `"models"`, `"agents"`, `"profiles"`.
    pub section: &'static str,
    /// The entity id that drifted.
    pub target: String,
    /// What kind of change occurred.
    pub change: ChangeKind,
    /// Human-readable detail, e.g. `"was X, now Y"`.
    pub detail: String,
}

/// Diff a stored snapshot against the current registry. Pure.
///
/// [`snapshot_registry`] and this function build their maps from the exact same
/// helpers above, so diffing a snapshot of a registry against that same
/// registry yields no entries.
pub fn detect_drift(snapshot: &RegistrySnapshot, current: &Registry) -> Vec<DriftEntry> {
    let mut out = Vec::new();

    let current_providers: BTreeMap<String, String> = current
        .providers
        .iter()
        .map(|(k, p)| (k.clone(), provider_key(p)))
        .collect();
    let current_models: BTreeMap<String, String> = current
        .models
        .iter()
        .map(|(k, m)| (k.clone(), model_key(m)))
        .collect();
    let current_agents: BTreeMap<String, String> = current
        .agents
        .iter()
        .map(|(k, a)| (k.clone(), agent_enabled(a)))
        .collect();
    let current_profiles: BTreeMap<String, String> = current
        .profiles
        .iter()
        .map(|(k, p)| (k.clone(), profile_key(p)))
        .collect();

    diff_map(
        "providers",
        &snapshot.providers,
        &current_providers,
        &mut out,
    );
    diff_map("models", &snapshot.models, &current_models, &mut out);
    diff_map("agents", &snapshot.agents, &current_agents, &mut out);
    diff_map("profiles", &snapshot.profiles, &current_profiles, &mut out);

    out
}

/// Diff two string maps for one section, appending drift entries to `out`.
///
/// An id present in `snap` but not `cur` is `Removed`; present in both with a
/// differing value is `Changed`; present in `cur` but not `snap` is `Added`.
fn diff_map(
    section: &'static str,
    snap: &BTreeMap<String, String>,
    cur: &BTreeMap<String, String>,
    out: &mut Vec<DriftEntry>,
) {
    for (k, v) in snap {
        match cur.get(k) {
            Some(nv) if nv != v => out.push(DriftEntry {
                section,
                target: k.clone(),
                change: ChangeKind::Changed,
                detail: format!("was {v}, now {nv}"),
            }),
            None => out.push(DriftEntry {
                section,
                target: k.clone(),
                change: ChangeKind::Removed,
                detail: format!("was {v}"),
            }),
            _ => {} // present and unchanged: nothing to report
        }
    }
    for (k, v) in cur {
        if snap.get(k).is_none() {
            out.push(DriftEntry {
                section,
                target: k.clone(),
                change: ChangeKind::Added,
                detail: format!("now {v}"),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use umr_core::agent::Agent;
    use umr_core::profile::Profile;
    use umr_core::protocol::ProtocolId;
    use umr_core::provider::Authentication;

    fn empty_registry() -> Registry {
        let mut r = Registry::new();
        r.settings = umr_core::registry::RegistrySettings::default();
        r
    }

    fn seeded() -> Registry {
        let mut r = empty_registry();
        r.providers.insert(
            "openrouter".into(),
            Provider::hosted(
                "OpenRouter",
                ProtocolId::openai_chat(),
                "https://openrouter.ai/api/v1",
                Authentication::None,
            ),
        );
        r.models
            .insert("glm".into(), Model::new("GLM-5.3-Flash", ["coding"]));
        r.agents.insert("opencode".into(), {
            let mut a = Agent::native();
            a.enabled = true;
            a
        });
        r.profiles
            .insert("coding".into(), Profile::new("Coding", "deployment"));
        r
    }

    #[test]
    fn same_registry_snapshot_then_drift_is_empty() {
        let r = seeded();
        let snap = snapshot_registry(&r);
        let drift = detect_drift(&snap, &r);
        assert!(
            drift.is_empty(),
            "snapshot of same registry must not drift: {drift:?}"
        );
    }

    #[test]
    fn empty_snapshot_vs_empty_registry_has_no_drift() {
        let r = empty_registry();
        let snap = snapshot_registry(&r);
        assert!(detect_drift(&snap, &r).is_empty());
    }

    #[test]
    fn added_provider_is_reported() {
        let snap = snapshot_registry(&empty_registry());
        let mut current = empty_registry();
        current.providers.insert(
            "new".into(),
            Provider::hosted(
                "New",
                ProtocolId::openai_chat(),
                "https://n",
                Authentication::None,
            ),
        );
        let drift = detect_drift(&snap, &current);
        assert_eq!(drift.len(), 1);
        assert_eq!(drift[0].section, "providers");
        assert_eq!(drift[0].target, "new");
        assert!(matches!(drift[0].change, ChangeKind::Added));
    }

    #[test]
    fn removed_provider_is_reported() {
        let r = seeded();
        let snap = snapshot_registry(&r);
        let mut current = empty_registry();
        current.providers.insert(
            "other".into(),
            Provider::hosted(
                "Other",
                ProtocolId::openai_chat(),
                "https://o",
                Authentication::None,
            ),
        );
        let drift = detect_drift(&snap, &current);
        assert!(drift.iter().any(|d| {
            d.section == "providers"
                && d.target == "openrouter"
                && matches!(d.change, ChangeKind::Removed)
        }));
    }

    #[test]
    fn changed_provider_name_is_reported_with_detail() {
        let r = seeded();
        let snap = snapshot_registry(&r);
        let mut current = empty_registry();
        current.providers.insert(
            "openrouter".into(),
            Provider::hosted(
                "OpenRouter renamed",
                ProtocolId::openai_chat(),
                "https://openrouter.ai/api/v1",
                Authentication::None,
            ),
        );
        let drift = detect_drift(&snap, &current);
        let entry = drift
            .iter()
            .find(|d| d.target == "openrouter")
            .expect("expected a changed openrouter entry");
        assert!(matches!(entry.change, ChangeKind::Changed));
        assert!(entry.detail.contains("was") && entry.detail.contains("now"));
    }

    #[test]
    fn changed_model_is_reported() {
        // Snapshot a model at [Text], then change its modalities to [Image];
        // `Model::new` seeds modalities to `[Text]` by default.
        let mut base = empty_registry();
        let mut text_model = Model::new("GLM", [""]);
        text_model.modalities = vec![Modality::Text];
        base.models.insert("glm".into(), text_model);
        let snap = snapshot_registry(&base);

        let mut current = empty_registry();
        let mut image_model = Model::new("GLM", [""]);
        image_model.modalities = vec![Modality::Image];
        current.models.insert("glm".into(), image_model);

        let drift = detect_drift(&snap, &current);
        let entry = drift
            .iter()
            .find(|d| d.section == "models" && d.target == "glm")
            .expect("expected a changed model entry");
        assert_eq!(entry.section, "models");
        assert!(matches!(entry.change, ChangeKind::Changed));
    }

    #[test]
    fn agent_enabled_to_disabled_is_changed() {
        let r = seeded();
        let snap = snapshot_registry(&r);
        let mut current = empty_registry();
        let mut a = Agent::native();
        a.enabled = false;
        current.agents.insert("opencode".into(), a);
        let drift = detect_drift(&snap, &current);
        assert!(drift.iter().any(|d| d.section == "agents"
            && d.target == "opencode"
            && matches!(d.change, ChangeKind::Changed)));
    }

    #[test]
    fn section_strings_are_correct() {
        let snap = RegistrySnapshot::default();
        let mut current = empty_registry();
        current.providers.insert(
            "p".into(),
            Provider::hosted(
                "P",
                ProtocolId::openai_chat(),
                "https://x",
                Authentication::None,
            ),
        );
        current.models.insert("m".into(), Model::new("M", ["text"]));
        current
            .profiles
            .insert("coding".into(), Profile::new("Coding", "d"));
        current.agents.insert("a".into(), {
            let mut a = Agent::native();
            a.enabled = true;
            a
        });
        let drift = detect_drift(&snap, &current);
        let sections: Vec<&str> = drift.iter().map(|d| d.section).collect();
        for s in ["providers", "models", "profiles", "agents"] {
            assert!(sections.contains(&s), "missing section {s} in {sections:?}");
        }
    }
}
