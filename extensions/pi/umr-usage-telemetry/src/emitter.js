/**
 * Batched, idempotent delivery of canonical usage events to UMR's local API.
 *
 * - Events are queued in memory and posted as `{ "confirm": true, "events": [...] }`.
 * - Any non-2xx response, network error or timeout moves the pending batch to the
 *   offline JSONL spool and schedules an exponential-backoff retry.
 * - The spool is drained on startup / later flushes.
 * - All failures are swallowed: this code must never throw into Pi.
 */
import { Spool, dedupeEvents } from "./spool.js";

function eventKey(event) {
  if (!event || typeof event !== "object") return null;
  if (typeof event.idempotency_key === "string" && event.idempotency_key) {
    return event.idempotency_key;
  }
  if (typeof event.id === "string" && event.id) return event.id;
  return null;
}

export class TelemetryEmitter {
  /**
   * @param {object} config
   * @param {object} [deps]
   * @param {Function} [deps.fetch]
   * @param {number | (() => number)} [deps.now]
   * @param {Spool} [deps.spool]
   */
  constructor(config, deps = {}) {
    this.config = config;
    this.fetchImpl =
      deps.fetch || (typeof globalThis.fetch === "function" ? globalThis.fetch.bind(globalThis) : null);
    this.now = typeof deps.now === "function" ? deps.now : () => Date.now();
    this.spool = deps.spool || new Spool(config.spoolPath, { maxEntries: config.maxSpoolEntries });
    this.queue = [];
    this.seenKeys = new Map();
    this.maxSeenKeys = 4096;
    this.timer = null;
    this.retryTimer = null;
    this.backoffAttempt = 0;
    this.flushPromise = null;
    this.stopped = false;
    this.stats = { sent: 0, failed: 0, spooled: 0, droppedSeen: 0 };
  }

  _rememberKey(key) {
    if (!key) return false;
    if (this.seenKeys.has(key)) return true;
    this.seenKeys.set(key, true);
    if (this.seenKeys.size > this.maxSeenKeys) {
      const first = this.seenKeys.keys().next().value;
      if (first !== undefined) this.seenKeys.delete(first);
    }
    return false;
  }

  _unrefTimer(timer) {
    if (timer && typeof timer.unref === "function") timer.unref();
    return timer;
  }

  _clearFlushTimer() {
    if (this.timer) {
      clearTimeout(this.timer);
      this.timer = null;
    }
  }

  _clearRetryTimer() {
    if (this.retryTimer) {
      clearTimeout(this.retryTimer);
      this.retryTimer = null;
    }
  }

  _scheduleFlush(delay) {
    if (this.stopped) return;
    this._clearFlushTimer();
    this.timer = this._unrefTimer(
      setTimeout(() => {
        this.timer = null;
        this.flush().catch(() => {});
      }, Math.max(0, delay)),
    );
  }

  _scheduleRetry() {
    if (this.stopped) return;
    this._clearRetryTimer();
    const base = this.config.retryBaseMs ?? 5000;
    const max = this.config.retryMaxMs ?? 60000;
    const delay = Math.min(max, base * 2 ** Math.min(this.backoffAttempt, 8));
    this.backoffAttempt += 1;
    this.retryTimer = this._unrefTimer(
      setTimeout(() => {
        this.retryTimer = null;
        this.flush().catch(() => {});
      }, delay),
    );
  }

  /** Drain any previously spooled events and start background delivery. */
  start() {
    if (this.stopped) return;
    this.flush().catch(() => {});
  }

  /** Stop timers (does not spool; call spoolPendingSync first if needed). */
  stop() {
    this.stopped = true;
    this._clearFlushTimer();
    this._clearRetryTimer();
  }

  queueDepth() {
    return this.queue.length;
  }

  spoolDepth() {
    return this.spool.size();
  }

  /**
   * Enqueue one canonical event. Returns true when accepted for delivery.
   * Never throws.
   */
  add(event) {
    try {
      if (this.stopped || !event || typeof event !== "object") return false;
      const key = eventKey(event);
      if (this._rememberKey(key)) {
        this.stats.droppedSeen += 1;
        return false;
      }
      this.queue.push(event);
      const maxQueue = this.config.maxQueue ?? 512;
      if (this.queue.length > maxQueue) {
        const overflow = this.queue.splice(0, this.queue.length - maxQueue);
        const spooled = dedupeEvents([...this.spool.readEvents(), ...overflow]);
        this.spool.writeEvents(spooled);
        this.stats.spooled += overflow.length;
      }
      const batchSize = this.config.batchSize ?? 32;
      if (this.queue.length >= batchSize) {
        this._scheduleFlush(0);
      } else {
        this._scheduleFlush(this.config.flushMs ?? 2000);
      }
      return true;
    } catch {
      return false;
    }
  }

