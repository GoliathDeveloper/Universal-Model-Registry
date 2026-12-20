//! Model catalogue helpers for UMR.
//!
//! Re-exports the core domain types and adds construction helpers plus sample
//! data. Sample data intentionally contains **no** credentials (spec §23).

pub mod sample;

pub use umr_core::deployment::{Capabilities, Deployment, Limits, Pricing};
pub use umr_core::model::{MetadataSource, Modality, Model};
pub use umr_core::profile::Profile;
pub use umr_core::protocol::ProtocolId;
pub use umr_core::provider::{Authentication, Provider, ProviderKind};
pub use umr_core::registry::{Registry, RegistrySettings};
pub use umr_core::secret::{SecretRef, SecretStore};
pub use umr_core::tristate::TriState;
