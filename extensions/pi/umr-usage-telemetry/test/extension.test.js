import test from "node:test";
import assert from "node:assert/strict";
import { existsSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

import { createExtension } from "../index.js";
import { loadConfig } from "../src/config.js";

function tempDir(t) {
  const dir = mkdtempSync(join(tmpdir(), "umr-usage-ext-test-"));
  t.after(() => {
    try {
      rmSync(dir, { recursive: true, force: true });
    } catch {
      // ignore
    }
  });
  return dir;
}

function createBus() {
  const listeners = new Map();
  return {
    on(name, fn) {
      if (!listeners.has(name)) listeners.set(name, []);
      listeners.get(name).push(fn);
      return () => {
        const arr = listeners.get(name) || [];
        const idx = arr.indexOf(fn);
        if (idx >= 0) arr.splice(idx, 1);
      };
    },
    emit(name, payload) {
      for (const fn of [...(listeners.get(name) || [])]) fn(payload);
    },
  };
}

function makeFakePi(bus = createBus()) {
  const handlers = new Map();
  return {
    handlers,
    bus,
    on(name, fn) {
      if (!handlers.has(name)) handlers.set(name, []);
      handlers.get(name).push(fn);
    },
    events: {
      on: (name, fn) => bus.on(name, fn),
      emit: (name, payload) => bus.emit(name, payload),
    },
  };
}

function makeCtx({
  sessionId = "11111111-2222-3333-4444-555555555555",
  cwd = "/Users/example/Projects/example",
  parentSession = undefined,
  sessionFile = `/Users/example/.pi/agent/sessions/--Users-example-Projects-example--/2026-12-20T10-00-00-000Z_${sessionId}.jsonl`,
} = {}) {
  const header = {
    type: "session",
    version: 3,
    id: sessionId,
    timestamp: "2026-12-20T10:00:00.000Z",
    cwd,
    ...(parentSession ? { parentSession } : {}),
  };
  return {
    cwd,
    sessionManager: {
      getSessionId: () => sessionId,
      getSessionFile: () => sessionFile,
      getCwd: () => cwd,
      getHeader: () => header,
    },
  };
}

function baseConfig(dir) {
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
  };
}

function makeAssistantMessage(overrides = {}) {
  return {
    role: "assistant",
    api: "anthropic-messages",
    provider: "anthropic",
    model: "claude-sonnet-4-5",
    responseModel: "claude-sonnet-4-5-20250929",
    responseId: "resp_example_001",
    stopReason: "stop",
    timestamp: 1797760800123,
    durationMs: 1500,
    usage: {
      input: 1200,
      output: 300,
      reasoning: 120,
      cacheRead: 800,
      cacheWrite: 0,
      totalTokens: 2300,
      cost: {
        input: 0.0036,
        output: 0.0045,
        cacheRead: 0.00024,
        cacheWrite: 0,
        total: 0.0123,
        totalFromProvider: true,
      },
    },
    content: [{ type: "text", text: "CANARY_PROMPT_DO_NOT_LEAK" }],
    ...overrides,
  };
}

test("extension end-to-end: message_end -> batched confirm POST, content-free", async (t) => {
  const dir = tempDir(t);
  const pi = makeFakePi();
  const calls = [];
  const fetch = async (url, init) => {
    calls.push({ url, init, body: JSON.parse(init.body) });
    return { ok: true, status: 200, text: async () => "{}" };
  };
  const ext = createExtension(pi, {
    config: baseConfig(dir),
    fetch,
    now: 1797760801000,
  });
  t.after(() => ext.emitter.stop());

  const ctx = makeCtx();
  await pi.handlers.get("session_start")[0]({ type: "session_start", reason: "startup" }, ctx);
  await pi.handlers.get("message_end")[0](
    { type: "message_end", message: makeAssistantMessage() },
    ctx,
  );
  const result = await ext.emitter.flush();

  assert.equal(result.failed, false);
  assert.equal(result.sent, 1);
  assert.equal(calls.length, 1);
  assert.equal(calls[0].body.confirm, true);
  assert.equal(calls[0].body.events.length, 1);
  const emitted = calls[0].body.events[0];
  assert.equal(emitted.session_id, ctx.sessionManager.getSessionId());
  assert.equal(emitted.input_tokens, 1200);
  assert.equal(emitted.adapter_id, "pi-extension");
  const requestBody = calls[0].init.body;
  assert.ok(!requestBody.includes("CANARY_PROMPT_DO_NOT_LEAK"));
});

