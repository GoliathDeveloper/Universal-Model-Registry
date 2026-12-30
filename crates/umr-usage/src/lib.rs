//! Provider-agnostic usage telemetry core (Inc-1).
//!
//! Holds the canonical nullable-rich [`event::UsageEvent`] ledger types, the
//! companion capability/adapter contract, cross-cutting money/cost rules,
//! idempotent ingestion helpers, the [`store::UsageStore`] trait, retention and
//! the (Inc-6) analytics surface.
//!
//! No I/O, no async runtime, and no secret/prompt content is ever stored by
//! these types: raw metadata is sanitised through an allow-list before it can
//! reach a store.
//!
//! OpenRouter support is exposed through [`openrouter`] (persistence DTOs,
//! `OpenRouterStore` contract and the synchronous OR-3..OR-6 service modules:
//! generation backfill, `/activity` importer, credits/purchases, reconciliation
//! report engine, connection lifecycle and guarded analytics helper) plus
//! [`billing::openrouter`] (typed API client, DTOs and credential resolver).
//! Everything is re-exported under `umr_usage::openrouter::*` for the API/CLI/UI
//! layers; no async runtime or extra crate dependency is introduced.

pub mod adapter;
pub mod analytics;
pub mod billing;
pub mod capability;
pub mod compat;
pub mod cost;
pub mod event;
pub mod fx;
pub mod health;
pub mod ingest;
pub mod money;
pub mod openrouter;
pub mod retention;
pub mod store;

use thiserror::Error;

pub use billing::{BillingError, BillingHttp, BillingHttpResponse, ReqwestBillingHttp};

/// Errors produced by usage parsing, validation, ingestion and adapters.
#[derive(Debug, Error, Clone, PartialEq)]
pub enum UsageError {
    /// Input failed validation (malformed event, bad timestamp, batch too big).
    #[error("validation error: {0}")]
    Validation(String),
    /// Source text/bytes could not be parsed.
    #[error("parse error: {0}")]
    Parse(String),
    /// Capability or operation is not supported by this adapter/implementation.
    #[error("unsupported: {0}")]
    Unsupported(String),
    /// Credential/auth failure (never contains credential material).
    #[error("authentication error: {0}")]
    Auth(String),
    /// Storage error.
    #[error("store error: {0}")]
    Store(String),
    /// I/O error.
    #[error("io error: {0}")]
    Io(String),
    /// Feature is planned for a later increment.
    #[error("not implemented: {0}")]
    NotImplemented(String),
}
