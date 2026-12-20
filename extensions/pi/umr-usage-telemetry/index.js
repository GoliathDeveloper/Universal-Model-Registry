/**
 * UMR Usage Telemetry — Pi extension (Inc-3b).
 *
 * Standalone, opt-in live usage emitter for Pi sessions and pi-subagents.
 * Captures structural usage only (token counts, cost metadata, model/provider,
 * session/project/agent timing and ids) and delivers canonical UsageEvents to
 * the running UMR local API (`POST /api/v1/usage/events`) with batching,
 * offline JSONL spooling and retry. No prompt or completion content is read or
 * transmitted.
 *
 * Install by adding this directory (or index.js) to Pi's `extensions` setting
 * or by symlinking/auto-discovering it under `~/.pi/agent/extensions/`. The
 * extension uses documented Pi extension APIs only:
 *   - `pi.on("message_end")`, `pi.on("session_start")`, `pi.on("agent_end")`,
 *     `pi.on("session_shutdown")`
 *   - `ctx.sessionManager.getSessionId/getSessionFile/getHeader/getCwd`
 *   - `pi.events.on/emit` (pi-subagents `subagents:usage`, `subagents:created`,
 *     `subagents:started`)
 *
 * See `docs/extensions.md` and `docs/session-format.md` in the installed Pi
 * package, and `@tintinweb/pi-subagents` README "Events" for payload shapes.
 */
import { loadConfig } from "./src/config.js";
import { TelemetryEmitter } from "./src/emitter.js";
import {
  mapAssistantMessageEnd,
  mapSubagentUsage,
  readSessionContext,
} from "./src/mapping.js";

const BUS_SESSION_ANNOUNCE = "umr-usage:session";
const BUS_CHILD_ACK = "umr-usage:child-ack";

/**
 * Create and wire the extension against a Pi ExtensionAPI-like host.
 * Exported separately from the default factory so tests can inject a fake host,
 * config and fetch implementation.
 */
