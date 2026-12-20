/**
 * Pure mapping from Pi extension events to canonical UMR UsageEvent objects.
 *
 * Only structural usage fields are read from Pi payloads: token counts, cost
 * metadata, model/provider identifiers, ids, timestamps and timing. Message
 * content (`message.content`), subagent `description`/`result` and any other
 * prompt/completion text are never inspected and never serialized.
 */
import {
  computeFingerprint,
  eventIdForFingerprint,
  ADAPTER_ID,
  ADAPTER_SCHEMA_VERSION,
} from "./fingerprint.js";
import { sanitizeMetadata } from "./sanitize.js";

const LOCAL_PROVIDERS = new Set([
  "ollama",
  "llama.cpp",
  "llama-cpp",
  "llamacpp",
  "llama",
  "lmstudio",
  "lm-studio",
  "local",
  "omlx",
  "vllm",
  "mlx",
  "mlx-lm",
]);

const BILLING_SOURCES = new Set([
  "pay_as_you_go",
  "subscription_allowance",
  "subscription_fixed",
  "free_tier",
  "byok",
  "unknown",
]);

function safeString(value) {
  return typeof value === "string" && value.length > 0 ? value : null;
}

function numberOrNull(value) {
  if (typeof value !== "number" || !Number.isFinite(value) || value < 0) return null;
  return Math.trunc(value);
}

function nonNegativeNumberOrNull(value) {
  if (typeof value !== "number" || !Number.isFinite(value) || value < 0) return null;
  return value;
}

function usdToNanos(usd) {
  if (typeof usd !== "number" || !Number.isFinite(usd) || usd < 0) return null;
  const nanos = Math.round(usd * 1_000_000_000);
  if (!Number.isSafeInteger(nanos)) return null;
  return nanos;
}

function timestampToMs(value) {
  if (typeof value === "number" && Number.isFinite(value)) return Math.trunc(value);
  if (typeof value === "string" && value) {
    const parsed = Date.parse(value);
    if (Number.isFinite(parsed)) return parsed;
  }
  return null;
}

function msToIso(ms, fallbackMs) {
  const use = ms !== null ? ms : fallbackMs;
  try {
    return new Date(use).toISOString();
  } catch {
    return new Date(fallbackMs).toISOString();
  }
}

function isLocalProvider(provider) {
  if (!provider) return false;
  const p = String(provider).toLowerCase();
  if (LOCAL_PROVIDERS.has(p)) return true;
  return p.includes("llama.cpp") || p.includes("llama-cpp") || p.includes("lm studio");
}

function normalizeBillingSource(value) {
  const s = safeString(value);
  if (!s) return null;
  const lower = s.trim().toLowerCase();
  if (BILLING_SOURCES.has(lower)) return lower;
  if (lower === "payg" || lower === "pay-as-you-go") return "pay_as_you_go";
  if (lower === "allowance") return "subscription_allowance";
  if (lower === "free") return "free_tier";
  return null;
}

/** Extract only structural usage numbers; never touches content blocks. */
function mapTokens(usage) {
  if (!usage || typeof usage !== "object") {
    return {
      input_tokens: null,
      output_tokens: null,
      reasoning_tokens: null,
      cache_read_tokens: null,
      cache_write_tokens: null,
    };
  }
  return {
    input_tokens: numberOrNull(usage.input),
    output_tokens: numberOrNull(usage.output),
    reasoning_tokens: numberOrNull(usage.reasoning),
    cache_read_tokens: numberOrNull(usage.cacheRead ?? usage.cache_read),
    cache_write_tokens: numberOrNull(usage.cacheWrite ?? usage.cache_write),
  };
}

function mapCost(usage, provider) {
  const cost = usage && typeof usage === "object" && usage.cost && typeof usage.cost === "object"
    ? usage.cost
    : null;
  const total = cost ? nonNegativeNumberOrNull(cost.total) : null;
  let totalFromProvider;
  if (cost) {
    if (cost.totalFromProvider === true || cost.total_from_provider === true) {
      totalFromProvider = true;
    } else if (cost.totalFromProvider === false || cost.total_from_provider === false) {
      totalFromProvider = false;
    }
  }
  const explicitBilling = normalizeBillingSource(
    usage?.billingSource ??
      usage?.billing_source ??
      cost?.billingSource ??
      cost?.billing_source,
  );

  const local = isLocalProvider(provider);
  let actual = null;
  let estimated = null;
  let currency = null;
  let billingSource = explicitBilling || "unknown";
  let provenance = "unknown";
  let confidence = "unknown";

  if (total !== null && totalFromProvider === true) {
    actual = usdToNanos(total);
    currency = actual !== null ? "USD" : null;
    billingSource = explicitBilling || "pay_as_you_go";
    provenance = actual !== null ? "provider_reported_actual" : "unknown";
    confidence = actual !== null ? "high" : "unknown";
  } else if (total !== null) {
    estimated = usdToNanos(total);
    currency = estimated !== null ? "USD" : null;
    billingSource = explicitBilling || (local ? "free_tier" : "unknown");
    provenance = estimated !== null ? "catalog_estimate" : "unknown";
    confidence = estimated !== null ? "medium" : "unknown";
  } else if (local) {
    billingSource = explicitBilling || "free_tier";
    provenance = explicitBilling ? "unknown" : "free_tier";
  }

  return {
    actual_cost_nanos: actual,
    estimated_cost_nanos: estimated,
    currency,
    billing_source: billingSource,
    cost_provenance: provenance,
    cost_confidence: confidence,
  };
}

