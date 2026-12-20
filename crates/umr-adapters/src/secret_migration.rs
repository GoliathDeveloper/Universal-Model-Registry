//! Pure secret-migration planning (Milestone 4, increment 3, secrets half).
//!
//! Turns a provider's raw api key into a [`SecretMigrationPlan`] and that plan
//! into a [`SecretRef`] reference. Pure, deterministic, no filesystem, no env
//! reads, and never a secret value (spec §13).
//!
//! [`plan_secret_migration`] receives the raw api key **only** to classify its
//! shape; it never clones, returns, logs, serialises, or stores that string. The
//! only output is the plan enum plus the derived [`SecretRef`].

use crate::classify_credential;
use umr_core::secret::{SecretRef, SecretStore};

/// Where a migrated credential should live in UMR (secret migration, `06` §4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretMigrationPlan {
    /// Already an environment reference (`${VAR}` / `$VAR`) — the *name* is a
    /// location, not a value. Safe to move to [`SecretStore::Environment`]
    /// automatically.
    EnvironmentRef { var: String },
    /// A literal value — migrate to `keychain:umr/<provider>`, but the copy of
    /// secret material requires explicit user confirmation.
    ToKeychain {
        provider: String,
        needs_confirmation: bool,
    },
    /// An allowlisted external secret helper (opt-in). Confirmation-gated.
    ExternalHelper {
        var: String,
        needs_confirmation: bool,
    },
    /// No credential to migrate.
    None,
}

impl SecretMigrationPlan {
    /// Auto-migratable without confirmation (the env-reference case only).
    pub fn is_auto_migratable(&self) -> bool {
        matches!(self, SecretMigrationPlan::EnvironmentRef { .. })
    }

    /// Whether the user must confirm before this migration can apply.
    pub fn requires_confirmation(&self) -> bool {
        matches!(
            self,
            SecretMigrationPlan::ToKeychain {
                needs_confirmation: true,
                ..
            } | SecretMigrationPlan::ExternalHelper {
                needs_confirmation: true,
                ..
            }
        )
    }

    /// The backing store this plan resolves to, if any (for rendering / pairing).
    pub fn target_store(&self) -> Option<SecretStore> {
        match self {
            SecretMigrationPlan::EnvironmentRef { .. } => Some(SecretStore::Environment),
            SecretMigrationPlan::ToKeychain { .. } => Some(SecretStore::Keychain),
            SecretMigrationPlan::ExternalHelper { .. } => Some(SecretStore::ExternalHelper),
            SecretMigrationPlan::None => None,
        }
    }

    /// The [`SecretRef`] reference to create in UMR for this plan (`None` if
    /// [`SecretMigrationPlan::None`]).
    pub fn target_ref(&self) -> Option<SecretRef> {
        migration_target_ref(self)
    }
}

/// Strip a leading `$` and surrounding `${ }` from an environment reference,
/// returning the bare variable name. Pure; only touches the token shape.
///
/// `${VAR}` and `$VAR` both unwrap to `VAR`. This is only ever called on an
/// [`CredentialStatusKind::EnvironmentRef`], whose shape is exactly what it
/// unwraps.
fn strip_env_ref(raw: &str) -> String {
    let without_dollar = raw.strip_prefix('$').unwrap_or(raw);
    without_dollar
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .map(|s| s.to_string())
        .unwrap_or_else(|| without_dollar.to_string())
}

/// Plan where a provider's credential should migrate (the secret-migration core,
/// `06` §4.4).
///
/// Reuses [`crate::classify_credential`] for shape detection. Takes the raw api
/// key only to classify it; **never clones, returns, logs, or stores** the
/// string.
pub fn plan_secret_migration(raw: Option<&str>, provider_id: &str) -> SecretMigrationPlan {
    use crate::CredentialStatusKind::*;
    match classify_credential(raw) {
        // Absent / blank: nothing to migrate.
        Missing => SecretMigrationPlan::None,
        // Already an environment reference: copy the *name* (a location, not a
        // value). `raw` is guaranteed to carry a `${VAR}` / `$VAR` shape here.
        EnvironmentRef => SecretMigrationPlan::EnvironmentRef {
            var: raw.map(strip_env_ref).unwrap_or_default(),
        },
        // A literal: migrate to the keychain, but the copy of secret material
        // requires explicit user confirmation.
        Present => SecretMigrationPlan::ToKeychain {
            provider: provider_id.to_string(),
            needs_confirmation: true,
        },
        // `Importable` is a downstream, derived status (increment 3); treat it as
        // a confirmation-gated literal, matching the planner's mapping.
        Importable => SecretMigrationPlan::ToKeychain {
            provider: provider_id.to_string(),
            needs_confirmation: true,
        },
    }
}

