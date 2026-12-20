import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, join } from "node:path";

import {
  mapAssistantMessageEnd,
  mapSubagentUsage,
  parseParentSessionId,
  readSessionContext,
} from "../src/mapping.js";
import { computeFingerprint } from "../src/fingerprint.js";

const __dirname = dirname(fileURLToPath(import.meta.url));
const EXAMPLE_EVENT_PATH = join(__dirname, "..", "examples", "event.json");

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

function assistantMessage(overrides = {}) {
  return {
    role: "assistant",
    api: "anthropic-messages",
    provider: "anthropic",
    model: "claude-sonnet-4-5",
    responseModel: "claude-sonnet-4-5-20250929",
    responseId: "resp_example_001",
    thinkingLevel: "medium",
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
    content: [
      { type: "text", text: "CANARY_ASSISTANT_COMPLETION_SECRET_TEXT" },
      { type: "thinking", thinking: "CANARY_THINKING_SECRET_TEXT" },
    ],
    ...overrides,
  };
}

test("assistant message_end maps canonical fields with provider-reported actual cost", () => {
  const ctx = makeCtx();
  const event = mapAssistantMessageEnd({
    event: { type: "message_end", message: assistantMessage() },
    ctx,
    now: 1797760801000,
  });

  assert.ok(event);
  assert.equal(event.source, "pi");
  assert.equal(event.adapter_id, "pi-extension");
  assert.equal(event.adapter_schema_version, "1");
  assert.equal(event.agent_id, "pi");
  assert.equal(event.agent_application, "Pi");
  assert.equal(event.agent_vendor, null);
  assert.equal(event.project_id, "/Users/example/Projects/example");
  assert.equal(event.cwd, "/Users/example/Projects/example");
  assert.equal(event.session_id, "11111111-2222-3333-4444-555555555555");
  assert.equal(event.parent_session_id, null);
  assert.equal(event.model_provider, "anthropic");
  assert.equal(event.provider_id, "anthropic");
  assert.equal(event.model_identifier, "claude-sonnet-4-5-20250929");
  assert.equal(event.model_id, "claude-sonnet-4-5");
  assert.equal(event.input_tokens, 1200);
  assert.equal(event.output_tokens, 300);
  assert.equal(event.reasoning_tokens, 120);
  assert.equal(event.cache_read_tokens, 800);
  assert.equal(event.cache_write_tokens, 0);
  assert.equal(event.request_count, 1);
  assert.equal(event.duration_ms, 1500);
  assert.equal(event.ttft_ms, null);
  assert.equal(event.actual_cost_nanos, 12300000);
  assert.equal(event.estimated_cost_nanos, null);
  assert.equal(event.currency, "USD");
  assert.equal(event.billing_source, "pay_as_you_go");
  assert.equal(event.cost_provenance, "provider_reported_actual");
  assert.equal(event.cost_confidence, "high");
  assert.equal(event.completeness, "complete");
  assert.equal(event.occurred_at, "2026-12-20T10:00:00.123Z");
  assert.match(event.idempotency_key, /^pi:11111111-2222-3333-4444-555555555555:[0-9a-f]{32}$/);
  assert.equal(event.id, "pi-evt-2f1bb1528cda3ab7e2fd21408667d945");
  assert.equal(event.usage_metadata_json.kind, "assistant_message");
  assert.equal(event.raw_source_json.model, "claude-sonnet-4-5");
  assert.equal(event.raw_source_json.responseid, "resp_example_001");
});

test("assistant mapping leaves absent optional tokens null (never 0) but preserves explicit zero", () => {
  const ctx = makeCtx();
  const message = assistantMessage({
    timestamp: 1797760801123,
    usage: {
      input: 50,
      output: 10,
      cacheRead: 0,
      totalTokens: 60,
      cost: {
        input: 0.0001,
        output: 0.0002,
        cacheRead: 0,
        cacheWrite: 0,
        total: 0.0003,
        totalFromProvider: false,
      },
    },
  });
  const event = mapAssistantMessageEnd({
    event: { type: "message_end", message },
    ctx,
    now: 1797760802000,
  });
  assert.equal(event.reasoning_tokens, null);
  assert.equal(event.cache_write_tokens, null);
  assert.equal(event.cache_read_tokens, 0);
  assert.equal(event.actual_cost_nanos, null);
  assert.equal(event.estimated_cost_nanos, 300000);
  assert.equal(event.currency, "USD");
  assert.equal(event.billing_source, "unknown");
  assert.equal(event.cost_provenance, "catalog_estimate");
  assert.equal(event.cost_confidence, "medium");
});

