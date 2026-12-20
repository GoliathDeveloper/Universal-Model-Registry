//! Pure sync-planning for the OpenCode agent (Milestone 5, increment 1).
//!
//! This module computes *what* would change in an OpenCode configuration if the
//! canonical registry were synchronised into it. It is deliberately pure: it
//! reads [`umr_core::Registry`] and an [`OpencodeConfig`], and returns a list of
//! [`SyncChange`]s. It never touches the filesystem, never mutates the registry,
//! and never mutates the config.
//!
//! The public surface is intentionally small so that later increments can build
//! the *apply* half on top of these exact planning functions.

use std::collections::HashMap;

use crate::opencode::{OpencodeConfig, OpencodeProvider};
use crate::types::{Ownership, SyncChange, SyncChangeKind, SyncPlan};
use umr_core::{Authentication, Registry, SecretStore};

/// A registry provider normalised for the OpenCode wire format.
#[derive(Debug, Clone, PartialEq)]
pub struct DesiredProvider {
    /// The registry provider id (the map key).
    pub key: String,
    /// Human-readable display name, if the provider has one.
    pub display_name: Option<String>,
    /// Wire protocol string (e.g. `"anthropic-messages"`), if known.
    pub protocol: Option<String>,
    /// Base URL of the provider endpoint (includes any `/v1` prefix).
    pub base_url: String,
    /// How the credential should be rendered in the agent file.
    pub credential: DesiredCredential,
}

/// How a credential should be rendered in the agent file.
#[derive(Debug, Clone, PartialEq)]
pub enum DesiredCredential {
    /// No credential (provider auth is `None`).
    None,
    /// Literal secret value. In increment 1 this is only produced when a caller
    /// opts in; the registry maps to `EnvRef`/`NeedsResolution` by default
    /// because it stores references, never values.
    Literal(String),
    /// `${VAR}` environment reference. `VAR` is the env var name.
    EnvRef(String),
    /// UMR holds the secret elsewhere and cannot write it. The argument is a
    /// human label describing where it lives.
    NeedsResolution(String),
}

/// Registry → OpenCode desired-provider projection. Pure, deterministic.
///
/// Iterates `registry.providers` (a `BTreeMap`) in stable key order, so the
/// returned vector is order-stable.
pub fn registry_to_desired_providers(registry: &Registry) -> Vec<DesiredProvider> {
    registry
        .providers
        .iter()
        .map(|(id, provider)| DesiredProvider {
            key: id.clone(),
            display_name: Some(provider.name.clone()),
            protocol: Some(provider.protocol.to_string()),
            base_url: provider.base_url.clone(),
            credential: desired_credential(&provider.authentication),
        })
        .collect()
}

/// Registry `Authentication` → [`DesiredCredential`]. Pure.
///
/// Never produces `DesiredCredential::Literal` from the registry: the registry
/// stores *references*, not values.
fn desired_credential(auth: &Authentication) -> DesiredCredential {
    match auth {
        Authentication::None => DesiredCredential::None,
        Authentication::Bearer { secret_ref } | Authentication::Basic { secret_ref } => {
            match secret_ref.store {
                SecretStore::Environment => DesiredCredential::EnvRef(secret_ref.key.clone()),
                SecretStore::Keychain => {
                    DesiredCredential::NeedsResolution(format!("keychain:{}", secret_ref.key))
                }
                SecretStore::ExternalHelper => {
                    DesiredCredential::NeedsResolution(secret_ref.key.clone())
                }
            }
        }
        Authentication::Other(_) => DesiredCredential::NeedsResolution("other".to_string()),
    }
}

