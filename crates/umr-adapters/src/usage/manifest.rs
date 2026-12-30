//! Declarative manifest-driven log-tailer adapters for Tier 2 / Tier 3 agents
//! (doc 15 §4.2–§4.4, "positioning a new agent = new manifest + mapping
//! profile, no canonical ledger changes").
//!
//! Each ecosystem agent is described by a [`LogManifest`] — adapter id, vendor,
//! candidate home-relative log roots, integration methods, docs links and
//! compatibility metadata. A single generic implementation
//! ([`ManifestUsageAdapter`]) provides:

//! * [`parse_text_with`] — pure parser over JSONL / JSON session logs mapping
//!   common per-request usage field aliases (token counts, model, provider,
//!   session, timestamp, duration, reported cost metadata). Unknown fields are
//!   never read; prompt/response text is never captured.
//! * [`detect_with`] — read-only presence detection over the manifest's roots.
//! * [`import_with`] — thin filesystem wrapper over the parser.
//!
//! Because the ecosystem log schemas are unverified (research-only rows in doc
//! 15), every manifest adapter declares honest states: `Experimental` status
//! (or `Researching` for cloud-only Devin, `Deprecated` for shut-down Roo Code),
//! capabilities marked `Experimental` for the fields the generic mapper can
//! extract and `Unknown`/`NotSupported` elsewhere, and `detect` only reports
//! `Available` when real session files exist under a candidate root.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use umr_usage::adapter::{
    AdapterDetection, AgentUsageAdapter, DetectionStatus, ImportBatch, ImportContext,
    IntegrationAdapter,
};
use umr_usage::capability::{
    AdapterCapabilities, CapabilityState, IntegrationMethod, IntegrationStatus, RequiredCapability,
};
use umr_usage::compat::CompatibilityRecord;
use umr_usage::event::{
    BillingSource, Completeness, CostConfidence, CostProvenance, IntegrationEvent, UsageEvent,
};
use umr_usage::health::AdapterHealth;
use umr_usage::UsageError;

use super::{
    base_compatibility_record, json_u64, non_empty_string, normalize_timestamp, structural_object,
    ParseOutcome, SHARED_SCHEMA_VERSION,
};

/// Fixed research timestamp for unverified ecosystem compatibility rows.
const ECOSYSTEM_ROWS_DATE: &str = "2026-12-20";

/// Declarative manifest describing one ecosystem agent's local log source.
#[derive(Debug, Clone, Copy)]
pub struct LogManifest {
    /// Stable adapter id (matches the doc 15 ecosystem compatibility row).
    pub adapter_id: &'static str,
    /// Human-readable agent name.
    pub display_name: &'static str,
    /// Company/vendor label recorded on events.
    pub vendor: &'static str,
    /// Home-relative candidate log directories/files (recursive scan).
    pub roots: &'static [&'static str],
    /// Source format tag listed in compatibility `supported_versions`.
    pub source_format: &'static str,
    /// Honest integration status (`Experimental`, `Researching`, `Deprecated`).
    pub integration_status: IntegrationStatus,
    /// Declared integration methods (doc 15 mapping).
    pub methods: &'static [IntegrationMethod],
    /// Subagent support declaration.
    pub subagent_support: CapabilityState,
    /// Provider flexibility description.
    pub provider_flexibility: &'static str,
    /// Local-model support description.
    pub local_model_support: &'static str,
    /// Documentation links (https only).
    pub docs_links: &'static [&'static str],
}

const METHODS_LOG: &[IntegrationMethod] = &[IntegrationMethod::StructuredSessionLog];
const METHODS_IDE_LOG: &[IntegrationMethod] = &[
    IntegrationMethod::IdeIntegration,
    IntegrationMethod::StructuredSessionLog,
];
const METHODS_CLOUD: &[IntegrationMethod] = &[IntegrationMethod::CloudApi];
const METHODS_HOOKS_LOG: &[IntegrationMethod] = &[
    IntegrationMethod::LifecycleHooks,
    IntegrationMethod::StructuredSessionLog,
];

