//! Universal Model Registry — core domain types.
//!
//! This crate holds the shared, framework-agnostic domain model described in the
//! UMR Technical Specification (§6, §7). It is intentionally free of any I/O,
//! so that the desktop app, CLI and (future) background service all share one
//! definition of a provider, model, deployment, profile and agent.
//!
//! The canonical on-disk representation is JSONC; the serde types here are the
//! single source of truth and are validated against `schemas/registry.schema.json`.

pub mod agent;
pub mod deployment;
pub mod error;
pub mod model;
pub mod profile;
pub mod protocol;
pub mod provider;
pub mod registry;
pub mod secret;
pub mod tristate;

pub use agent::Agent;
pub use deployment::{Capabilities, Deployment, Limits, Pricing};
pub use error::{Error, Result};
pub use model::{MetadataSource, Modality, Model};
pub use profile::{Generation, Profile};
pub use protocol::ProtocolId;
pub use provider::{Authentication, Provider, ProviderKind};
pub use registry::{DefaultGeneration, Registry, RegistrySettings, UsageSettings, LOG_LEVELS};
pub use secret::{SecretRef, SecretStore};
pub use tristate::TriState;