/// The OpenCode diff. Pure. Returns only `Create`/`Update` for increment 1 (no
/// deletes). Each change carries the caller-supplied `ownership`.
pub fn plan_opencode_changes(
    desired: &[DesiredProvider],
    config: &OpencodeConfig,
    ownership: Ownership,
) -> Vec<SyncChange> {
    // Index the current config providers by id for O(1) lookup.
    let mut by_id: HashMap<&str, &OpencodeProvider> = HashMap::new();
    for provider in &config.providers {
        by_id.insert(provider.id.as_str(), provider);
    }

    let mut changes = Vec::with_capacity(desired.len());

    for d in desired {
        match by_id.get(d.key.as_str()) {
            // Missing in the config: the provider must be created.
            None => {
                changes.push(SyncChange {
                    kind: SyncChangeKind::Create,
                    target: d.key.clone(),
                    description: format!("create provider '{}'", d.key),
                    ownership,
                });
            }
            // Present: compare the resolved wire fields and emit an Update on
            // any mismatch (deriving the field list from *which* differ keeps
            // descriptions stable across runs).
            Some(current) => {
                let mut fields: Vec<&str> = Vec::new();
                if current.display_name.as_deref() != d.display_name.as_deref() {
                    fields.push("name");
                }
                if current.protocol.as_deref() != d.protocol.as_deref() {
                    fields.push("protocol");
                }
                if current.api_base.as_deref() != Some(d.base_url.as_str()) {
                    fields.push("api_base");
                }
                if config_api_key_wire(&current.api_key) != credential_wire(&d.credential) {
                    fields.push("credential");
                }

                if !fields.is_empty() {
                    changes.push(SyncChange {
                        kind: SyncChangeKind::Update,
                        target: d.key.clone(),
                        description: format!("update provider '{}': {}", d.key, fields.join(", ")),
                        ownership,
                    });
                }
            }
        }
    }

    changes
}

/// Convenience: project the registry and diff in one call.
pub fn plan_opencode_sync(
    registry: &Registry,
    config: &OpencodeConfig,
    ownership: Ownership,
) -> Vec<SyncChange> {
    plan_opencode_changes(&registry_to_desired_providers(registry), config, ownership)
}

/// The credential wire string used for comparison, for a [`DesiredCredential`].
///
/// * `None` → `""`
/// * `EnvRef(v)` → `"${v}"`
/// * `NeedsResolution(_)` → `"<needs-resolution>"`
/// * `Literal(v)` → `v`
fn credential_wire(credential: &DesiredCredential) -> String {
    match credential {
        DesiredCredential::None => String::new(),
        DesiredCredential::Literal(v) => v.clone(),
        DesiredCredential::EnvRef(v) => format!("${{{}}}", v),
        DesiredCredential::NeedsResolution(_) => "<needs-resolution>".to_string(),
    }
}

/// The credential wire string for an OpenCode provider's `api_key`.
///
/// An absent (or empty) key renders as `""`, matching `DesiredCredential::None`.
fn config_api_key_wire(api_key: &Option<String>) -> String {
    match api_key {
        Some(v) if !v.is_empty() => v.clone(),
        _ => String::new(),
    }
}

/// Outcome of routing a single credential for sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoutingOutcome {
    /// Safe to write (no action needed / value can be rendered).
    Appliable,
    /// Blocked — must be surfaced as a conflict. Arg is a human label.
    Conflict(String),
    /// Non-blocking caveat — surfaced as a warning. Arg is a human note.
    Warning(String),
}

/// Route a desired credential against how it will be stored.
/// `store` is `"environment"`, `"keychain"`, `"external_helper"` or `"other"`.
pub fn route_credential(credential: &DesiredCredential, store: &str) -> RoutingOutcome {
    match credential {
        DesiredCredential::NeedsResolution(_) => RoutingOutcome::Conflict(format!(
            "credential is {store}-backed and cannot be written"
        )),
        DesiredCredential::EnvRef(_) => RoutingOutcome::Appliable,
        DesiredCredential::Literal(_) => RoutingOutcome::Appliable,
        DesiredCredential::None => RoutingOutcome::Appliable,
    }
}

/// Classify each planned change into conflicts / warnings / auto-appliable,
/// based on the supplied default `ownership`. Pure; no I/O.
pub fn plan_sync_plan(changes: &[SyncChange], ownership: Ownership) -> SyncPlan {
    let mut conflicts = Vec::new();
    let mut warnings = Vec::new();

    for change in changes {
        // The caller-supplied `ownership` acts as the default for changes whose
        // own ownership is uncertain (`Unknown`); otherwise the change's own
        // ownership wins.
        let effective = if change.ownership == Ownership::Unknown {
            ownership
        } else {
            change.ownership
        };
        let blocked = match effective {
            Ownership::UmrManaged => false,
            Ownership::Shared => false,
            Ownership::UserManaged | Ownership::Unknown => true,
        };
        let is_delete = change.kind == SyncChangeKind::Delete;

        if blocked || is_delete {
            conflicts.push(format!(
                "{:?} '{}' is {:?} and requires manual resolution",
                change.kind, change.target, effective
            ));
        } else if effective == Ownership::Shared {
            warnings.push(format!(
                "updating '{}' may override user-owned fields",
                change.target
            ));
        }
    }

    SyncPlan {
        changes: changes.to_vec(),
        conflicts,
        warnings,
    }
}