/// Tier 2 + Tier 3 manifests in canonical (Tier-2 then Tier-3) order.
pub const MANIFESTS: &[LogManifest] = &[
    LogManifest {
        adapter_id: "cursor",
        display_name: "Cursor",
        vendor: "Anysphere",
        roots: &[".cursor/agent", ".cursor/chats", ".cursor/sessions"],
        source_format: "cursor-agent-log-v1",
        integration_status: IntegrationStatus::Experimental,
        methods: METHODS_LOG,
        subagent_support: CapabilityState::Unknown,
        provider_flexibility: "high (OpenAI/Anthropic/Google/xAI/Azure/Bedrock + Auto)",
        local_model_support: "openai-compatible endpoints (verify)",
        docs_links: &[
            "https://docs.cursor.com/",
            "https://docs.cursor.com/account/teams",
        ],
    },
    LogManifest {
        adapter_id: "cline",
        display_name: "Cline",
        vendor: "Cline (open source)",
        roots: &[
            ".cline/data/tasks",
            "Library/Application Support/Code/User/globalStorage/saoudrizwan.claude-dev/tasks",
            ".vscode-server/data/User/globalStorage/saoudrizwan.claude-dev/tasks",
        ],
        source_format: "cline-task-history-v1",
        integration_status: IntegrationStatus::Experimental,
        methods: METHODS_IDE_LOG,
        subagent_support: CapabilityState::Unknown,
        provider_flexibility:
            "very high (OpenRouter/Anthropic/OpenAI/Bedrock/Gemini/Ollama/LM Studio)",
        local_model_support: "yes (Ollama/LM Studio)",
        docs_links: &[
            "https://docs.cline.bot/",
            "https://docs.cline.bot/features/hooks",
        ],
    },
    LogManifest {
        adapter_id: "windsurf",
        display_name: "Windsurf / Devin Desktop",
        vendor: "Cognition",
        roots: &[
            ".codeium/windsurf/cascade",
            ".codeium/windsurf/sessions",
            "Library/Application Support/Windsurf/User/globalStorage",
        ],
        source_format: "windsurf-cascade-log-v1",
        integration_status: IntegrationStatus::Experimental,
        methods: METHODS_IDE_LOG,
        subagent_support: CapabilityState::Unknown,
        provider_flexibility: "medium (own + frontier + BYOK)",
        local_model_support: "limited",
        docs_links: &["https://windsurf.com/docs", "https://windsurf.com/hooks"],
    },
    LogManifest {
        adapter_id: "jetbrains-ai",
        display_name: "JetBrains AI / Junie",
        vendor: "JetBrains",
        roots: &[
            ".local/share/JetBrains/AIAssistant",
            ".config/JetBrains/AIAssistant",
            "Library/Application Support/JetBrains/AIAssistant",
        ],
        source_format: "jetbrains-ai-log-v1",
        integration_status: IntegrationStatus::Experimental,
        methods: METHODS_IDE_LOG,
        subagent_support: CapabilityState::Unknown,
        provider_flexibility: "medium-high (JetBrains AI / OpenAI-compatible / Bedrock / Vertex)",
        local_model_support: "yes (Ollama/LM Studio)",
        docs_links: &[
            "https://www.jetbrains.com/help/ai/",
            "https://www.jetbrains.com/junie/",
        ],
    },
    LogManifest {
        adapter_id: "goose",
        display_name: "Goose",
        vendor: "Block (open source)",
        roots: &[
            ".local/share/goose/sessions",
            ".config/goose/sessions",
            "Library/Application Support/Block/goose/sessions",
        ],
        source_format: "goose-session-log-v1",
        integration_status: IntegrationStatus::Experimental,
        methods: METHODS_LOG,
        subagent_support: CapabilityState::Unknown,
        provider_flexibility: "very high (85+ providers + local in-process)",
        local_model_support: "yes",
        docs_links: &[
            "https://block.github.io/goose/",
            "https://github.com/block/goose",
        ],
    },
    LogManifest {
        adapter_id: "amp",
        display_name: "Amp",
        vendor: "Sourcegraph",
        roots: &[
            ".amp/threads",
            ".config/amp/threads",
            ".local/share/amp/threads",
        ],
        source_format: "amp-thread-log-v1",
        integration_status: IntegrationStatus::Experimental,
        methods: METHODS_LOG,
        subagent_support: CapabilityState::Unknown,
        provider_flexibility: "high (multi-provider)",
        local_model_support: "unknown",
        docs_links: &["https://ampcode.com/manual"],
    },
    LogManifest {
        adapter_id: "devin",
        display_name: "Devin",
        vendor: "Cognition",
        roots: &[],
        source_format: "devin-api-v3-unverified",
        integration_status: IntegrationStatus::Researching,
        methods: METHODS_CLOUD,
        subagent_support: CapabilityState::Unknown,
        provider_flexibility: "cloud-managed (model not exposed)",
        local_model_support: "no",
        docs_links: &["https://docs.devin.ai/api-reference/overview"],
    },
    LogManifest {
        adapter_id: "qwen-code",
        display_name: "Qwen Code",
        vendor: "Alibaba (open source)",
        roots: &[".qwen/projects", ".qwen/sessions", ".qwen/tmp"],
        source_format: "qwen-code-session-log-v1",
        integration_status: IntegrationStatus::Experimental,
        methods: METHODS_HOOKS_LOG,
        subagent_support: CapabilityState::Unknown,
        provider_flexibility: "high (OpenAI/Anthropic/Gemini/Qwen/Ollama/vLLM)",
        local_model_support: "yes (Ollama/vLLM)",
        docs_links: &[
            "https://github.com/QwenLM/qwen-code",
            "https://qwenlm.github.io/qwen-code-docs/",
        ],
    },
    LogManifest {
        adapter_id: "kilo-code",
        display_name: "Kilo Code",
        vendor: "Kilo Org (open source)",
        roots: &[
            ".local/share/kilo/storage",
            ".config/kilo/storage",
            ".kilo/sessions",
        ],
        source_format: "kilo-code-opencode-fork-v1",
        integration_status: IntegrationStatus::Experimental,
        methods: METHODS_LOG,
        subagent_support: CapabilityState::Unknown,
        provider_flexibility: "high (multi-provider)",
        local_model_support: "yes",
        docs_links: &[
            "https://github.com/Kilo-Org/kilocode",
            "https://kilocode.ai/docs",
        ],
    },
    LogManifest {
        adapter_id: "roo-code",
        display_name: "Roo Code (deprecated)",
        vendor: "Roo Code community",
        roots: &[
            ".roo-code",
            "Library/Application Support/Code/User/globalStorage/rooveterinaryinc.roo-cline/tasks",
            ".vscode-server/data/User/globalStorage/rooveterinaryinc.roo-cline/tasks",
        ],
        source_format: "roo-code-task-history-v1",
        integration_status: IntegrationStatus::Deprecated,
        methods: METHODS_IDE_LOG,
        subagent_support: CapabilityState::NotSupported,
        provider_flexibility: "high (historical Cline-family extension)",
        local_model_support: "yes (historical)",
        docs_links: &["https://github.com/RooCodeInc/Roo-Code"],
    },
    LogManifest {
        adapter_id: "openhands",
        display_name: "OpenHands",
        vendor: "All Hands AI (open source)",
        roots: &[".openhands", ".local/share/openhands"],
        source_format: "openhands-event-stream-v1",
        integration_status: IntegrationStatus::Experimental,
        methods: METHODS_LOG,
        subagent_support: CapabilityState::Unknown,
        provider_flexibility: "high (LiteLLM-style providers)",
        local_model_support: "yes (openai-compatible endpoints)",
        docs_links: &[
            "https://docs.all-hands.dev/",
            "https://github.com/All-Hands-AI/OpenHands",
        ],
    },
    LogManifest {
        adapter_id: "mistral-vibe",
        display_name: "Mistral Vibe",
        vendor: "Mistral AI",
        roots: &[".local/share/mistral-vibe", ".config/vibe", ".vibe"],
        source_format: "mistral-vibe-session-log-v1",
        integration_status: IntegrationStatus::Experimental,
        methods: METHODS_LOG,
        subagent_support: CapabilityState::Unknown,
        provider_flexibility: "mistral-first (local provider support unverified)",
        local_model_support: "unknown",
        docs_links: &["https://github.com/mistralai/mistral-vibe"],
    },
    LogManifest {
        adapter_id: "continue",
        display_name: "Continue",
        vendor: "Continue (open source)",
        roots: &[".continue/sessions", ".continue/dev_data"],
        source_format: "continue-session-log-v1",
        integration_status: IntegrationStatus::Experimental,
        methods: METHODS_IDE_LOG,
        subagent_support: CapabilityState::Unknown,
        provider_flexibility: "high (OpenAI/Anthropic/Ollama/hub assistants)",
        local_model_support: "yes (Ollama)",
        docs_links: &[
            "https://docs.continue.dev/",
            "https://github.com/continuedev/continue",
        ],
    },
    LogManifest {
        adapter_id: "zed-ai",
        display_name: "Zed AI",
        vendor: "Zed Industries",
        roots: &[
            ".local/share/zed/threads",
            ".config/zed/threads",
            "Library/Application Support/Zed/threads",
        ],
        source_format: "zed-thread-log-v1",
        integration_status: IntegrationStatus::Experimental,
        methods: METHODS_LOG,
        subagent_support: CapabilityState::Unknown,
        provider_flexibility: "high (ACP external agents + local models)",
        local_model_support: "yes (Ollama/llama.cpp)",
        docs_links: &["https://zed.dev/docs/", "https://zed.dev/docs/llms.txt"],
    },
    LogManifest {
        adapter_id: "amazon-kiro",
        display_name: "Amazon Kiro",
        vendor: "Amazon (AWS)",
        roots: &[".kiro/sessions", ".kiro/hooks", ".local/share/kiro"],
        source_format: "kiro-hook-session-v1",
        integration_status: IntegrationStatus::Experimental,
        methods: METHODS_HOOKS_LOG,
        subagent_support: CapabilityState::Unknown,
        provider_flexibility: "Bedrock-centric",
        local_model_support: "unknown",
        docs_links: &["https://kiro.dev/docs/"],
    },
    LogManifest {
        adapter_id: "trae",
        display_name: "TRAE",
        vendor: "ByteDance",
        roots: &[".trae/sessions", ".trae/logs", ".trae/globalStorage"],
        source_format: "trae-session-log-v1",
        integration_status: IntegrationStatus::Experimental,
        methods: METHODS_IDE_LOG,
        subagent_support: CapabilityState::Unknown,
        provider_flexibility: "unknown",
        local_model_support: "unknown",
        docs_links: &["https://www.trae.ai/"],
    },
];

