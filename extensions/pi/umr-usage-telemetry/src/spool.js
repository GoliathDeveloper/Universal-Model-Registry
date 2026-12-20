/**
 * Offline JSONL spool for bounded local retry.
 *
 * Writes are atomic (temp file + rename) and owner-only (0600 file, 0700
 * directory). The spool only ever receives already-sanitized structural usage
 * events, never prompts/completions or credentials.
 */
import {
  chmodSync,
  existsSync,
  mkdirSync,
  readFileSync,
  renameSync,
  unlinkSync,
  writeFileSync,
} from "node:fs";
import { dirname } from "node:path";

function eventKey(event) {
  if (!event || typeof event !== "object") return null;
  if (typeof event.idempotency_key === "string" && event.idempotency_key) {
    return event.idempotency_key;
  }
  if (typeof event.id === "string" && event.id) return event.id;
  return null;
}

/** Deduplicate events by idempotency key/id, preserving first-seen order. */
export function dedupeEvents(events) {
  const out = [];
  const seen = new Set();
  for (const event of events) {
    if (!event || typeof event !== "object") continue;
    const key = eventKey(event);
    if (!key) continue;
    if (seen.has(key)) continue;
    seen.add(key);
    out.push(event);
  }
  return out;
}

export class Spool {
  constructor(path, { maxEntries = 20000 } = {}) {
    this.path = path;
    this.maxEntries = maxEntries;
  }

  readEvents() {
    try {
      if (!this.path || !existsSync(this.path)) return [];
      const text = readFileSync(this.path, "utf8");
      const events = [];
      for (const line of text.split(/\r?\n/)) {
        const trimmed = line.trim();
        if (!trimmed) continue;
        try {
          const parsed = JSON.parse(trimmed);
          if (parsed && typeof parsed === "object" && !Array.isArray(parsed)) {
            events.push(parsed);
          }
        } catch {
          // Tolerate a torn/corrupt line from a crash; never throw into Pi.
        }
      }
      return events;
    } catch {
      return [];
    }
  }

  /** Atomically replace spool contents with `events` (deduped + capped). */
  writeEvents(events) {
    try {
      const unique = dedupeEvents(events);
      const bounded =
        unique.length > this.maxEntries ? unique.slice(unique.length - this.maxEntries) : unique;
      if (!this.path) return;
      if (bounded.length === 0) {
        if (existsSync(this.path)) {
          try {
            unlinkSync(this.path);
          } catch {
            // ignore
          }
        }
        return;
      }
      const dir = dirname(this.path);
      mkdirSync(dir, { recursive: true, mode: 0o700 });
      const body = `${bounded.map((e) => JSON.stringify(e)).join("\n")}\n`;
      const tmp = `${this.path}.${process.pid}.${Date.now()}.tmp`;
      writeFileSync(tmp, body, { mode: 0o600 });
      renameSync(tmp, this.path);
      try {
        chmodSync(this.path, 0o600);
      } catch {
        // best effort on filesystems without POSIX modes
      }
    } catch {
      // Spooling is best effort; never throw into the Pi host.
    }
  }

  clear() {
    this.writeEvents([]);
  }

  size() {
    return this.readEvents().length;
  }
}