#[cfg(test)]
mod inc4_tests {
    use super::{plan_sync_plan, route_credential, DesiredCredential, RoutingOutcome};
    use crate::types::{Ownership, SyncChange, SyncChangeKind, SyncPlan};

    fn change(kind: SyncChangeKind, target: &str, ownership: Ownership) -> SyncChange {
        SyncChange {
            kind,
            target: target.into(),
            description: String::new(),
            ownership,
        }
    }

    #[test]
    fn empty_plan_is_autoppliable() {
        let p = SyncPlan::default();
        assert!(p.is_autoppliable());
    }

    #[test]
    fn delete_makes_plan_not_autoppliable() {
        let changes = vec![change(SyncChangeKind::Delete, "x", Ownership::UmrManaged)];
        let p = plan_sync_plan(&changes, Ownership::UmrManaged);
        assert!(!p.is_autoppliable());
        assert_eq!(p.conflicts.len(), 1);
    }

    #[test]
    fn umr_managed_change_is_appliable() {
        let changes = vec![change(SyncChangeKind::Update, "x", Ownership::UmrManaged)];
        let p = plan_sync_plan(&changes, Ownership::UmrManaged);
        assert!(p.is_autoppliable());
        assert!(p.conflicts.is_empty());
        assert!(p.warnings.is_empty());
    }

    #[test]
    fn shared_change_warns() {
        let changes = vec![change(SyncChangeKind::Update, "x", Ownership::Shared)];
        let p = plan_sync_plan(&changes, Ownership::Shared);
        assert_eq!(p.warnings.len(), 1);
        assert!(p.conflicts.is_empty());
    }

    #[test]
    fn user_managed_and_unknown_conflict() {
        for o in [Ownership::UserManaged, Ownership::Unknown] {
            let changes = vec![change(SyncChangeKind::Update, "x", o)];
            let p = plan_sync_plan(&changes, o);
            assert_eq!(p.conflicts.len(), 1, "ownership {:?} should conflict", o);
        }
    }

    #[test]
    fn delete_conflicts_even_under_umr_managed() {
        let changes = vec![change(SyncChangeKind::Delete, "x", Ownership::UmrManaged)];
        let p = plan_sync_plan(&changes, Ownership::UmrManaged);
        assert_eq!(p.conflicts.len(), 1);
    }

    #[test]
    fn route_credential_needs_resolution_conflicts() {
        let c = DesiredCredential::NeedsResolution("keychain:foo".into());
        assert!(matches!(
            route_credential(&c, "keychain"),
            RoutingOutcome::Conflict(_)
        ));
    }

    #[test]
    fn route_credential_env_literal_none_appliable() {
        for c in [
            DesiredCredential::EnvRef("V".into()),
            DesiredCredential::Literal("k".into()),
            DesiredCredential::None,
        ] {
            assert_eq!(
                route_credential(&c, "environment"),
                RoutingOutcome::Appliable
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::opencode::parse_opencode_config;
    use umr_core::{ProtocolId, Provider, SecretRef};

    /// An empty registry produces no changes against an empty config.
    #[test]
    fn empty_registry_no_changes() {
        let registry = Registry::new();
        let config = OpencodeConfig::default();
        let changes = plan_opencode_sync(&registry, &config, Ownership::UmrManaged);
        assert!(changes.is_empty());
    }

    /// A single hosted provider with an environment credential against an
    /// empty config produces exactly one `Create`.
    #[test]
    fn single_provider_create() {
        let mut registry = Registry::new();
        registry.providers.insert(
            "openrouter".into(),
            Provider::hosted(
                "OpenRouter",
                ProtocolId::openai_chat(),
                "https://openrouter.ai/api/v1",
                Authentication::Bearer {
                    secret_ref: SecretRef::new(SecretStore::Environment, "OPENROUTER_API_KEY"),
                },
            ),
        );
        let changes =
            plan_opencode_sync(&registry, &OpencodeConfig::default(), Ownership::UmrManaged);
        assert_eq!(changes.len(), 1);
        let change = &changes[0];
        assert_eq!(change.kind, SyncChangeKind::Create);
        assert_eq!(change.target, "openrouter");
        assert_eq!(change.ownership, Ownership::UmrManaged);
    }

    /// A provider whose config already mirrors the desired projection yields
    /// no changes.
    #[test]
    fn matching_provider_no_change() {
        let mut registry = Registry::new();
        registry.providers.insert(
            "openrouter".into(),
            Provider::hosted(
                "OpenRouter",
                ProtocolId::openai_chat(),
                "https://openrouter.ai/api/v1",
                Authentication::Bearer {
                    secret_ref: SecretRef::new(SecretStore::Environment, "OPENROUTER_API_KEY"),
                },
            ),
        );

        let config_text = r#"{"providers":[{
            "id": "openrouter",
            "display_name": "OpenRouter",
            "protocol": "openai-chat-completions",
            "api_base": "https://openrouter.ai/api/v1",
            "api_key": "${OPENROUTER_API_KEY}"
        }]}"#;
        let config = parse_opencode_config(config_text).expect("parse fixture");

        let changes = plan_opencode_sync(&registry, &config, Ownership::UmrManaged);
        assert!(changes.is_empty());
    }