/// Stable manifest adapter ids in canonical order.
pub fn manifest_ids() -> Vec<&'static str> {
    MANIFESTS.iter().map(|m| m.adapter_id).collect()
}

/// Find a manifest by adapter id (case-insensitive, trimmed).
pub fn manifest_for(adapter_id: &str) -> Option<&'static LogManifest> {
    let wanted = adapter_id.trim().to_ascii_lowercase();
    MANIFESTS
        .iter()
        .find(|m| m.adapter_id.eq_ignore_ascii_case(&wanted))
}

/// Build all manifest-backed adapters as boxed trait objects.
pub fn all_manifest_adapters() -> Vec<Box<dyn AgentUsageAdapter>> {
    MANIFESTS
        .iter()
        .map(|manifest| Box::new(ManifestUsageAdapter { manifest }) as Box<dyn AgentUsageAdapter>)
        .collect()
}

/// Capabilities declared by every manifest log-tailer adapter: the generic
/// mapper can extract usage/tokens/model/session/timestamp fields when a log
/// provides them (`Experimental`); cost is never parsed into actual/estimated
/// amounts (reported values stay raw metadata) and live events are off.
pub fn manifest_capabilities() -> AdapterCapabilities {
    use CapabilityState::{Experimental, NotSupported, Unknown};
    let mut caps = AdapterCapabilities::default();
    caps.required
        .insert(RequiredCapability::AgentIdentification, Experimental);
    caps.required
        .insert(RequiredCapability::AgentVersion, Unknown);
    caps.required
        .insert(RequiredCapability::ProjectIdentification, Experimental);
    caps.required
        .insert(RequiredCapability::SessionIdentification, Experimental);
    caps.required.insert(
        RequiredCapability::ParentSessionIdentification,
        NotSupported,
    );
    caps.required
        .insert(RequiredCapability::ModelIdentification, Experimental);
    caps.required
        .insert(RequiredCapability::ProviderIdentification, Experimental);
    caps.required
        .insert(RequiredCapability::RequestLifecycle, Experimental);
    caps.required
        .insert(RequiredCapability::TokenUsage, Experimental);
    caps.required
        .insert(RequiredCapability::CostMetadata, Unknown);
    caps.required
        .insert(RequiredCapability::ToolExecutionEvents, NotSupported);
    caps.required
        .insert(RequiredCapability::SubagentRelationships, Unknown);
    caps.required
        .insert(RequiredCapability::TaskOutcome, NotSupported);
    caps.tokens_input = Experimental;
    caps.tokens_output = Experimental;
    caps.tokens_reasoning = Unknown;
    caps.cache_read = Unknown;
    caps.cache_write = Unknown;
    caps.cost_actual = NotSupported;
    caps.cost_estimated = Unknown;
    caps.currency = Unknown;
    caps.allowance_consumption = NotSupported;
    caps.ttft = NotSupported;
    caps.task_id = Unknown;
    caps.historical_import = true;
    caps.live_events = false;
    caps.completed()
}