/** Structural cost object for metadata (dropped keys are allow-listed). */
function structuralCost(usage) {
  if (!usage || typeof usage !== "object") return undefined;
  const cost = usage.cost;
  if (!cost || typeof cost !== "object") return undefined;
  const out = {};
  const map = [
    ["input", cost.input],
    ["output", cost.output],
    ["cache_read", cost.cacheRead ?? cost.cache_read],
    ["cache_write", cost.cacheWrite ?? cost.cache_write],
    ["total", cost.total],
  ];
  for (const [k, v] of map) {
    const n = nonNegativeNumberOrNull(v);
    if (n !== null) out[k] = n;
  }
  if (cost.totalFromProvider === true || cost.total_from_provider === true) {
    out.total_from_provider = true;
  } else if (cost.totalFromProvider === false || cost.total_from_provider === false) {
    out.total_from_provider = false;
  }
  return Object.keys(out).length ? out : undefined;
}

/** Structural usage object for metadata. */
function structuralUsage(usage) {
  if (!usage || typeof usage !== "object") return undefined;
  const out = {};
  const map = [
    ["input", usage.input],
    ["output", usage.output],
    ["reasoning", usage.reasoning],
    ["cache_read", usage.cacheRead ?? usage.cache_read],
    ["cache_write", usage.cacheWrite ?? usage.cache_write],
    ["total_tokens", usage.totalTokens ?? usage.total_tokens],
  ];
  for (const [k, v] of map) {
    const n = nonNegativeNumberOrNull(v);
    if (n !== null) out[k] = n;
  }
  const cost = structuralCost(usage);
  if (cost) out.cost = cost;
  return Object.keys(out).length ? out : undefined;
}

function completenessFor(message, usagePresent) {
  const stop = message.stopReason ?? message.stop_reason;
  if (stop === "aborted") return "interrupted";
  if (stop === "error") return "partial";
  if (stop === "pending" || stop === "deferred") return "partial";
  if (!usagePresent) return "unknown";
  return "complete";
}

/** Extract a session id from a Pi `parentSession` file path (fallback: basename). */
export function parseParentSessionId(parentSession) {
  const raw = safeString(parentSession);
  if (!raw) return null;
  const base = raw.split(/[\\/]/).pop() || raw;
  if (!base.includes(".jsonl") && !raw.includes("/") && !raw.includes("\\")) return raw;
  const stem = base.replace(/\.jsonl$/i, "");
  const idx = stem.lastIndexOf("_");
  return idx >= 0 && idx < stem.length - 1 ? stem.slice(idx + 1) : stem || null;
}

/** Read session metadata from Pi's ExtensionContext (read-only). */
export function readSessionContext(ctx) {
  const sm = ctx?.sessionManager;
  let header = null;
  try {
    header = typeof sm?.getHeader === "function" ? sm.getHeader() : null;
  } catch {
    header = null;
  }
  let sessionId = null;
  let sessionFile = null;
  let cwd = null;
  try {
    sessionId = safeString(sm?.getSessionId?.());
  } catch {
    sessionId = null;
  }
  try {
    sessionFile = safeString(sm?.getSessionFile?.());
  } catch {
    sessionFile = null;
  }
  try {
    cwd = safeString(sm?.getCwd?.());
  } catch {
    cwd = null;
  }
  sessionId = sessionId || safeString(header?.id);
  cwd = safeString(ctx?.cwd) || cwd || safeString(header?.cwd);
  const parentSessionRaw = safeString(header?.parentSession);
  const parentSessionId = parseParentSessionId(parentSessionRaw);
  return {
    sessionId,
    sessionFile,
    parentSessionRaw,
    parentSessionId,
    cwd,
    header,
  };
}

