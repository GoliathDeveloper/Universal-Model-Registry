/**
 * Configuration for the UMR Pi usage telemetry extension.
 *
 * Everything is configurable through environment variables so the extension
 * needs no Pi settings changes beyond being listed in `extensions` (or being
 * auto-discovered under ~/.pi/agent/extensions/). Defaults are safe and local.
 */
import { homedir } from "node:os";
import { join } from "node:path";

export const DEFAULT_API_BASE = "http://127.0.0.1:8787";
export const DEFAULT_EVENTS_PATH = "/api/v1/usage/events";

function envBool(value, fallback) {
  if (value === undefined || value === null || value === "") return fallback;
  const v = String(value).trim().toLowerCase();
  if (["0", "false", "off", "no", "disabled"].includes(v)) return false;
  if (["1", "true", "on", "yes", "enabled"].includes(v)) return true;
  return fallback;
}

function envInt(value, fallback, min, max) {
  if (value === undefined || value === null || value === "") return fallback;
  const n = Number.parseInt(String(value), 10);
  if (!Number.isFinite(n)) return fallback;
  return Math.min(max, Math.max(min, n));
}

/**
 * @param {Record<string, string | undefined>} [env]
 * @param {Record<string, any>} [overrides]
 */
export function loadConfig(env = process.env, overrides = {}) {
  const e = env || {};
  const base = String(e.UMR_API_BASE || DEFAULT_API_BASE).replace(/\/+$/, "");
  const rawEndpoint = overrides.endpoint || e.UMR_USAGE_ENDPOINT || DEFAULT_EVENTS_PATH;
  const endpoint = /^https?:\/\//i.test(rawEndpoint)
    ? rawEndpoint
    : `${base}${rawEndpoint.startsWith("/") ? "" : "/"}${rawEndpoint}`;

  const spoolPath =
    overrides.spoolPath ||
    e.UMR_USAGE_SPOOL ||
    join(homedir(), ".config", "umr", "pi-usage-spool.jsonl");

  return {
    enabled: overrides.enabled !== undefined
      ? Boolean(overrides.enabled)
      : envBool(e.UMR_USAGE_TELEMETRY, true),
    endpoint,
    apiBase: base,
    spoolPath,
    batchSize: overrides.batchSize ?? envInt(e.UMR_USAGE_BATCH_SIZE, 32, 1, 500),
    flushMs: overrides.flushMs ?? envInt(e.UMR_USAGE_FLUSH_MS, 2000, 0, 60000),
    requestTimeoutMs:
      overrides.requestTimeoutMs ??
      envInt(e.UMR_USAGE_REQUEST_TIMEOUT_MS, 3000, 100, 60000),
    maxQueue: overrides.maxQueue ?? envInt(e.UMR_USAGE_MAX_QUEUE, 512, 1, 100000),
    maxSpoolEntries:
      overrides.maxSpoolEntries ?? envInt(e.UMR_USAGE_MAX_SPOOL_ENTRIES, 20000, 1, 1000000),
    retryBaseMs: overrides.retryBaseMs ?? envInt(e.UMR_USAGE_RETRY_BASE_MS, 5000, 100, 60000),
    retryMaxMs: overrides.retryMaxMs ?? envInt(e.UMR_USAGE_RETRY_MAX_MS, 60000, 100, 300000),
  };
}
