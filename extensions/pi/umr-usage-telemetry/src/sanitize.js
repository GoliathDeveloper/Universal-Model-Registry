/**
 * Structural allow-list sanitizer for metadata JSON.
 *
 * Mirrors the Rust `sanitize_metadata_value` allow-list in
 * `crates/umr-usage/src/event.rs` (plus a few structural extension keys such as
 * `depth`/`source_entry_id`) so that no prompt, completion, tool output or
 * credential text can ever survive into an emitted event, even if a caller
 * accidentally passes it.
 */
export const MAX_METADATA_STRING = 256;
export const MAX_METADATA_DEPTH = 8;
export const MAX_METADATA_ARRAY = 64;

export const ALLOWED_METADATA_KEYS = new Set([
  "usage",
  "cost",
  "input",
  "output",
  "reasoning",
  "cache",
  "cache_read",
  "cache_write",
  "total",
  "total_tokens",
  "total_cost_usd",
  "total_cost",
  "totalcost",
  "cost_total",
  "input_tokens",
  "output_tokens",
  "prompt_tokens",
  "completion_tokens",
  "reasoning_tokens",
  "cache_read_input_tokens",
  "cache_creation_input_tokens",
  "cached_input_tokens",
  "reasoning_output_tokens",
  "cacheread",
  "cachewrite",
  "input_cost",
  "output_cost",
  "cache_read_cost",
  "cache_write_cost",
  "totalfromprovider",
  "total_from_provider",
  "model",
  "model_id",
  "modelid",
  "provider",
  "provider_id",
  "providerid",
  "responsemodel",
  "responseid",
  "api",
  "request_id",
  "response_id",
  "id",
  "ids",
  "session_id",
  "parent_session_id",
  "message_id",
  "agent",
  "agent_id",
  "agent_role",
  "agent_instance_id",
  "project_id",
  "task_id",
  "cwd",
  "timestamp",
  "time",
  "created",
  "completed",
  "duration_ms",
  "durationms",
  "ttft_ms",
  "tokens_per_second",
  "status",
  "stopreason",
  "stop_reason",
  "finish",
  "finish_reason",
  "billing_source",
  "list_cost",
  "estimated",
  "allowance",
  "opencode",
  "window",
  "percent",
  "resetsat",
  "resets_at",
  "rate_limit_status",
  "compatibility",
  "request",
  "response",
  "time_created",
  "time_updated",
  "time_createdms",
  "time_completedms",
  "type",
  "kind",
  "version",
  "schema_version",
  "source",
  "labels",
  "metadata",
  "details",
  "currency",
  "nanos",
  "amount",
  "session",
  "sessions",
  "subagent",
  "workflowid",
  "thinkinglevel",
  "model_provider",
  "inference_endpoint",
  "billing_provider",
  "agent_vendor",
  "agent_application",
  "model_identifier",
  "template_id",
  "unified",
  "raw",
  "provider_metadata",
  "extra",
  "price",
  "pricing",
  "tier",
  "limits",
  "context",
  "output_limit",
  "multipliers",
  "multiplier",
  "family",
  "name",
  "canonical_id",
  "release_date",
  "last_updated",
  "modalities",
  "capabilities",
  "go",
  "monthly_usage",
  "training",
  "zdr",
  "limited_regions",
  "featured",
  "recommended_api",
  "object",
  "data",
  "role",
  "mode",
  "path",
  "root",
  "tokens",
  "error",
  "error_type",
  "code",
  "retry_after",
  "item",
  "items",
  "events",
  "event",
  "subagent_type",
  "workflow_id",
  // Structural extension keys used by this emitter.
  "depth",
  "source_entry_id",
  "source_kind",
  "parent_agent_id",
  "thinking",
  "requested_thinking",
  "requestedthinking",
]);

function sanitizeInner(value, depth) {
  if (depth > MAX_METADATA_DEPTH) return null;
  if (value === null || value === undefined) return null;
  if (Array.isArray(value)) {
    return value.slice(0, MAX_METADATA_ARRAY).map((item) => {
      const v = sanitizeInner(item, depth + 1);
      return v === null ? null : v;
    });
  }
  if (typeof value === "object") {
    const out = {};
    for (const [key, val] of Object.entries(value)) {
      if (!ALLOWED_METADATA_KEYS.has(key.toLowerCase())) continue;
      const sanitized = sanitizeInner(val, depth + 1);
      if (sanitized !== null && sanitized !== undefined) out[key] = sanitized;
    }
    return out;
  }
  if (typeof value === "string") {
    return value.length > MAX_METADATA_STRING
      ? value.slice(0, MAX_METADATA_STRING)
      : value;
  }
  if (typeof value === "number") {
    return Number.isFinite(value) ? value : null;
  }
  if (typeof value === "boolean") return value;
  return null;
}

export function sanitizeMetadata(value) {
  const result = sanitizeInner(value, 0);
  return result === undefined ? null : result;
}