/// Compatibility record derived from a manifest.
pub fn manifest_compatibility(manifest: &LogManifest) -> CompatibilityRecord {
    let mut record = base_compatibility_record(manifest.adapter_id);
    record.vendor = Some(manifest.vendor.to_string());
    record.integration_methods = manifest.methods.to_vec();
    record.operating_systems = vec![
        "macOS".to_string(),
        "Linux".to_string(),
        "Windows".to_string(),
    ];
    record.supported_versions = vec![manifest.source_format.to_string()];
    record.telemetry_fields = RequiredCapability::ALL
        .iter()
        .map(|c| c.as_str().to_string())
        .collect();
    record.subagent_support = Some(manifest.subagent_support);
    record.provider_flexibility = Some(manifest.provider_flexibility.to_string());
    record.local_model_support = Some(manifest.local_model_support.to_string());
    record.integration_status = manifest.integration_status;
    record.last_verified = Some(ECOSYSTEM_ROWS_DATE.to_string());
    record.docs_links = manifest
        .docs_links
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    record.updated_at = "2026-12-20T00:00:00Z".to_string();
    record
}

// ---------------------------------------------------------------------------
// Generic adapter
// ---------------------------------------------------------------------------

/// Generic manifest-backed log-tailer adapter.
pub struct ManifestUsageAdapter {
    manifest: &'static LogManifest,
}

impl IntegrationAdapter for ManifestUsageAdapter {
    fn adapter_id(&self) -> &str {
        self.manifest.adapter_id
    }

    fn display_name(&self) -> &str {
        self.manifest.display_name
    }

    fn schema_version(&self) -> &str {
        SHARED_SCHEMA_VERSION
    }

    fn integration_methods(&self) -> &[IntegrationMethod] {
        self.manifest.methods
    }

    fn capabilities(&self) -> AdapterCapabilities {
        manifest_capabilities()
    }

    fn compatibility(&self) -> CompatibilityRecord {
        manifest_compatibility(self.manifest)
    }

    fn health(&self) -> AdapterHealth {
        AdapterHealth::new(self.manifest.adapter_id, SHARED_SCHEMA_VERSION)
    }

    fn detect(&self, home: &Path) -> AdapterDetection {
        detect_with(self.manifest, home)
    }
}

impl umr_usage::adapter::SessionLogImporter for ManifestUsageAdapter {
    fn parse_session_log(
        &self,
        input: &umr_usage::adapter::SessionLogInput,
    ) -> Result<umr_usage::adapter::ParsedEvents, UsageError> {
        Ok(parse_text_with(self.manifest, &input.content).into_parsed_events())
    }

    fn schema_version(&self) -> &str {
        SHARED_SCHEMA_VERSION
    }

    fn capabilities(&self) -> AdapterCapabilities {
        manifest_capabilities()
    }
}

impl AgentUsageAdapter for ManifestUsageAdapter {
    fn import(&self, ctx: &ImportContext) -> Result<ImportBatch, UsageError> {
        import_with(self.manifest, &ctx.home, ctx.since.as_deref(), ctx.limit)
    }

    fn supported_formats(&self) -> &[&'static str] {
        std::slice::from_ref(&self.manifest.source_format)
    }
}

// ---------------------------------------------------------------------------
// Detection
// ---------------------------------------------------------------------------

/// Read-only detection over an explicit home: `Available` only when at least
/// one `.json`/`.jsonl` file exists under a manifest root; `Unsupported` for
/// cloud-only manifests with no local roots; `NoData` otherwise.
pub fn detect_with(manifest: &LogManifest, home: &Path) -> AdapterDetection {
    if manifest.roots.is_empty() {
        return AdapterDetection::unsupported(
            manifest.adapter_id,
            "cloud/API-only integration; no local log source implemented",
        );
    }
    let mut searched = Vec::new();
    for root in manifest.roots {
        let path = home.join(root);
        searched.push(*root);
        if path.is_file() {
            if is_log_file(&path) {
                return AdapterDetection::available(
                    manifest.adapter_id,
                    path.to_string_lossy().into_owned(),
                );
            }
            continue;
        }
        if path.is_dir() {
            if let Ok(files) = collect_log_files(&path) {
                if let Some(first) = files.first() {
                    let mut detection = AdapterDetection::available(
                        manifest.adapter_id,
                        first.to_string_lossy().into_owned(),
                    );
                    detection.status = DetectionStatus::Available;
                    detection.detail = Some(format!(
                        "experimental: unverified {} log format ({} file(s) found)",
                        manifest.display_name,
                        files.len()
                    ));
                    return detection;
                }
            }
        }
    }
    AdapterDetection::no_data(
        manifest.adapter_id,
        format!(
            "no {} session logs found under {}",
            manifest.display_name,
            searched.join(", ")
        ),
    )
}

fn is_log_file(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("json") || e.eq_ignore_ascii_case("jsonl"))
        .unwrap_or(false)
}