test("missing usage keeps tokens/cost null and completeness unknown", () => {
  const ctx = makeCtx();
  const message = assistantMessage({
    timestamp: 1797760802123,
    usage: undefined,
    stopReason: undefined,
  });
  delete message.usage;
  delete message.stopReason;
  const event = mapAssistantMessageEnd({
    event: { type: "message_end", message },
    ctx,
    now: 1797760803000,
  });
  assert.ok(event);
  for (const field of [
    "input_tokens",
    "output_tokens",
    "reasoning_tokens",
    "cache_read_tokens",
    "cache_write_tokens",
    "actual_cost_nanos",
    "estimated_cost_nanos",
    "currency",
  ]) {
    assert.equal(event[field], null, `${field} should be null`);
  }
  assert.equal(event.billing_source, "unknown");
  assert.equal(event.completeness, "unknown");
});

test("aborted and errored messages map interrupted/partial completeness", () => {
  const ctx = makeCtx();
  const aborted = mapAssistantMessageEnd({
    event: { type: "message_end", message: assistantMessage({ stopReason: "aborted", timestamp: 1797760810000 }) },
    ctx,
    now: 1797760811000,
  });
  assert.equal(aborted.completeness, "interrupted");
  const errored = mapAssistantMessageEnd({
    event: { type: "message_end", message: assistantMessage({ stopReason: "error", timestamp: 1797760811000 }) },
    ctx,
    now: 1797760812000,
  });
  assert.equal(errored.completeness, "partial");
});

test("local provider with no cost metadata classifies free_tier and null costs", () => {
  const ctx = makeCtx();
  const message = assistantMessage({
    provider: "ollama",
    model: "ornith15-vision-256k",
    timestamp: 1797760820000,
    usage: { input: 100, output: 20, cacheRead: 0, cacheWrite: 0, totalTokens: 120 },
  });
  const event = mapAssistantMessageEnd({
    event: { type: "message_end", message },
    ctx,
    now: 1797760821000,
  });
  assert.equal(event.model_provider, "ollama");
  assert.equal(event.input_tokens, 100);
  assert.equal(event.actual_cost_nanos, null);
  assert.equal(event.estimated_cost_nanos, null);
  assert.equal(event.currency, null);
  assert.equal(event.billing_source, "free_tier");
  assert.equal(event.cost_provenance, "free_tier");
});

test("parent session id is parsed from Pi parentSession path and surfaced", () => {
  const parentPath = "/Users/example/.pi/agent/sessions/--x--/2026-12-19T09-00-00-000Z_parent-uuid-1234.jsonl";
  assert.equal(parseParentSessionId(parentPath), "parent-uuid-1234");
  assert.equal(parseParentSessionId("bare-id"), "bare-id");
  const ctx = makeCtx({ sessionId: "child-uuid", parentSession: parentPath });
  const info = readSessionContext(ctx);
  assert.equal(info.parentSessionId, "parent-uuid-1234");
  const event = mapAssistantMessageEnd({
    event: { type: "message_end", message: assistantMessage({ timestamp: 1797760830000 }) },
    ctx,
    now: 1797760831000,
  });
  assert.equal(event.session_id, "child-uuid");
  assert.equal(event.parent_session_id, "parent-uuid-1234");
});

test("no prompt, completion or thinking text appears in serialized event", () => {
  const ctx = makeCtx();
  const event = mapAssistantMessageEnd({
    event: { type: "message_end", message: assistantMessage() },
    ctx,
    now: 1797760801000,
  });
  const serialized = JSON.stringify(event);
  assert.ok(!serialized.includes("CANARY_ASSISTANT_COMPLETION_SECRET_TEXT"));
  assert.ok(!serialized.includes("CANARY_THINKING_SECRET_TEXT"));
  assert.ok(!serialized.includes("content"));
});