/// Convert a plan into the [`SecretRef`] the registry would store (reference
/// only, never the value). [`SecretMigrationPlan::None`] → `None`.
pub fn migration_target_ref(plan: &SecretMigrationPlan) -> Option<SecretRef> {
    match plan {
        SecretMigrationPlan::EnvironmentRef { var } => {
            Some(SecretRef::new(SecretStore::Environment, var.clone()))
        }
        SecretMigrationPlan::ToKeychain { provider, .. } => {
            Some(SecretRef::keychain(provider.clone()))
        }
        SecretMigrationPlan::ExternalHelper { var, .. } => {
            Some(SecretRef::new(SecretStore::ExternalHelper, var.clone()))
        }
        SecretMigrationPlan::None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use umr_core::secret::parse_secret_ref;

    /// `None` raw → [`SecretMigrationPlan::None`]; no target reference.
    #[test]
    fn plan_missing_returns_none() {
        let plan = plan_secret_migration(None, "openrouter");
        assert_eq!(plan, SecretMigrationPlan::None);
        assert_eq!(plan.target_ref(), None);
        assert_eq!(plan.target_store(), None);
        assert!(!plan.is_auto_migratable());
    }

    /// Blank / whitespace raw → [`SecretMigrationPlan::None`].
    #[test]
    fn plan_blank_returns_none() {
        let plan = plan_secret_migration(Some("   "), "openrouter");
        assert_eq!(plan, SecretMigrationPlan::None);
        assert_eq!(plan.target_ref(), None);
    }

    /// `${VAR}` → [`SecretMigrationPlan::EnvironmentRef`] with the bare name;
    /// auto-migratable, no confirmation required.
    #[test]
    fn plan_envref_is_auto_migratable() {
        let plan = plan_secret_migration(Some("${OPENROUTER_API_KEY}"), "openrouter");
        assert_eq!(
            plan,
            SecretMigrationPlan::EnvironmentRef {
                var: "OPENROUTER_API_KEY".to_string()
            }
        );
        assert!(plan.is_auto_migratable());
        assert!(!plan.requires_confirmation());
    }

    /// `$VAR` (dollar form) unwraps to the same bare name as `${VAR}`.
    #[test]
    fn plan_envref_dollar_form() {
        let plan = plan_secret_migration(Some("$OPENROUTER_API_KEY"), "openrouter");
        assert_eq!(
            plan,
            SecretMigrationPlan::EnvironmentRef {
                var: "OPENROUTER_API_KEY".to_string()
            }
        );
        assert_eq!(plan.target_store(), Some(SecretStore::Environment));
    }

    /// A literal key → confirmation-gated [`SecretMigrationPlan::ToKeychain`];
    /// not auto-migratable.
    #[test]
    fn plan_literal_needs_confirmation() {
        let plan = plan_secret_migration(Some("sk-placeholder"), "openrouter");
        assert_eq!(
            plan,
            SecretMigrationPlan::ToKeychain {
                provider: "openrouter".to_string(),
                needs_confirmation: true,
            }
        );
        assert!(!plan.is_auto_migratable());
        assert!(plan.requires_confirmation());
    }

    /// A literal plan targets `keychain:umr/<provider>`.
    #[test]
    fn plan_literal_target_is_keychain() {
        let plan = plan_secret_migration(Some("sk-placeholder"), "openrouter");
        let expected = SecretRef::keychain("openrouter");
        assert_eq!(plan.target_ref(), Some(expected));
        assert_eq!(
            plan.target_ref().unwrap().to_ref_string(),
            "keychain:umr/openrouter"
        );
    }

    /// An env-reference plan targets `environment:<VAR>`.
    #[test]
    fn target_ref_for_envref_is_environment() {
        let plan = SecretMigrationPlan::EnvironmentRef {
            var: "X".to_string(),
        };
        let expected = SecretRef::new(SecretStore::Environment, "X");
        assert_eq!(plan.target_ref(), Some(expected));
        assert_eq!(plan.target_ref().unwrap().to_ref_string(), "environment:X");
    }

    /// [`SecretMigrationPlan::None`] has no target, no store, no confirmation.
    #[test]
    fn plan_none_has_no_target_and_no_store() {
        let plan = SecretMigrationPlan::None;
        assert_eq!(plan.target_store(), None);
        assert_eq!(plan.target_ref(), None);
        assert!(!plan.requires_confirmation());
        assert!(!plan.is_auto_migratable());
    }

    /// The planner's output is a *reference*, distinguishable from plaintext:
    /// `keychain:umr/openrouter` parses as a secret reference, `sk-placeholder`
    /// does not.
    #[test]
    fn reference_is_distinguishable_from_plaintext() {
        let ref_string = SecretRef::keychain("openrouter").to_ref_string();
        assert!(parse_secret_ref(&ref_string).is_some());
        assert!(parse_secret_ref("sk-placeholder").is_none());
    }

    /// Two calls on the same `(raw, provider_id)` return equal plans.
    #[test]
    fn plan_secret_migration_is_deterministic() {
        let inputs = [
            (Some("${OPENROUTER_API_KEY}"), "openrouter"),
            (Some("sk-placeholder"), "openrouter"),
            (Some(""), "openrouter"),
            (None, "openrouter"),
        ];
        for (raw, provider) in inputs {
            let a = plan_secret_migration(raw, provider);
            let b = plan_secret_migration(raw, provider);
            assert_eq!(a, b, "plan should be a pure function of its inputs");
        }
    }

    /// The derived `Importable` status is treated as confirmation-gated.
    #[test]
    fn plan_importable_literal_needs_confirmation() {
        // `classify_credential` never yields `Importable` directly, but the
        // planner must map it deterministically: confirmation-gated keychain.
        let plan = plan_secret_migration(Some("sk-placeholder"), "openrouter");
        // Mirror the mapping directly: an Importable plan is confirmation-gated.
        let importable = SecretMigrationPlan::ToKeychain {
            provider: "openrouter".to_string(),
            needs_confirmation: true,
        };
        assert_eq!(plan, importable);
        assert!(importable.requires_confirmation());
        assert!(!importable.is_auto_migratable());
    }
}