  /** Move all currently queued events to the spool synchronously (shutdown path). */
  spoolPendingSync() {
    try {
      const queued = this.queue;
      this.queue = [];
      if (queued.length === 0) return;
      const spooled = dedupeEvents([...this.spool.readEvents(), ...queued]);
      this.spool.writeEvents(spooled);
      this.stats.spooled += queued.length;
    } catch {
      // never throw
    }
  }

  async _postBatch(batch) {
    if (typeof this.fetchImpl !== "function") {
      throw new Error("fetch unavailable");
    }
    const timeoutMs = this.config.requestTimeoutMs ?? 3000;
    const controller = new AbortController();
    let timer = null;
    const timeout = new Promise((_, reject) => {
      timer = setTimeout(() => {
        try {
          controller.abort();
        } catch {
          // ignore
        }
        reject(new Error("request timeout"));
      }, timeoutMs);
      if (typeof timer.unref === "function") timer.unref();
    });
    try {
      const body = JSON.stringify({ confirm: true, events: batch });
      const request = this.fetchImpl(this.config.endpoint, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body,
        signal: controller.signal,
      });
      const response = await Promise.race([request, timeout]);
      if (response && response.body && typeof response.body.cancel === "function") {
        try {
          response.body.cancel().catch?.(() => {});
        } catch {
          // ignore
        }
      }
      if (response && typeof response.text === "function") {
        // Drain/discard body; never log server payloads.
        try {
          await Promise.race([response.text(), timeout]);
        } catch {
          // ignore body read errors if status already known
        }
      }
      const status = response && typeof response.status === "number" ? response.status : 0;
      const ok = response && (response.ok === true || (status >= 200 && status < 300));
      if (!ok) throw new Error(`http status ${status}`);
      return response;
    } finally {
      if (timer) clearTimeout(timer);
    }
  }

  /** One snapshot round: take current queue + spool and POST it in batches. */
  async _flushRound() {
    const snapshot = this.queue;
    this.queue = [];
    const spooled = this.spool.readEvents();
    const combined = dedupeEvents([...spooled, ...snapshot]);
    if (combined.length === 0) {
      return { sent: 0, failed: false, remaining: 0, progress: false };
    }

    this._clearFlushTimer();
    const batchSize = this.config.batchSize ?? 32;
    const maxBatchesPerRound = 16;
    let sent = 0;
    let failed = false;
    let handled = 0;
    for (let i = 0; i < combined.length; i += batchSize) {
      if (handled >= maxBatchesPerRound) break;
      const batch = combined.slice(i, i + batchSize);
      try {
        await this._postBatch(batch);
        sent += batch.length;
        handled += 1;
      } catch {
        failed = true;
        this.stats.failed += 1;
        break;
      }
    }
    const remaining = combined.slice(handled * batchSize);
    this.stats.sent += sent;

    if (remaining.length > 0) {
      this.spool.writeEvents(remaining);
      this.stats.spooled += remaining.length;
    } else {
      this.spool.clear();
    }
    return { sent, failed, remaining: remaining.length, progress: sent > 0 };
  }

  /**
   * Flush queued + spooled events. Serialized; never rejects. If another flush
   * is already running, waits for it and then drains events that arrived while
   * it was in flight so callers observe their own events delivered.
   * @returns {Promise<{sent:number, failed:boolean, remaining:number}>}
   */
  flush() {
    if (this.flushPromise) {
      return this.flushPromise.then(() => this.flush());
    }
    const run = (async () => {
      let totalSent = 0;
      let failed = false;
      for (let round = 0; round < 32; round += 1) {
        const result = await this._flushRound();
        totalSent += result.sent;
        failed = result.failed;
        if (failed) break;
        // Process events that arrived while awaiting the network or that were
        // beyond the per-round batch cap.
        if (this.queue.length === 0 && this.spool.readEvents().length === 0) break;
      }
      if (failed) {
        this._scheduleRetry();
      } else {
        this.backoffAttempt = 0;
        this._clearRetryTimer();
        if (this.queue.length > 0 || this.spool.readEvents().length > 0) {
          this._scheduleFlush(this.config.flushMs ?? 2000);
        }
      }
      return {
        sent: totalSent,
        failed,
        remaining: this.queue.length + this.spool.size(),
      };
    })().catch(() => ({ sent: 0, failed: true, remaining: this.queue.length }));
    this.flushPromise = run;
    run.then(() => {
      if (this.flushPromise === run) this.flushPromise = null;
    });
    return run;
  }
}