test("fingerprint is stable across duplicate emission and content-only changes, changes with timestamp", () => {
  const ctx = makeCtx();
  const e1 = mapAssistantMessageEnd({
    event: { type: "message_end", message: assistantMessage() },
    ctx,
    now: 1797760801000,
  });
  const e2 = mapAssistantMessageEnd({
    event: { type: "message_end", message: assistantMessage({ content: [{ type: "text", text: "different" }] }) },
    ctx,
    now: 1797760809999,
  });
  assert.equal(e1.idempotency_key, e2.idempotency_key);
  assert.equal(e1.id, e2.id);

  const e3 = mapAssistantMessageEnd({
    event: { type: "message_end", message: assistantMessage({ timestamp: 1797760800124 }) },
    ctx,
    now: 1797760801000,
  });
  assert.notEqual(e1.idempotency_key, e3.idempotency_key);

  const duplicateFp = computeFingerprint({
    kind: "assistant_message",
    sessionId: "s1",
    timestampMs: 1234,
    modelIdentifier: "m",
    modelProvider: "p",
  });
  assert.equal(duplicateFp.key, computeFingerprint({
    kind: "assistant_message",
    sessionId: "s1",
    timestampMs: 1234,
    modelIdentifier: "m",
    modelProvider: "p",
  }).key);
});

test("non-assistant message_end is ignored", () => {
  const ctx = makeCtx();
  assert.equal(
    mapAssistantMessageEnd({
      event: { type: "message_end", message: { role: "user", content: "hi" } },
      ctx,
    }),
    null,
  );
  assert.equal(mapAssistantMessageEnd({ event: {}, ctx }), null);
});

test("subagents:usage maps child event with parent/role/depth/workflow and no description", () => {
  const event = mapSubagentUsage(
    {
      id: "ag_explore_1",
      type: "explorer",
      description: "CANARY_SUBAGENT_DESCRIPTION_PROMPT",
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
        cost: {
          input: 0,
          output: 0,
          cacheRead: 0,
          cacheWrite: 0,
          total: 0.001,
        },
      },
    },
    {
      parentSession: { sessionId: "root-session-id", cwd: "/Users/example/Projects/example" },
      now: 1797760840000,
    },
  );
  assert.ok(event);
  assert.equal(event.agent_id, "pi");
  assert.equal(event.agent_instance_id, "ag_explore_1");
  assert.equal(event.agent_role, "explorer");
  assert.equal(event.session_id, null);
  assert.equal(event.parent_session_id, "root-session-id");
  assert.equal(event.model_provider, "openrouter");
  assert.equal(event.model_identifier, "openai/gpt-5-mini");
  assert.equal(event.model_id, "openai/gpt-5-mini");
  assert.equal(event.input_tokens, 400);
  assert.equal(event.output_tokens, 80);
  assert.equal(event.cache_read_tokens, 100);
  assert.equal(event.cache_write_tokens, 20);
  assert.equal(event.reasoning_tokens, null);
  assert.equal(event.estimated_cost_nanos, 1000000);
  assert.equal(event.actual_cost_nanos, null);
  assert.equal(event.currency, "USD");
  assert.equal(event.billing_source, "unknown");
  assert.equal(event.cost_provenance, "catalog_estimate");
  assert.equal(event.completeness, "complete");
  assert.equal(event.usage_metadata_json.depth, 2);
  assert.equal(event.usage_metadata_json.workflow_id, "wf_123");
  assert.equal(event.usage_metadata_json.parent_agent_id, "ag_parent_0");
  assert.equal(event.usage_metadata_json.agent_role, "explorer");
  assert.match(event.idempotency_key, /^pi:root-session-id:[0-9a-f]{32}$/);
  const serialized = JSON.stringify(event);
  assert.ok(!serialized.includes("CANARY_SUBAGENT_DESCRIPTION_PROMPT"));
  assert.ok(!serialized.includes("description"));
});

test("example canonical event fixture has expected schema and no content fields", () => {
  const fixture = JSON.parse(readFileSync(EXAMPLE_EVENT_PATH, "utf8"));
  assert.equal(fixture.source, "pi");
  assert.equal(fixture.adapter_id, "pi-extension");
  assert.equal(fixture.agent_id, "pi");
  assert.equal(fixture.request_count, 1);
  assert.equal(typeof fixture.idempotency_key, "string");
  assert.equal(typeof fixture.occurred_at, "string");
  assert.ok(!JSON.stringify(fixture).toLowerCase().includes("prompt_text"));
  assert.ok(!JSON.stringify(fixture).toLowerCase().includes("completion_text"));
});