fn collect_log_files(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    fn recurse(dir: &Path, out: &mut Vec<PathBuf>, depth: usize) -> std::io::Result<()> {
        if depth > 16 {
            return Ok(());
        }
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                recurse(&path, out, depth + 1)?;
            } else if is_log_file(&path) {
                out.push(path);
            }
        }
        Ok(())
    }
    let mut files = Vec::new();
    recurse(dir, &mut files, 0)?;
    files.sort();
    Ok(files)
}

// ---------------------------------------------------------------------------
// Import
// ---------------------------------------------------------------------------

/// Import all session log files under the manifest's home-relative roots.
pub fn import_with(
    manifest: &LogManifest,
    home: &Path,
    since: Option<&str>,
    limit: Option<usize>,
) -> Result<ImportBatch, UsageError> {
    if manifest.roots.is_empty() {
        return Ok(ImportBatch {
            diagnostics: vec![umr_usage::adapter::ParseDiagnostic {
                line: None,
                message: format!(
                    "{} is cloud/API-only; no local log source implemented",
                    manifest.display_name
                ),
            }],
            ..ImportBatch::default()
        });
    }
    let mut batch = ImportBatch::default();
    for root in manifest.roots {
        let path = home.join(root);
        let files: Vec<PathBuf> = if path.is_file() {
            vec![path]
        } else if path.is_dir() {
            collect_log_files(&path).map_err(|e| {
                UsageError::Io(format!("cannot read {} logs: {e}", manifest.adapter_id))
            })?
        } else {
            continue;
        };
        for file in files {
            let text = std::fs::read_to_string(&file).map_err(|e| {
                UsageError::Io(format!(
                    "cannot read {} log {}: {e}",
                    manifest.adapter_id,
                    file.display()
                ))
            })?;
            let outcome = parse_text_with(manifest, &text);
            batch.events.extend(outcome.events);
            batch.diagnostics.extend(outcome.diagnostics);
            batch.skipped += outcome.skipped + outcome.malformed;
        }
    }
    if let Some(since) = since {
        let since_ts = umr_usage::event::parse_rfc3339_utc_epoch_secs(since).or_else(|| {
            if since.len() == 10 {
                umr_usage::event::parse_rfc3339_utc_epoch_secs(&format!("{since}T00:00:00Z"))
            } else {
                None
            }
        });
        if let Some(since_secs) = since_ts {
            batch.events.retain(|event| {
                event
                    .occurred_at
                    .as_deref()
                    .and_then(umr_usage::event::parse_rfc3339_utc_epoch_secs)
                    .map(|secs| secs >= since_secs)
                    .unwrap_or(true)
            });
        }
    }
    if let Some(limit) = limit {
        batch.events.truncate(limit);
    }
    Ok(batch)
}

// ---------------------------------------------------------------------------
// Pure parser
// ---------------------------------------------------------------------------

const TIMESTAMP_KEYS: &[&str] = &[
    "timestamp",
    "created_at",
    "createdAt",
    "time",
    "ts",
    "date",
    "started_at",
    "startedAt",
    "ended_at",
    "endedAt",
];
const CONTAINER_KEYS: &[&str] = &[
    "usage",
    "token_usage",
    "tokenUsage",
    "tokens",
    "metrics",
    "message",
    "metadata",
    "result",
];
const WRAPPER_KEYS: &[&str] = &[
    "messages", "events", "records", "turns", "sessions", "items", "history", "entries",
];
const INPUT_TOKEN_KEYS: &[&str] = &[
    "input_tokens",
    "prompt_tokens",
    "inputTokens",
    "promptTokens",
    "promptTokenCount",
    "input",
];
const OUTPUT_TOKEN_KEYS: &[&str] = &[
    "output_tokens",
    "completion_tokens",
    "outputTokens",
    "completionTokens",
    "candidatesTokenCount",
    "output",
];
const REASONING_TOKEN_KEYS: &[&str] =
    &["reasoning_tokens", "reasoningTokens", "thoughtsTokenCount"];
const CACHE_READ_KEYS: &[&str] = &[
    "cache_read_tokens",
    "cacheReadTokens",
    "cached_tokens",
    "cache_read_input_tokens",
    "cachedContentTokenCount",
    "cacheRead",
];
const CACHE_WRITE_KEYS: &[&str] = &[
    "cache_write_tokens",
    "cacheWriteTokens",
    "cache_creation_input_tokens",
    "cacheWrite",
];
const MODEL_KEYS: &[&str] = &["model", "model_id", "modelId", "model_name", "modelName"];
const PROVIDER_KEYS: &[&str] = &[
    "provider",
    "provider_id",
    "providerId",
    "model_provider",
    "modelProvider",
    "vendor",
];
const SESSION_KEYS: &[&str] = &[
    "session_id",
    "sessionId",
    "conversation_id",
    "conversationId",
    "thread_id",
    "threadId",
    "chat_id",
    "chatId",
    "task_id",
    "taskId",
];
const PROJECT_KEYS: &[&str] = &[
    "project_id",
    "projectId",
    "cwd",
    "workspace",
    "workspace_path",
    "workspacePath",
    "repo",
];
const DURATION_KEYS: &[&str] = &[
    "duration_ms",
    "durationMs",
    "latency_ms",
    "latencyMs",
    "elapsed_ms",
    "elapsedMs",
];
const VERSION_KEYS: &[&str] = &["agent_version", "agentVersion", "version"];
const COST_KEYS: &[&str] = &[
    "cost",
    "cost_usd",
    "costUsd",
    "total_cost",
    "totalCost",
    "cost_nanos",
    "costNanos",
];

