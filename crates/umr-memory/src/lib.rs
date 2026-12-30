//! Stage 1 ArcadeDB HTTP integration for UMR.
//!
//! This crate implements the infrastructure integration specified in
//! `UMR-ArcadeDB-Integration.md` v1.1:
//!
//! * blocking HTTP client + config/SecretRef resolution (`client`)
//! * explicit status probes (`status`)
//! * idempotent schema bootstrap/migrations + trusted source seeding (`schema`)
//! * JSONL/JSON trajectory import with idempotent SQL upserts (`import`)
//! * basic BM25 + provenance query (`query`)
//!
//! It never uses MCP; all traffic goes to ArcadeDB's HTTP API on loopback.

pub mod catalog;
pub mod client;
pub mod error;
pub mod import;
pub mod query;
pub mod schema;
pub mod sha256;
pub mod status;
pub mod util;

pub use client::ArcadedbClient;
pub use error::MemoryError;
pub use import::{import_paths, looks_unredacted_log, ImportOptions, ImportReport};
pub use query::{query_memory, QueryComponents, QueryResponse, QueryResultItem};
pub use schema::{migrate, MigrateReport, CURRENT_SCHEMA_VERSION};
pub use status::{check_status, Counts, StatusReport};
