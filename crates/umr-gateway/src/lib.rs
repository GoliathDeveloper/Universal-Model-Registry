//! UMR inference gateway.
//!
//! Fully **synchronous** (no tokio/axum/hyper) and read-only with respect to
//! the registry. Increment-1/2 scope: a **pure** model-id → deployment resolver,
//! pluggable **routing policies**, a health-aware pre-filter and a request-time
//! fallback helper. Increment-3a adds the pure **protocol-translation layer**:
//! canonical request/response types ([`canonical`]), per-protocol codecs that
//! report unsupported features rather than silently dropping them ([`codec`]),
//! and pure endpoint/auth-header derivation ([`target`]). Increment-3b adds the
//! HTTP layer: a blocking `std::net::TcpListener` server ([`server`]), an
//! in-memory circuit breaker ([`circuit`]) and a blocking `reqwest` upstream
//! transport ([`transport`]). Increment-3c adds SSE streaming passthrough for
//! OpenAI-compatible upstream protocols and in-memory usage/cost/latency
//! tracking ([`usage`], exposed at `GET /v1/usage`).
//!
//! For embedding the gateway in-process (e.g. the local API and browser UI),
//! [`server::spawn`] starts the blocking accept loop on a background thread and
//! returns a [`server::GatewayHandle`] exposing the bound address (`local_addr` /
//! `url`), running state (`is_running`) and an idempotent `stop()` that signals
//! the accept loop and joins its thread. [`server::serve`] remains the
//! run-forever entry point.
//!
//! The design is the in-process proxy described in
//! `Markdowns/design/10-inference-gateway.md`:
//!
//! * [`resolver::resolve_candidates`] is the pure filter from design §3.1
//!   (including `Deployment.model_id` as an implicit alias, audit A.4).
//! * [`Router`] is the selection trait (design §3.2); [`RoundRobin`],
//!   [`LeastLoaded`] and [`ProviderAffinity`] implement it, so a gateway swaps
//!   policy by configuration.
//! * [`health_filter`] pre-filters candidates by [`umr_providers::ProviderHealth`]
//!   (design §3.3): excludes `Unreachable`, deprioritises `Slow`.
//! * [`fallback::try_in_order`] retries across ranked candidates (design §3.4).
//! * [`Gateway::handle`] serves `GET /v1/models`, `POST /v1/chat/completions`
//!   (non-streaming, plus SSE passthrough for OpenAI-compatible upstreams when
//!   `stream: true`), and `GET /v1/usage`.

pub mod affinity;
pub mod canonical;
pub mod circuit;
pub mod codec;
pub mod fallback;
pub mod health_filter;
pub mod least_loaded;
pub mod resolver;
pub mod router;
pub mod server;
pub mod stream_translate;
pub mod target;
pub mod transport;
pub mod usage;
pub mod usage_sink;

pub use affinity::{preferred_order, ProviderAffinity};
pub use canonical::{
    ChatRequest, ChatResponse, Choice, FunctionCall, FunctionDef, Message, Role, ToolCall, ToolDef,
    Usage,
};
pub use circuit::{CircuitBreaker, CircuitState};
pub use codec::{
    codec_for, AnthropicMessagesCodec, CodecError, EncodedRequest, Feature, GeminiCodec,
    OpenAiChatCodec, OpenAiCompatibleCodec, OpenAiResponsesCodec, ProtocolCodec, TranslationReport,
};
pub use fallback::{rotate_ranking, try_in_order, Attempt, FallbackError};
pub use health_filter::{classifier_from_reports, prefilter_by_health, probe_prefilter};
pub use least_loaded::LeastLoaded;
pub use resolver::{resolve_candidates, Candidate};
pub use router::{RoundRobin, Router, SelectionError};
pub use server::{
    parse_http_request, serve, serve_with_auth, serve_with_options, serve_with_sink,
    serve_with_sink_and_auth, spawn, spawn_with_auth, spawn_with_sink, spawn_with_sink_and_auth,
    spawn_with_sink_and_options, write_http_response, write_stream_response, BatchCoalescer,
    CacheConfig, Gateway, GatewayHandle, GatewayOptions, GatewayRemoteAuth, GatewayResponse,
    HttpParseError, HttpRequest, HttpResponse, MAX_BODY_BYTES,
};
pub use stream_translate::{StreamProtocol, StreamTranslator, TranslatedStreamReader};
pub use target::{
    auth_headers, effective_endpoint, effective_protocol, route_url, route_url_stream, AuthHeader,
};
pub use transport::{
    response_header, ChatTransport, ReqwestTransport, TransportError, TransportStream,
    UpstreamResponse,
};
pub use usage::{estimate_cost, ProviderUsage, UsageStats, UsageTrackingReader};
pub use usage_sink::{
    format_utc_iso8601, parse_caller_headers, sanitize_error, sanitize_identity_value,
    CallerIdentity, CompletedRequest, Completeness, CompletionStatus, NoopSink, UsageSink,
    CALLER_AGENT_HEADER, CALLER_SESSION_ID_HEADER, UPSTREAM_GENERATION_ID_HEADER,
};