test("extension offline: failed POST spools JSONL without prompt text, retry clears it", async (t) => {
  const dir = tempDir(t);
  const pi = makeFakePi();
  let fail = true;
  const calls = [];
  const fetch = async (url, init) => {
    calls.push({ url, init, body: JSON.parse(init.body) });
    if (fail) throw new Error("connection refused");
    return { ok: true, status: 200, text: async () => "{}" };
  };
  const config = baseConfig(dir);
  const ext = createExtension(pi, { config, fetch, now: 1797760801000 });
  t.after(() => ext.emitter.stop());

  const ctx = makeCtx();
  await pi.handlers.get("session_start")[0]({ type: "session_start", reason: "startup" }, ctx);
  await pi.handlers.get("message_end")[0](
    { type: "message_end", message: makeAssistantMessage() },
    ctx,
  );
  // agent_end triggers flush; ensure it never throws even when offline.
  await pi.handlers.get("agent_end")[0]({ type: "agent_end" }, ctx);
  await ext.emitter.flush();

  assert.equal(existsSync(config.spoolPath), true);
  const spoolRaw = readFileSync(config.spoolPath, "utf8");
  assert.ok(!spoolRaw.includes("CANARY_PROMPT_DO_NOT_LEAK"));
  const spooled = spoolRaw.trim().split("\n").map((l) => JSON.parse(l));
  assert.equal(spooled.length, 1);
  assert.equal(spooled[0].idempotency_key.startsWith("pi:11111111"), true);

  fail = false;
  const retry = await ext.emitter.flush();
  assert.equal(retry.failed, false);
  assert.equal(retry.sent, 1);
  assert.equal(existsSync(config.spoolPath), false);
  const lastCall = calls[calls.length - 1];
  assert.equal(lastCall.body.confirm, true);
  assert.ok(!lastCall.init.body.includes("CANARY_PROMPT_DO_NOT_LEAK"));
});

test("extension emits subagents:usage payload without description text", async (t) => {
  const dir = tempDir(t);
  const pi = makeFakePi();
  const calls = [];
  const fetch = async (url, init) => {
    calls.push({ url, init, body: JSON.parse(init.body) });
    return { ok: true, status: 200, text: async () => "{}" };
  };
  const ext = createExtension(pi, { config: baseConfig(dir), fetch, now: 1797760840000 });
  t.after(() => ext.emitter.stop());

  const ctx = makeCtx();
  await pi.handlers.get("session_start")[0]({ type: "session_start", reason: "startup" }, ctx);
  pi.events.emit("subagents:usage", {
    id: "ag_explore_1",
    type: "explorer",
    description: "CANARY_SUBAGENT_DESCRIPTION",
    depth: 2,
    model: "openrouter/openai/gpt-5-mini",
    thinking: "medium",
    parentAgentId: "ag_parent_0",
    workflowId: "wf_123",
    usage: {
      input: 400,
      output: 80,
      cacheRead: 100,
      cacheWrite: 20,
      totalTokens: 600,
      cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0.001 },
    },
  });
  const result = await ext.emitter.flush();
  assert.equal(result.sent, 1);
  const emitted = calls[0].body.events[0];
  assert.equal(emitted.agent_instance_id, "ag_explore_1");
  assert.equal(emitted.agent_role, "explorer");
  assert.equal(emitted.parent_session_id, ctx.sessionManager.getSessionId());
  assert.equal(emitted.usage_metadata_json.depth, 2);
  assert.equal(emitted.usage_metadata_json.workflow_id, "wf_123");
  assert.ok(!calls[0].init.body.includes("CANARY_SUBAGENT_DESCRIPTION"));
});