function baseEventFields() {
  return {
    id: null,
    idempotency_key: null,
    occurred_at: null,
    source: "pi",
    adapter_id: ADAPTER_ID,
    adapter_version: "0.1.0",
    adapter_schema_version: ADAPTER_SCHEMA_VERSION,
    provider_id: null,
    provider_endpoint: null,
    model_id: null,
    model_version: null,
    agent_id: "pi",
    agent_version: null,
    agent_role: null,
    project_id: null,
    cwd: null,
    session_id: null,
    parent_session_id: null,
    agent_instance_id: null,
    task_id: null,
    agent_vendor: null,
    agent_application: "Pi",
    model_provider: null,
    inference_endpoint: null,
    model_identifier: null,
    billing_provider: null,
    input_tokens: null,
    output_tokens: null,
    reasoning_tokens: null,
    cache_read_tokens: null,
    cache_write_tokens: null,
    request_count: 1,
    duration_ms: null,
    ttft_ms: null,
    tokens_per_second: null,
    actual_cost_nanos: null,
    estimated_cost_nanos: null,
    currency: null,
    billing_source: "unknown",
    cost_provenance: "unknown",
    cost_confidence: "unknown",
    allowance_consumption: null,
    usage_metadata_json: null,
    raw_source_json: null,
    completeness: "unknown",
  };
}

/**
 * Map a Pi `message_end` event for an assistant message.
 *
 * @param {object} args
 * @param {{ type?: string, message?: any }} args.event - MessageEndEvent
 * @param {object} args.ctx - ExtensionContext
 * @param {number} [args.now] - fallback clock in ms (tests)
 * @param {string | null} [args.piVersion]
 * @returns {object | null} canonical UsageEvent or null when not an assistant message
 */
export function mapAssistantMessageEnd({ event, ctx, now = Date.now(), piVersion = null }) {
  const message = event?.message;
  if (!message || typeof message !== "object" || message.role !== "assistant") return null;

  const info = readSessionContext(ctx);
  const messageTs = timestampToMs(message.timestamp);
  const occurredAt = msToIso(messageTs, now);
  const timestampMs = messageTs !== null ? messageTs : now;

  const usage = message.usage && typeof message.usage === "object" ? message.usage : null;
  const tokens = mapTokens(usage);
  const provider = safeString(message.provider);
  const modelRequested = safeString(message.model);
  const modelResponse = safeString(message.responseModel ?? message.response_model);
  const modelIdentifier = modelResponse || modelRequested || null;
  const modelId = modelRequested || modelResponse || null;

  const fp = computeFingerprint({
    kind: "assistant_message",
    sessionId: info.sessionId,
    parentSessionId: info.parentSessionId,
    agentInstanceId: null,
    agentRole: null,
    timestampMs,
    modelIdentifier,
    modelProvider: provider,
    responseId: safeString(message.responseId ?? message.response_id),
    entryId: null,
  });

  const cost = mapCost(usage, provider);
  const durationMs = numberOrNull(message.durationMs ?? message.duration_ms);
  const ttftMs = numberOrNull(
    message.ttftMs ?? message.ttft_ms ?? message.timeToFirstTokenMs ?? usage?.ttftMs,
  );
  const stopReason = safeString(message.stopReason ?? message.stop_reason);
  const entry = baseEventFields();
  entry.id = eventIdForFingerprint(fp.key);
  entry.idempotency_key = fp.key;
  entry.occurred_at = occurredAt;
  entry.agent_version = safeString(piVersion) || safeString(ctx?.version);
  entry.project_id = info.cwd;
  entry.cwd = info.cwd;
  entry.session_id = info.sessionId;
  entry.parent_session_id = info.parentSessionId;
  entry.model_provider = provider;
  entry.provider_id = provider;
  entry.model_identifier = modelIdentifier;
  entry.model_id = modelId;
  Object.assign(entry, tokens);
  entry.duration_ms = durationMs;
  entry.ttft_ms = ttftMs;
  entry.actual_cost_nanos = cost.actual_cost_nanos;
  entry.estimated_cost_nanos = cost.estimated_cost_nanos;
  entry.currency = cost.currency;
  entry.billing_source = cost.billing_source;
  entry.cost_provenance = cost.cost_provenance;
  entry.cost_confidence = cost.cost_confidence;
  entry.completeness = completenessFor(message, usage !== null);

  const structural = {
    kind: "assistant_message",
    source: "pi",
    event: "message_end",
    role: "assistant",
    session_id: info.sessionId,
    parent_session_id: info.parentSessionId,
    cwd: info.cwd,
    timestamp: timestampMs,
    model: modelRequested,
    provider,
    api: safeString(message.api),
    responsemodel: modelResponse,
    responseid: safeString(message.responseId ?? message.response_id),
    stop_reason: stopReason,
    duration_ms: durationMs,
    ttft_ms: ttftMs,
    thinkinglevel: safeString(message.thinkingLevel ?? message.thinking_level),
    usage: structuralUsage(usage),
    cost: structuralCost(usage),
    source_entry_id: safeString(message.entryId ?? message.entry_id),
  };

  entry.usage_metadata_json = sanitizeMetadata(structural);
  entry.raw_source_json = sanitizeMetadata(structural);
  return entry;
}

