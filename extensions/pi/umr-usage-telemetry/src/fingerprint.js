/**
 * Deterministic idempotency fingerprint shared with the Pi JSONL importer.
 *
 * The Pi JSONL importer convention is `pi:<session_id>:<entry_id>`. A live
 * `message_end` hook does not receive the session entry id (Pi persists the
 * entry after `message_end` fires), so the extension derives a stable surrogate
 * entry key from the structural fields that are present both live and in the
 * persisted JSONL entry: role/type, message timestamp (ms), model, provider,
 * response id (when present), session/parent ids and the optional entry id if a
 * caller supplies one. The importer is expected to use the same rule for
 * extension-captured events (or reconcile on this structural fingerprint).
 */
import { createHash } from "node:crypto";

export const ADAPTER_ID = "pi-extension";
export const ADAPTER_SCHEMA_VERSION = "1";

function stableStringify(value) {
  if (value === null || typeof value !== "object") return JSON.stringify(value);
  if (Array.isArray(value)) {
    return `[${value.map((v) => stableStringify(v)).join(",")}]`;
  }
  const keys = Object.keys(value).sort();
  return `{${keys
    .map((k) => `${JSON.stringify(k)}:${stableStringify(value[k])}`)
    .join(",")}}`;
}

function normalizeTimestampMs(value) {
  if (typeof value === "number" && Number.isFinite(value)) return Math.trunc(value);
  if (typeof value === "string" && value) {
    const parsed = Date.parse(value);
    if (Number.isFinite(parsed)) return parsed;
  }
  return null;
}

/**
 * Compute the shared fingerprint for one structural usage event.
 *
 * @param {object} parts
 * @param {string} parts.kind - "assistant_message" | "subagent_usage" | ...
 * @param {string} [parts.sessionId]
 * @param {string | null} [parts.parentSessionId]
 * @param {string | null} [parts.agentInstanceId]
 * @param {string | null} [parts.agentRole]
 * @param {number | string | null} [parts.timestampMs]
 * @param {string | null} [parts.modelIdentifier]
 * @param {string | null} [parts.modelProvider]
 * @param {string | null} [parts.responseId]
 * @param {string | null} [parts.entryId]
 * @returns {{ key: string, hex: string, sourceKey: string }}
 */
export function computeFingerprint(parts = {}) {
  const timestampMs = normalizeTimestampMs(parts.timestampMs);
  const payload = {
    v: 1,
    adapter: "pi",
    kind: parts.kind || "assistant_message",
    session_id: parts.sessionId || "",
    parent_session_id: parts.parentSessionId || "",
    agent_instance_id: parts.agentInstanceId || "",
    agent_role: parts.agentRole || "",
    timestamp_ms: timestampMs === null ? "" : timestampMs,
    model_identifier: parts.modelIdentifier || "",
    model_provider: parts.modelProvider || "",
    response_id: parts.responseId || "",
    source_entry_id: parts.entryId || "",
  };
  const hex = createHash("sha256").update(stableStringify(payload)).digest("hex");
  const sourceKey = hex.slice(0, 32);
  const sessionSegment = parts.sessionId || "unknown-session";
  return {
    key: `pi:${sessionSegment}:${sourceKey}`,
    hex,
    sourceKey,
  };
}

/** Deterministic event id derived from the fingerprint (server may also assign one). */
export function eventIdForFingerprint(key) {
  const hex = createHash("sha256").update(String(key)).digest("hex").slice(0, 32);
  return `pi-evt-${hex}`;
}