test("handlers never throw on malformed events or broken context", async (t) => {
  const dir = tempDir(t);
  const pi = makeFakePi();
  const fetch = async () => {
    throw new Error("offline");
  };
  const ext = createExtension(pi, { config: baseConfig(dir), fetch });
  t.after(() => ext.emitter.stop());

  const messageEnd = pi.handlers.get("message_end")[0];
  // User message: ignored, no return value.
  assert.equal(
    await messageEnd({ type: "message_end", message: { role: "user", content: "hi" } }, {}),
    undefined,
  );
  // Malformed event/context must not throw.
  assert.doesNotThrow(() => messageEnd(null, null));
  assert.doesNotThrow(() => messageEnd({ message: undefined }, { sessionManager: { getHeader() { throw new Error("boom"); } } }));
  // Assistant message with throwing ctx still handled safely.
  assert.doesNotThrow(() =>
    messageEnd(
      { type: "message_end", message: makeAssistantMessage() },
      { sessionManager: { getHeader() { throw new Error("boom"); } } },
    ),
  );
  await pi.handlers.get("session_shutdown")[0]({ type: "session_shutdown", reason: "quit" }, {});
});

test("subagent child session suppresses duplicate subagents:usage fallback when extension is loaded there", async (t) => {
  const dir = tempDir(t);
  const bus = createBus();
  const rootPi = makeFakePi(bus);
  const childPi = makeFakePi(bus);

  const rootExt = createExtension(rootPi, {
    config: baseConfig(dir),
    fetch: async () => ({ ok: true, status: 200, text: async () => "{}" }),
    now: 1797760850000,
  });
  const childExt = createExtension(childPi, {
    config: baseConfig(join(dir, "child")),
    fetch: async () => ({ ok: true, status: 200, text: async () => "{}" }),
    now: 1797760850000,
  });
  t.after(() => {
    rootExt.emitter.stop();
    childExt.emitter.stop();
  });

  const rootCtx = makeCtx({ sessionId: "root-session-id" });
  await rootPi.handlers.get("session_start")[0]({ type: "session_start", reason: "startup" }, rootCtx);

  const childCtx = makeCtx({
    sessionId: "child-session-id",
    parentSession: rootCtx.sessionManager.getSessionFile(),
    sessionFile: "/Users/example/.pi/agent/sessions/--x--/root-session-id/2026-12-20T10-00-01-000Z_child-session-id.jsonl",
  });
  await childPi.handlers.get("session_start")[0]({ type: "session_start", reason: "startup" }, childCtx);
  assert.equal(childExt.getState().isSubagentChild, true);
  assert.deepEqual(rootExt.getState().childSessionFiles, [childCtx.sessionManager.getSessionFile()]);

  // pi-subagents announces the child's session file, then emits usage.
  bus.emit("subagents:created", {
    id: "ag_child_1",
    sessionFile: childCtx.sessionManager.getSessionFile(),
  });
  bus.emit("subagents:usage", {
    id: "ag_child_1",
    type: "explorer",
    depth: 1,
    model: "anthropic/claude-sonnet-4-5",
    usage: {
      input: 100,
      output: 20,
      cacheRead: 0,
      cacheWrite: 0,
      totalTokens: 120,
      cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0.001 },
    },
  });
  // Root skipped subagents:usage; child's own subagents:usage listener also skipped.
  assert.equal(rootExt.emitter.queueDepth(), 0);
  assert.equal(childExt.emitter.queueDepth(), 0);

  // Child message_end emits the primary event with child + parent ids.
  await childPi.handlers.get("message_end")[0](
    { type: "message_end", message: makeAssistantMessage({ timestamp: 1797760850123 }) },
    childCtx,
  );
  assert.equal(childExt.emitter.queueDepth(), 1);
  const result = await childExt.emitter.flush();
  assert.equal(result.sent, 1);
  const queued = childExt.emitter.queueDepth();
  assert.equal(queued, 0);
});