    /// A differing `base_url` produces one `Update` mentioning `api_base`.
    #[test]
    fn update_detects_field_diff() {
        let mut registry = Registry::new();
        registry.providers.insert(
            "openrouter".into(),
            Provider::hosted(
                "OpenRouter",
                ProtocolId::openai_chat(),
                "https://openrouter.ai/api/v2",
                Authentication::None,
            ),
        );

        let config_text = r#"{"providers":[{
            "id": "openrouter",
            "display_name": "OpenRouter",
            "protocol": "openai-chat-completions",
            "api_base": "https://openrouter.ai/api/v1"
        }]}"#;
        let config = parse_opencode_config(config_text).expect("parse fixture");

        let changes = plan_opencode_sync(&registry, &config, Ownership::UmrManaged);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, SyncChangeKind::Update);
        assert!(changes[0].description.contains("api_base"));
    }

    /// `SecretStore::Environment` projects to `EnvRef`, and a config carrying
    /// the matching `${VAR}` produces no credential change.
    #[test]
    fn credential_env_ref_roundtrip() {
        let mut registry = Registry::new();
        registry.providers.insert(
            "openrouter".into(),
            Provider::hosted(
                "OpenRouter",
                ProtocolId::openai_chat(),
                "https://openrouter.ai/api/v1",
                Authentication::Bearer {
                    secret_ref: SecretRef::new(SecretStore::Environment, "OPENROUTER_API_KEY"),
                },
            ),
        );

        let desired = registry_to_desired_providers(&registry);
        assert_eq!(desired.len(), 1);
        assert_eq!(
            desired[0].credential,
            DesiredCredential::EnvRef("OPENROUTER_API_KEY".to_string())
        );

        // A config that already references the same env var: no change.
        let config_text = r#"{"providers":[{
            "id": "openrouter",
            "display_name": "OpenRouter",
            "protocol": "openai-chat-completions",
            "api_base": "https://openrouter.ai/api/v1",
            "api_key": "${OPENROUTER_API_KEY}"
        }]}"#;
        let config = parse_opencode_config(config_text).expect("parse fixture");
        let changes = plan_opencode_sync(&registry, &config, Ownership::UmrManaged);
        assert!(changes.is_empty());
    }

    /// `SecretStore::Keychain` projects to `NeedsResolution`; a config carrying
    /// that provider yields an `Update` whose description mentions the
    /// credential.
    #[test]
    fn keychain_credential_needs_resolution() {
        let mut registry = Registry::new();
        registry.providers.insert(
            "openrouter".into(),
            Provider::hosted(
                "OpenRouter",
                ProtocolId::openai_chat(),
                "https://openrouter.ai/api/v1",
                Authentication::Bearer {
                    secret_ref: SecretRef::keychain("openrouter"),
                },
            ),
        );

        let desired = registry_to_desired_providers(&registry);
        assert!(matches!(
            desired[0].credential,
            DesiredCredential::NeedsResolution(ref s) if s.contains("keychain")
        ));

        // Config already has a credential literal: the wire strings differ, so
        // an Update is emitted with a credential field in its description.
        let config_text = r#"{"providers":[{
            "id": "openrouter",
            "display_name": "OpenRouter",
            "protocol": "openai-chat-completions",
            "api_base": "https://openrouter.ai/api/v1",
            "api_key": "sk-literal"
        }]}"#;
        let config = parse_opencode_config(config_text).expect("parse fixture");
        let changes = plan_opencode_sync(&registry, &config, Ownership::UmrManaged);
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, SyncChangeKind::Update);
        assert!(changes[0].description.contains("credential"));
    }

    /// `Authentication::None` projects to `DesiredCredential::None`, and a
    /// config without an `api_key` for that provider produces no credential
    /// change.
    #[test]
    fn none_auth_no_credential() {
        let mut registry = Registry::new();
        registry.providers.insert(
            "local".into(),
            Provider::hosted(
                "Local",
                ProtocolId::openai_chat(),
                "http://localhost:8080/v1",
                Authentication::None,
            ),
        );

        let desired = registry_to_desired_providers(&registry);
        assert_eq!(desired[0].credential, DesiredCredential::None);

        let config_text = r#"{"providers":[{
            "id": "local",
            "display_name": "Local",
            "protocol": "openai-chat-completions",
            "api_base": "http://localhost:8080/v1"
        }]}"#;
        let config = parse_opencode_config(config_text).expect("parse fixture");
        let changes = plan_opencode_sync(&registry, &config, Ownership::UmrManaged);
        assert!(changes.is_empty());
    }

    /// The `name` alias resolves to `display_name` at parse time, so a config
    /// using `name` with the same value produces no change.
    #[test]
    fn display_name_alias_matches() {
        let mut registry = Registry::new();
        registry.providers.insert(
            "openrouter".into(),
            Provider::hosted(
                "OpenRouter Gateway",
                ProtocolId::openai_chat(),
                "https://openrouter.ai/api/v1",
                Authentication::None,
            ),
        );

        let config_text = r#"{"providers":[{
            "id": "openrouter",
            "name": "OpenRouter Gateway",
            "protocol": "openai-chat-completions",
            "api_base": "https://openrouter.ai/api/v1"
        }]}"#;
        let config = parse_opencode_config(config_text).expect("parse fixture");
        let changes = plan_opencode_sync(&registry, &config, Ownership::UmrManaged);
        assert!(changes.is_empty());
    }

    /// The `ownership` argument propagates to every planned change.
    #[test]
    fn ownership_is_propagated() {
        let mut registry = Registry::new();
        registry.providers.insert(
            "openrouter".into(),
            Provider::hosted(
                "OpenRouter",
                ProtocolId::openai_chat(),
                "https://openrouter.ai/api/v1",
                Authentication::Bearer {
                    secret_ref: SecretRef::new(SecretStore::Environment, "OPENROUTER_API_KEY"),
                },
            ),
        );

        let changes = plan_opencode_sync(
            &registry,
            &OpencodeConfig::default(),
            Ownership::UserManaged,
        );
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].ownership, Ownership::UserManaged);
    }

    /// `ProtocolId::anthropic_messages()` carries `"anthropic-messages"` as the
    /// desired protocol, matching an equally-coded config.
    #[test]
    fn protocol_string_carried_through() {
        let mut registry = Registry::new();
        registry.providers.insert(
            "anthropic".into(),
            Provider::hosted(
                "Anthropic",
                ProtocolId::anthropic_messages(),
                "https://api.anthropic.com",
                Authentication::Bearer {
                    secret_ref: SecretRef::new(SecretStore::Environment, "ANTHROPIC_API_KEY"),
                },
            ),
        );

        let desired = registry_to_desired_providers(&registry);
        assert_eq!(desired[0].protocol.as_deref(), Some("anthropic-messages"));

        let config_text = r#"{"providers":[{
            "id": "anthropic",
            "display_name": "Anthropic",
            "protocol": "anthropic-messages",
            "api_base": "https://api.anthropic.com",
            "api_key": "${ANTHROPIC_API_KEY}"
        }]}"#;
        let config = parse_opencode_config(config_text).expect("parse fixture");
        let changes = plan_opencode_sync(&registry, &config, Ownership::UmrManaged);
        assert!(changes.is_empty());
    }

    /// Output order is stable across two calls (cheap insurance for the
    /// `BTreeMap` ordering).
    #[test]
    fn plan_opencode_changes_is_deterministic() {
        let build_registry = || {
            let mut r = Registry::new();
            r.providers.insert(
                "b".into(),
                Provider::hosted(
                    "B",
                    ProtocolId::openai_chat(),
                    "https://example.com/b",
                    Authentication::None,
                ),
            );
            r.providers.insert(
                "a".into(),
                Provider::hosted(
                    "A",
                    ProtocolId::openai_chat(),
                    "https://example.com/a",
                    Authentication::None,
                ),
            );
            r
        };

        let a = plan_opencode_sync(
            &build_registry(),
            &OpencodeConfig::default(),
            Ownership::UmrManaged,
        );
        let b = plan_opencode_sync(
            &build_registry(),
            &OpencodeConfig::default(),
            Ownership::UmrManaged,
        );
        assert_eq!(a, b);
        // Insertion order is not preserved (BTreeMap sorts keys), so the first
        // target is the alphabetically-first id, "a".
        assert_eq!(a[0].target, "a");
    }
}