export function createExtension(pi, options = {}) {
  const config = options.config || loadConfig(options.env || process.env, options.overrides || {});
  if (!config.enabled) return null;

  const nowMs = () => {
    if (typeof options.now === "number") return options.now;
    if (typeof options.now === "function") return options.now();
    return Date.now();
  };

  const emitter = new TelemetryEmitter(config, {
    fetch: options.fetch,
    now: options.now,
  });

  const piVersion = options.piVersion ?? null;
  let currentSession = { sessionId: null, sessionFile: null, cwd: null };

  // Cross-session coordination with pi-subagents:
  // - Root session receives child session announcements and acknowledges them,
  //   so child extensions do not also emit `subagents:usage` (the child
  //   message_end is the primary, importer-compatible source with child ids).
  // - Root suppresses `subagents:usage` when the owning child session is known
  //   to have loaded this extension; otherwise the event is emitted as fallback.
  let isSubagentChild = false;
  const childSessionFiles = new Set();
  const childSessionIds = new Set();
  const agentSessionFiles = new Map();

  const rememberAgentSession = (payload) => {
    try {
      if (!payload || typeof payload !== "object") return;
      const id = typeof payload.id === "string" ? payload.id : null;
      const sessionFile = typeof payload.sessionFile === "string" ? payload.sessionFile : null;
      if (id && sessionFile) {
        agentSessionFiles.set(id, sessionFile);
        if (agentSessionFiles.size > 1024) {
          const first = agentSessionFiles.keys().next().value;
          if (first !== undefined) agentSessionFiles.delete(first);
        }
      }
    } catch {
      // ignore
    }
  };

  if (pi?.events && typeof pi.events.on === "function") {
    pi.events.on(BUS_SESSION_ANNOUNCE, (payload) => {
      try {
        if (!payload || typeof payload !== "object") return;
        const otherId = typeof payload.sessionId === "string" ? payload.sessionId : null;
        if (!otherId || otherId === currentSession.sessionId) return;
        const otherFile = typeof payload.sessionFile === "string" ? payload.sessionFile : null;
        const parentFile = typeof payload.parentSession === "string" ? payload.parentSession : null;
        const ownFile = currentSession.sessionFile;
        const matchesParent =
          (ownFile && parentFile && parentFile === ownFile) ||
          (!ownFile && !parentFile && currentSession.sessionId !== null);
        if (!matchesParent) return;
        if (otherFile) childSessionFiles.add(otherFile);
        childSessionIds.add(otherId);
        if (typeof pi.events.emit === "function") {
          pi.events.emit(BUS_CHILD_ACK, { sessionId: otherId });
        }
      } catch {
        // ignore
      }
    });

    pi.events.on(BUS_CHILD_ACK, (payload) => {
      try {
        if (payload && payload.sessionId === currentSession.sessionId) {
          isSubagentChild = true;
        }
      } catch {
        // ignore
      }
    });

    pi.events.on("subagents:created", rememberAgentSession);
    pi.events.on("subagents:started", rememberAgentSession);
  }

  if (typeof pi?.on === "function") {
    pi.on("session_start", async (_event, ctx) => {
      try {
        const info = readSessionContext(ctx);
        currentSession = {
          sessionId: info.sessionId,
          sessionFile: info.sessionFile,
          cwd: info.cwd,
        };
        if (typeof pi.events?.emit === "function") {
          pi.events.emit(BUS_SESSION_ANNOUNCE, {
            sessionId: info.sessionId,
            sessionFile: info.sessionFile,
            parentSession: info.parentSessionRaw,
          });
        }
        emitter.start();
      } catch {
        // never throw into Pi
      }
    });

    pi.on("message_end", (event, ctx) => {
      try {
        if (!event || !event.message || event.message.role !== "assistant") return undefined;
        const info = readSessionContext(ctx);
        if (info.sessionId || info.sessionFile || info.cwd) {
          currentSession = {
            sessionId: info.sessionId,
            sessionFile: info.sessionFile,
            cwd: info.cwd,
          };
        }
        const mapped = mapAssistantMessageEnd({
          event,
          ctx,
          now: nowMs(),
          piVersion,
        });
        if (mapped) emitter.add(mapped);
      } catch {
        // never throw into Pi
      }
      return undefined;
    });

    pi.on("agent_end", () => {
      try {
        emitter.flush().catch(() => {});
      } catch {
        // ignore
      }
    });

    pi.on("session_shutdown", () => {
      try {
        emitter.spoolPendingSync();
        emitter.stop();
      } catch {
        // ignore
      }
    });
  }

  const handleSubagentsUsage = (payload) => {
    try {
      if (isSubagentChild) return;
      if (payload && typeof payload === "object") {
        const id = typeof payload.id === "string" ? payload.id : null;
        const sessionFile = id ? agentSessionFiles.get(id) : null;
        if (sessionFile && childSessionFiles.has(sessionFile)) return;
      }
      const mapped = mapSubagentUsage(payload, {
        parentSession: {
          sessionId: currentSession.sessionId,
          cwd: currentSession.cwd,
        },
        now: nowMs(),
        piVersion,
      });
      if (mapped) emitter.add(mapped);
    } catch {
      // never throw into Pi
    }
  };

  if (typeof pi?.events?.on === "function") {
    pi.events.on("subagents:usage", handleSubagentsUsage);
  }

  // Flush synchronously-spooled pending events when pi-subagents tears down.
  if (typeof pi?.events?.on === "function") {
    pi.events.on("subagents:disposed", () => {
      try {
        emitter.spoolPendingSync();
      } catch {
        // ignore
      }
    });
  }

  return {
    config,
    emitter,
    handleSubagentsUsage,
    getState: () => ({
      isSubagentChild,
      childSessionFiles: [...childSessionFiles],
      childSessionIds: [...childSessionIds],
      currentSession: { ...currentSession },
    }),
  };
}

export default function umrUsageTelemetryExtension(pi) {
  createExtension(pi, {});
}