/// Pure parser over a manifest agent's session-log text (JSONL or JSON).
pub fn parse_text_with(manifest: &LogManifest, text: &str) -> ParseOutcome {
    let mut outcome = ParseOutcome::default();
    let mut key_counts: HashMap<String, u32> = HashMap::new();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return outcome;
    }

    // Whole-document JSON arrays / pretty-printed objects are handled first;
    // otherwise treat the input as JSONL (one JSON value per line).
    let whole = if trimmed.starts_with('[')
        || (trimmed.starts_with('{')
            && trimmed.lines().count() > 1
            && serde_json::from_str::<Value>(trimmed).is_ok())
    {
        serde_json::from_str::<Value>(trimmed).ok()
    } else {
        None
    };

    if let Some(document) = whole {
        for record in expand_records(document) {
            process_record(manifest, record, &mut outcome, &mut key_counts);
        }
        return outcome;
    }

    for (idx, raw) in text.lines().enumerate() {
        let line_no = idx + 1;
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let value: Value = match serde_json::from_str(line) {
            Ok(value) => value,
            Err(_) => {
                outcome.malformed += 1;
                outcome
                    .diagnostics
                    .push(umr_usage::adapter::ParseDiagnostic {
                        line: Some(line_no),
                        message: "invalid JSON line skipped".to_string(),
                    });
                continue;
            }
        };
        for record in expand_records(value) {
            process_record(manifest, record, &mut outcome, &mut key_counts);
        }
    }
    outcome
}

fn expand_records(value: Value) -> Vec<Value> {
    match value {
        Value::Array(items) => items,
        Value::Object(map) => {
            for key in WRAPPER_KEYS {
                if let Some(Value::Array(items)) = map.get(*key) {
                    return items.clone();
                }
            }
            vec![Value::Object(map)]
        }
        other => vec![other],
    }
}

fn process_record(
    manifest: &LogManifest,
    record: Value,
    outcome: &mut ParseOutcome,
    key_counts: &mut HashMap<String, u32>,
) {
    let Some(obj) = record.as_object() else {
        outcome.malformed += 1;
        return;
    };
    // Containers searched for usage fields: record first, then known nested
    // objects (only objects, never string content).
    let mut containers: Vec<&Value> = vec![&record];
    for key in CONTAINER_KEYS {
        if let Some(Value::Object(_)) = obj.get(*key) {
            if let Some(inner) = obj.get(*key) {
                containers.push(inner);
            }
        }
    }

    let find = |keys: &[&str]| -> Option<&Value> {
        for container in &containers {
            if let Some(obj) = container.as_object() {
                for key in keys {
                    if let Some(value) = obj.get(*key) {
                        if !value.is_null() {
                            return Some(value);
                        }
                    }
                }
            }
        }
        None
    };

    let input_tokens = find(INPUT_TOKEN_KEYS).and_then(|v| json_u64(Some(v)));
    let output_tokens = find(OUTPUT_TOKEN_KEYS).and_then(|v| json_u64(Some(v)));
    let reasoning_tokens = find(REASONING_TOKEN_KEYS).and_then(|v| json_u64(Some(v)));
    let cache_read_tokens = find(CACHE_READ_KEYS).and_then(|v| json_u64(Some(v)));
    let cache_write_tokens = find(CACHE_WRITE_KEYS).and_then(|v| json_u64(Some(v)));
    let had_tokens = input_tokens.is_some()
        || output_tokens.is_some()
        || reasoning_tokens.is_some()
        || cache_read_tokens.is_some()
        || cache_write_tokens.is_some();
    if !had_tokens {
        outcome.skipped += 1;
        return;
    }

    let Some(occurred_at) = find(TIMESTAMP_KEYS).and_then(normalize_record_timestamp) else {
        outcome.malformed += 1;
        outcome
            .diagnostics
            .push(umr_usage::adapter::ParseDiagnostic {
                line: None,
                message: "usage record missing usable timestamp".to_string(),
            });
        return;
    };

    let model_identifier = find(MODEL_KEYS)
        .and_then(|v| non_empty_string(Some(v)))
        .map(|s| clip(&s, 256));
    let model_provider = find(PROVIDER_KEYS)
        .and_then(|v| non_empty_string(Some(v)))
        .map(|s| clip(&s, 128));
    let session_id = find(SESSION_KEYS)
        .and_then(|v| non_empty_string(Some(v)))
        .map(|s| clip(&s, 256));
    let project_id = find(PROJECT_KEYS)
        .and_then(|v| non_empty_string(Some(v)))
        .map(|s| clip(&s, 1024));
    let cwd = project_id.clone();
    let duration_ms = find(DURATION_KEYS).and_then(|v| json_u64(Some(v)));
    let agent_version = find(VERSION_KEYS)
        .and_then(|v| non_empty_string(Some(v)))
        .map(|s| clip(&s, 64));

    // Reported cost is never promoted to actual/estimated amounts (unverified
    // logs); keep it as structural metadata only.
    let reported_cost = find(COST_KEYS).and_then(|v| match v {
        Value::Number(n) => n.as_f64().filter(|f| f.is_finite()).map(|f| {
            if n.is_i64() || n.is_u64() {
                json!(n)
            } else {
                json!(f)
            }
        }),
        _ => None,
    });
    let token_part = |v: Option<u64>| v.map(|n| n.to_string()).unwrap_or_else(|| "-".to_string());
    let hash_input = format!(
        "{}:{}:{}:{}:{}",
        token_part(input_tokens),
        token_part(output_tokens),
        token_part(cache_read_tokens),
        model_identifier.as_deref().unwrap_or("-"),
        session_id.as_deref().unwrap_or("-")
    );
    let digest = super::sha256_hex(hash_input.as_bytes());
    let short = &digest[..12];
    let base_key = format!(
        "{}:{occurred_at}:{}:{short}",
        manifest.adapter_id,
        model_identifier.as_deref().unwrap_or("-")
    );
    let count = key_counts.entry(base_key.clone()).or_insert(0);
    *count += 1;
    let idempotency_key = if *count == 1 {
        base_key
    } else {
        format!("{base_key}-{count}")
    };

    let metadata = structural_object(vec![
        ("model", model_identifier.clone().map(Value::String)),
        ("provider", model_provider.clone().map(Value::String)),
        ("session_id", session_id.clone().map(Value::String)),
        ("duration_ms", duration_ms.map(|v| json!(v))),
        ("reported_cost", reported_cost),
    ])
    .unwrap_or_else(|| json!({}));

    let raw_source_json = structural_object(vec![
        ("input_tokens", input_tokens.map(|v| json!(v))),
        ("output_tokens", output_tokens.map(|v| json!(v))),
        ("reasoning_tokens", reasoning_tokens.map(|v| json!(v))),
        ("cache_read_tokens", cache_read_tokens.map(|v| json!(v))),
        ("cache_write_tokens", cache_write_tokens.map(|v| json!(v))),
        ("timestamp", Some(json!(occurred_at))),
        ("model", model_identifier.clone().map(Value::String)),
    ]);

    let completeness = Completeness::Complete;
    let usage = UsageEvent {
        id: String::new(),
        idempotency_key: Some(idempotency_key),
        occurred_at,
        ingested_at: String::new(),
        source: "agent".to_string(),
        adapter_id: manifest.adapter_id.to_string(),
        adapter_version: Some(env!("CARGO_PKG_VERSION").to_string()),
        adapter_schema_version: Some(SHARED_SCHEMA_VERSION.to_string()),
        provider_id: model_provider.clone(),
        provider_endpoint: None,
        model_id: model_identifier.clone(),
        model_version: None,
        agent_id: Some(manifest.adapter_id.to_string()),
        agent_version,
        agent_role: None,
        project_id,
        cwd,
        session_id,
        parent_session_id: None,
        agent_instance_id: None,
        task_id: None,
        agent_vendor: Some(manifest.vendor.to_string()),
        agent_application: Some(manifest.display_name.to_string()),
        model_provider,
        inference_endpoint: None,
        model_identifier,
        billing_provider: None,
        input_tokens,
        output_tokens,
        reasoning_tokens,
        cache_read_tokens,
        cache_write_tokens,
        request_count: 1,
        duration_ms,
        ttft_ms: None,
        tokens_per_second: None,
        actual_cost_nanos: None,
        estimated_cost_nanos: None,
        currency: None,
        billing_source: BillingSource::Unknown,
        cost_provenance: CostProvenance::Unknown,
        cost_confidence: CostConfidence::Unknown,
        allowance_consumption: None,
        usage_metadata_json: Some(metadata),
        raw_source_json,
        completeness,
    };

    outcome.events.push(IntegrationEvent::from_usage(
        manifest.adapter_id,
        SHARED_SCHEMA_VERSION,
        usage,
    ));
}