/**
 * Map a Pi `subagents:usage` event bus payload to a canonical subagent event.
 *
 * The payload carries `{ id, type, description, depth, usage, model, thinking,
 * parentAgentId, workflowId }`. `description` is intentionally never read.
 * The payload has no child session id, so `session_id` stays null and
 * `parent_session_id` holds the spawning Pi session id.
 *
 * @param {any} payload
 * @param {object} args
 * @param {{ sessionId?: string | null, cwd?: string | null }} args.parentSession
 * @param {number} [args.now]
 * @param {string | null} [args.piVersion]
 * @returns {object | null}
 */
export function mapSubagentUsage(payload, { parentSession = {}, now = Date.now(), piVersion = null } = {}) {
  if (!payload || typeof payload !== "object") return null;
  const agentInstanceId = safeString(payload.id);
  if (!agentInstanceId) return null;
  const usage = payload.usage && typeof payload.usage === "object" ? payload.usage : null;
  if (!usage && !safeString(payload.model)) return null;

  const payloadTs = timestampToMs(payload.timestamp ?? payload.time);
  const occurredAt = msToIso(payloadTs, now);
  const timestampMs = payloadTs !== null ? payloadTs : now;

  let modelProvider = null;
  let modelIdentifier = null;
  const modelRaw = safeString(payload.model);
  if (modelRaw) {
    const slash = modelRaw.indexOf("/");
    if (slash > 0 && slash < modelRaw.length - 1) {
      modelProvider = modelRaw.slice(0, slash);
      modelIdentifier = modelRaw.slice(slash + 1);
    } else {
      modelIdentifier = modelRaw;
    }
  }

  const agentRole = safeString(payload.type);
  const tokens = mapTokens(usage);
  const cost = mapCost(usage, modelProvider);
  const depth = numberOrNull(payload.depth) ?? 1;
  const parentAgentId = safeString(payload.parentAgentId ?? payload.parent_agent_id);
  const workflowId = safeString(payload.workflowId ?? payload.workflow_id);

  const fp = computeFingerprint({
    kind: "subagent_usage",
    sessionId: parentSession.sessionId || null,
    parentSessionId: null,
    agentInstanceId,
    agentRole,
    timestampMs,
    modelIdentifier,
    modelProvider,
    responseId: null,
    entryId: null,
  });

  const entry = baseEventFields();
  entry.id = eventIdForFingerprint(fp.key);
  entry.idempotency_key = fp.key;
  entry.occurred_at = occurredAt;
  entry.agent_version = safeString(piVersion);
  entry.agent_role = agentRole;
  entry.agent_instance_id = agentInstanceId;
  entry.project_id = safeString(parentSession.cwd);
  entry.cwd = safeString(parentSession.cwd);
  entry.session_id = null;
  entry.parent_session_id = safeString(parentSession.sessionId);
  entry.model_provider = modelProvider;
  entry.provider_id = modelProvider;
  entry.model_identifier = modelIdentifier;
  entry.model_id = modelIdentifier;
  Object.assign(entry, tokens);
  entry.actual_cost_nanos = cost.actual_cost_nanos;
  entry.estimated_cost_nanos = cost.estimated_cost_nanos;
  entry.currency = cost.currency;
  entry.billing_source = cost.billing_source;
  entry.cost_provenance = cost.cost_provenance;
  entry.cost_confidence = cost.cost_confidence;
  entry.completeness = usage ? "complete" : "unknown";

  const structural = {
    kind: "subagent_usage",
    source: "pi",
    event: "subagents:usage",
    type: "subagent",
    agent_id: "pi",
    agent_role: agentRole,
    agent_instance_id: agentInstanceId,
    parent_agent_id: parentAgentId,
    parent_session_id: safeString(parentSession.sessionId),
    depth,
    workflow_id: workflowId,
    timestamp: timestampMs,
    model: modelRaw,
    model_provider: modelProvider,
    model_identifier: modelIdentifier,
    thinking: safeString(payload.thinking),
    requested_thinking: safeString(payload.requestedThinking ?? payload.requested_thinking),
    usage: structuralUsage(usage),
    cost: structuralCost(usage),
  };

  entry.usage_metadata_json = sanitizeMetadata(structural);
  entry.raw_source_json = sanitizeMetadata(structural);
  return entry;
}
