//! Adapter capability descriptors (spec §11.2).

use serde::{Deserialize, Serialize};

/// A single sync capability an adapter may or may not support.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityFlag {
    DetectInstallation,
    InspectConfig,
    ImportProviders,
    ImportModels,
    ImportCredentials,
    SyncProviders,
    SyncModels,
    SyncCredentials,
    SyncProfiles,
    SyncContextLimits,
    SyncGenerationParams,
    SyncCustomHeaders,
    SupportMultipleProviders,
    SupportAliases,
}

/// The settings an adapter can read and write.
///
/// UMR uses this to decide what to attempt and to report unsupported settings
/// rather than silently dropping them (spec §11.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AdapterCapabilities {
    pub detect_installation: bool,
    pub inspect_config: bool,
    pub import_providers: bool,
    pub import_models: bool,
    pub import_credentials: bool,
    pub sync_providers: bool,
    pub sync_models: bool,
    pub sync_credentials: bool,
    pub sync_profiles: bool,
    pub sync_context_limits: bool,
    pub sync_generation_params: bool,
    pub sync_custom_headers: bool,
    pub support_multiple_providers: bool,
    pub support_aliases: bool,
}

impl AdapterCapabilities {
    /// Which of [`CapabilityFlag`] are enabled for this adapter.
    pub fn enabled_flags(&self) -> Vec<CapabilityFlag> {
        let mut flags = Vec::new();
        macro_rules! push {
            ($enabled:expr, $flag:expr) => {
                if $enabled {
                    flags.push($flag);
                }
            };
        }
        push!(self.detect_installation, CapabilityFlag::DetectInstallation);
        push!(self.inspect_config, CapabilityFlag::InspectConfig);
        push!(self.import_providers, CapabilityFlag::ImportProviders);
        push!(self.import_models, CapabilityFlag::ImportModels);
        push!(self.import_credentials, CapabilityFlag::ImportCredentials);
        push!(self.sync_providers, CapabilityFlag::SyncProviders);
        push!(self.sync_models, CapabilityFlag::SyncModels);
        push!(self.sync_credentials, CapabilityFlag::SyncCredentials);
        push!(self.sync_profiles, CapabilityFlag::SyncProfiles);
        push!(self.sync_context_limits, CapabilityFlag::SyncContextLimits);
        push!(
            self.sync_generation_params,
            CapabilityFlag::SyncGenerationParams
        );
        push!(self.sync_custom_headers, CapabilityFlag::SyncCustomHeaders);
        push!(
            self.support_multiple_providers,
            CapabilityFlag::SupportMultipleProviders
        );
        push!(self.support_aliases, CapabilityFlag::SupportAliases);
        flags
    }

    /// Count of enabled flags (for reporting/tests).
    pub fn enabled_count(&self) -> usize {
        self.enabled_flags().len()
    }
}