fn normalize_record_timestamp(value: &Value) -> Option<String> {
    // Numeric timestamps below 1e11 are epoch seconds; convert to ms.
    if let Value::Number(n) = value {
        if let Some(raw) = n.as_i64() {
            let ms = if raw > 0 && raw < 100_000_000_000 {
                raw * 1000
            } else {
                raw
            };
            return super::epoch_ms_to_rfc3339(ms);
        }
    }
    if let Some(text) = value.as_str() {
        // Accept epoch-seconds / epoch-millis encoded as strings too.
        if let Ok(n) = text.trim().parse::<i64>() {
            let ms = if n > 0 && n < 100_000_000_000 {
                n * 1000
            } else {
                n
            };
            return super::epoch_ms_to_rfc3339(ms);
        }
    }
    normalize_timestamp(value)
}

fn clip(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn goose_manifest() -> &'static LogManifest {
        manifest_for("goose").expect("goose manifest")
    }

    #[test]
    fn manifest_ids_cover_all_tier2_and_tier3_agents() {
        let ids = manifest_ids();
        assert_eq!(
            ids,
            vec![
                "cursor",
                "cline",
                "windsurf",
                "jetbrains-ai",
                "goose",
                "amp",
                "devin",
                "qwen-code",
                "kilo-code",
                "roo-code",
                "openhands",
                "mistral-vibe",
                "continue",
                "zed-ai",
                "amazon-kiro",
                "trae",
            ]
        );
        for id in ids {
            let manifest = manifest_for(id).expect(id);
            let compat = manifest_compatibility(manifest);
            assert!(compat.validate().is_ok(), "{id}");
            assert_eq!(compat.agent_id, id);
            assert!(manifest_capabilities().validate().is_ok());
        }
    }

    #[test]
    fn parse_jsonl_maps_common_aliases_and_ignores_content() {
        let text = concat!(
            r#"{"timestamp":"2026-12-20T09:00:00Z","model":"claude-sonnet","provider":"anthropic","sessionId":"s1","usage":{"input_tokens":120,"output_tokens":30,"cache_read_tokens":10},"prompt":"top secret canary","cost":0.42}"#,
            "\n",
            r#"{"timestamp":"2026-12-20T09:01:00Z","event":"heartbeat"}"#,
            "\n",
            "not json\n",
        );
        let outcome = parse_text_with(goose_manifest(), text);
        assert_eq!(outcome.events.len(), 1);
        assert_eq!(outcome.skipped, 1);
        assert_eq!(outcome.malformed, 1);
        assert_eq!(outcome.diagnostics.len(), 1);
        let usage = outcome.events[0].usage.as_ref().expect("usage");
        assert_eq!(usage.adapter_id, "goose");
        assert_eq!(usage.agent_id.as_deref(), Some("goose"));
        assert_eq!(usage.model_id.as_deref(), Some("claude-sonnet"));
        assert_eq!(usage.provider_id.as_deref(), Some("anthropic"));
        assert_eq!(usage.session_id.as_deref(), Some("s1"));
        assert_eq!(usage.input_tokens, Some(120));
        assert_eq!(usage.output_tokens, Some(30));
        assert_eq!(usage.cache_read_tokens, Some(10));
        assert_eq!(usage.reasoning_tokens, None);
        // Reported cost never becomes actual/estimated amounts.
        assert_eq!(usage.actual_cost_nanos, None);
        assert_eq!(usage.estimated_cost_nanos, None);
        let serialized = serde_json::to_string(&outcome.events).unwrap();
        assert!(!serialized.contains("top secret canary"));
        assert!(usage.validate().is_ok(), "{:?}", usage.validate());
        assert!(outcome.events[0].validate().is_ok());
    }

    #[test]
    fn parse_supports_json_arrays_and_wrappers() {
        let array = r#"[
            {"created_at":"2026-12-20T10:00:00Z","modelId":"gpt-5","promptTokens":5,"completionTokens":7},
            {"created_at":"2026-12-20T10:01:00Z","modelId":"gpt-5","promptTokens":8,"completionTokens":9}
        ]"#;
        let outcome = parse_text_with(goose_manifest(), array);
        assert_eq!(outcome.events.len(), 2);
        assert_eq!(outcome.malformed, 0);

        let wrapper = r#"{"messages":[
            {"ts":1766224800000,"model":"m","usage":{"prompt_tokens":1,"completion_tokens":2}},
            {"ts":1766224860000,"model":"m","usage":{"prompt_tokens":3,"completion_tokens":4}}
        ]}"#;
        let outcome = parse_text_with(goose_manifest(), wrapper);
        assert_eq!(outcome.events.len(), 2);
        assert!(outcome.events[0].occurred_at.is_some());
        assert!(outcome.events[1].occurred_at.is_some());
        assert!(outcome.events[0].validate().is_ok());
        assert!(outcome.events[1].validate().is_ok());
    }

    #[test]
    fn missing_timestamp_counts_as_malformed() {
        let text = r#"{"model":"m","usage":{"input_tokens":1,"output_tokens":2}}"#;
        let outcome = parse_text_with(goose_manifest(), text);
        assert!(outcome.events.is_empty());
        assert_eq!(outcome.malformed, 1);
    }

    #[test]
    fn duplicate_records_get_unique_idempotency_keys() {
        let line = r#"{"timestamp":"2026-12-20T09:00:00Z","model":"m","usage":{"input_tokens":1,"output_tokens":2}}"#;
        let outcome = parse_text_with(goose_manifest(), &format!("{line}\n{line}\n"));
        assert_eq!(outcome.events.len(), 2);
        let a = outcome.events[0].idempotency_key.clone();
        let b = outcome.events[1].idempotency_key.clone();
        assert!(a.is_some());
        assert_ne!(a, b);
    }

    #[test]
    fn detect_and_import_use_explicit_home_only() {
        let dir = std::env::temp_dir().join(format!(
            "umr-manifest-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let empty = dir.join("empty-home");
        std::fs::create_dir_all(&empty).unwrap();
        let detection = detect_with(goose_manifest(), &empty);
        assert_eq!(detection.status, DetectionStatus::NoData);

        let log_dir = dir.join("home/.local/share/goose/sessions");
        std::fs::create_dir_all(&log_dir).unwrap();
        std::fs::write(
            log_dir.join("s1.jsonl"),
            "{\"timestamp\":\"2026-12-20T09:00:00Z\",\"model\":\"m\",\"usage\":{\"input_tokens\":2,\"output_tokens\":3}}\n{\"timestamp\":\"2026-12-21T09:00:00Z\",\"model\":\"m\",\"usage\":{\"input_tokens\":4,\"output_tokens\":5}}\n",
        )
        .unwrap();
        let detection = detect_with(goose_manifest(), &dir.join("home"));
        assert_eq!(detection.status, DetectionStatus::Available);
        assert!(detection
            .source_path
            .as_deref()
            .unwrap()
            .ends_with("s1.jsonl"));

        let batch = import_with(
            goose_manifest(),
            &dir.join("home"),
            Some("2026-12-21"),
            None,
        )
        .unwrap();
        assert_eq!(batch.events.len(), 1);
        assert_eq!(
            batch.events[0].usage.as_ref().unwrap().input_tokens,
            Some(4)
        );
        let limited = import_with(goose_manifest(), &dir.join("home"), None, Some(1)).unwrap();
        assert_eq!(limited.events.len(), 1);

        // Cloud-only manifest: unsupported detection, no local events.
        let devin = manifest_for("devin").unwrap();
        assert_eq!(
            detect_with(devin, &dir.join("home")).status,
            DetectionStatus::Unsupported
        );
        let batch = import_with(devin, &dir.join("home"), None, None).unwrap();
        assert!(batch.events.is_empty());
        assert_eq!(batch.diagnostics.len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn adapter_trait_impl_reports_manifest_metadata() {
        let manifest = goose_manifest();
        let adapter = ManifestUsageAdapter { manifest };
        assert_eq!(adapter.adapter_id(), "goose");
        assert_eq!(adapter.display_name(), "Goose");
        assert_eq!(adapter.supported_formats(), &["goose-session-log-v1"]);
        assert!(adapter.capabilities().validate().is_ok());
        let compat = adapter.compatibility();
        assert_eq!(compat.agent_id, "goose");
        assert_eq!(compat.integration_status, IntegrationStatus::Experimental);
        assert_eq!(
            adapter.integration_methods(),
            &[IntegrationMethod::StructuredSessionLog]
        );
    }
}
