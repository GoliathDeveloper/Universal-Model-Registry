import test from "node:test";
import assert from "node:assert/strict";
import { appendFileSync, existsSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { TelemetryEmitter } from "../src/emitter.js";
import { loadConfig } from "../src/config.js";
import { Spool } from "../src/spool.js";

function tempDir(t) {
  const dir = mkdtempSync(join(tmpdir(), "umr-usage-emitter-test-"));
  t.after(() => {
    try {
      rmSync(dir, { recursive: true, force: true });
    } catch {
      // ignore
    }
  });
  return dir;
}

function makeConfig(dir, overrides = {}) {
  return {
    ...loadConfig({}, {}),
    spoolPath: join(dir, "spool.jsonl"),
    endpoint: "http://127.0.0.1:8787/api/v1/usage/events",
    batchSize: 32,
    flushMs: 60000,
    requestTimeoutMs: 500,
    maxQueue: 100,
    retryBaseMs: 5000,
    retryMaxMs: 60000,
    ...overrides,
  };
}

function makeEvent(n, extra = {}) {
  return {
    id: `pi-evt-${n}`,
    idempotency_key: `pi:session-${n}:key-${n}`,
    occurred_at: "2026-12-20T10:00:00.123Z",
    source: "pi",
    adapter_id: "pi-extension",
    agent_id: "pi",
    input_tokens: 10 + n,
    output_tokens: 5,
    usage_metadata_json: { kind: "assistant_message" },
    ...extra,
  };
}

function okFetchRecorder() {
  const calls = [];
  const fetch = async (url, init) => {
    calls.push({ url, init, body: JSON.parse(init.body) });
    return { ok: true, status: 200, text: async () => "{}" };
  };
  return { calls, fetch };
}

test("batches events into POST with confirm:true and clears on 2xx", async (t) => {
  const dir = tempDir(t);
  const config = makeConfig(dir, { batchSize: 2 });
  const { calls, fetch } = okFetchRecorder();
  const emitter = new TelemetryEmitter(config, { fetch });
  t.after(() => emitter.stop());

  assert.equal(emitter.add(makeEvent(1)), true);
  assert.equal(emitter.add(makeEvent(2)), true);
  const result = await emitter.flush();

  assert.equal(result.failed, false);
  assert.equal(result.sent, 2);
  assert.equal(calls.length, 1);
  assert.equal(calls[0].url, "http://127.0.0.1:8787/api/v1/usage/events");
  assert.equal(calls[0].init.method, "POST");
  assert.equal(calls[0].init.headers["content-type"], "application/json");
  assert.equal(calls[0].body.confirm, true);
  assert.deepEqual(calls[0].body.events.map((e) => e.id), ["pi-evt-1", "pi-evt-2"]);
  assert.equal(existsSync(config.spoolPath), false);
  assert.equal(emitter.queueDepth(), 0);
});

test("duplicate event keys are dropped in memory", async (t) => {
  const dir = tempDir(t);
  const config = makeConfig(dir);
  const { calls, fetch } = okFetchRecorder();
  const emitter = new TelemetryEmitter(config, { fetch });
  t.after(() => emitter.stop());

  assert.equal(emitter.add(makeEvent(1)), true);
  assert.equal(emitter.add(makeEvent(1)), false);
  assert.equal(emitter.queueDepth(), 1);
  await emitter.flush();
  assert.equal(calls.length, 1);
  assert.equal(calls[0].body.events.length, 1);
});

test("HTTP failure spools events as JSONL without throwing, retry flushes them", async (t) => {
  const dir = tempDir(t);
  const config = makeConfig(dir);
  let fail = true;
  const calls = [];
  const fetch = async (url, init) => {
    calls.push({ url, init, body: JSON.parse(init.body) });
    if (fail) return { ok: false, status: 503, text: async () => "unavailable" };
    return { ok: true, status: 200, text: async () => "{}" };
  };
  const emitter = new TelemetryEmitter(config, { fetch });
  t.after(() => emitter.stop());

  emitter.add(makeEvent(1));
  const failedResult = await emitter.flush();
  assert.equal(failedResult.failed, true);
  assert.equal(emitter.queueDepth(), 0);
  assert.equal(existsSync(config.spoolPath), true);
  const lines = readFileSync(config.spoolPath, "utf8").trim().split("\n");
  assert.equal(lines.length, 1);
  assert.deepEqual(JSON.parse(lines[0]), makeEvent(1));

  fail = false;
  const retryResult = await emitter.flush();
  assert.equal(retryResult.failed, false);
  assert.equal(retryResult.sent, 1);
  assert.equal(calls.length, 2);
  assert.equal(calls[1].body.confirm, true);
  assert.equal(calls[1].body.events[0].idempotency_key, "pi:session-1:key-1");
  assert.equal(existsSync(config.spoolPath), false);
});

test("fetch throwing never propagates and spools events", async (t) => {
  const dir = tempDir(t);
  const config = makeConfig(dir);
  const fetch = async () => {
    throw new Error("ECONNREFUSED");
  };
  const emitter = new TelemetryEmitter(config, { fetch });
  t.after(() => emitter.stop());

  emitter.add(makeEvent(7));
  const result = await emitter.flush();
  assert.equal(result.failed, true);
  assert.equal(emitter.spoolDepth(), 1);
  assert.equal(existsSync(config.spoolPath), true);
});

test("timeout aborts the request, spools, and resolves", async (t) => {
  const dir = tempDir(t);
  const config = makeConfig(dir, { requestTimeoutMs: 80 });
  const fetch = () => new Promise(() => {});
  const emitter = new TelemetryEmitter(config, { fetch });
  t.after(() => emitter.stop());

  emitter.add(makeEvent(9));
  const result = await emitter.flush();
  assert.equal(result.failed, true);
  assert.equal(existsSync(config.spoolPath), true);
  assert.equal(emitter.spoolDepth(), 1);
});

test("bounded queue spills overflow to spool and pending events flush synchronously on shutdown", async (t) => {
  const dir = tempDir(t);
  const config = makeConfig(dir, { maxQueue: 2 });
  const { calls, fetch } = okFetchRecorder();
  const emitter = new TelemetryEmitter(config, { fetch });
  t.after(() => emitter.stop());

  emitter.add(makeEvent(1));
  emitter.add(makeEvent(2));
  emitter.add(makeEvent(3));
  assert.equal(emitter.queueDepth(), 2);
  assert.equal(emitter.spoolDepth(), 1);

  emitter.spoolPendingSync();
  assert.equal(emitter.queueDepth(), 0);
  const spooled = new Spool(config.spoolPath).readEvents();
  assert.deepEqual(spooled.map((e) => e.id), ["pi-evt-1", "pi-evt-2", "pi-evt-3"]);

  // Nothing was sent by spooling itself.
  assert.equal(calls.length, 0);
  await emitter.flush();
  assert.equal(calls.length, 1);
  assert.equal(calls[0].body.events.length, 3);
});

test("spool tolerates malformed lines and caps entries", (t) => {
  const dir = tempDir(t);
  const path = join(dir, "spool.jsonl");
  const spool = new Spool(path, { maxEntries: 2 });
  spool.writeEvents([makeEvent(1), makeEvent(2), { broken: false }, makeEvent(3)]);
  const events = spool.readEvents();
  assert.equal(events.length, 2);
  assert.deepEqual(events.map((e) => e.id), ["pi-evt-2", "pi-evt-3"]);
  // Append a corrupt line manually and ensure read is tolerant.
  const raw = readFileSync(path, "utf8");
  appendFileSync(path, "{not-json\n");
  assert.ok(readFileSync(path, "utf8").startsWith(raw));
  assert.equal(spool.readEvents().length, 2);
});
