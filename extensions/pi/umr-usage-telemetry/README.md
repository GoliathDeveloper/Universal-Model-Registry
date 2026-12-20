# UMR Usage Telemetry — Pi extension (Inc-3b)

A standalone, opt-in Pi extension that captures **structural inference usage** live
from Pi sessions and `@tintinweb/pi-subagents` and sends canonical `UsageEvent`
records to the local UMR API:

```
POST {UMR_API_BASE}/api/v1/usage/events
{ "confirm": true, "events": [ <UsageEvent>, ... ] }
```

It does not modify Pi core or Pi configuration. It reads only documented Pi
extension APIs (`message_end`, `session_start`, `agent_end`,
`session_shutdown`, `ctx.sessionManager.*`, `pi.events`) and the documented
`pi-subagents` event bus (`subagents:usage`, `subagents:created`,
`subagents:started`, `subagents:disposed`). No npm dependencies; Node built-ins
only (Node >= 20).

The historical Pi session JSONL importer (Inc-3a) remains the canonical source
for past sessions. This extension provides low-latency live capture and shares a
deterministic fingerprint convention with the importer so re-emitted/re-imported
events deduplicate.

## Files

| Path | Purpose |
|------|---------|
| `index.js` | Pi extension factory (ESM default export) wiring hooks and bus events |
| `src/config.js` | Environment-variable/override configuration |
| `src/mapping.js` | Pure Pi event -> canonical `UsageEvent` mapping |
| `src/fingerprint.js` | Deterministic idempotency fingerprint (`node:crypto` sha256) |
| `src/sanitize.js` | Structural metadata allow-list (no prompts/completions) |
| `src/spool.js` | Atomic owner-only JSONL offline spool |
| `src/emitter.js` | Batching, `confirm: true` POST, spool/retry/backoff, bounded queue |
| `examples/event.json` | Sanitized synthetic canonical event fixture |
| `test/*.test.js` | `node:test` suite (mapping, content-free canary, emitter, extension) |

## Supported Pi / extension API

Verified against installed Pi 1.10.0 docs (`docs/extensions.md`,
`docs/session-format.md`, `docs/message-types.md`, `dist/core/extensions/types.d.ts`)
and installed `@tintinweb/pi-subagents` (`README.md` "Events",
`docs/rpc.md`, `src/index.ts`, `src/usage.ts`):

- Extension shape: TypeScript/JavaScript module with a default factory
  `export default function (pi: ExtensionAPI) { ... }`.
- Hooks used:
  - `pi.on("message_end", ...)`: `event.message` is the finalized `AgentMessage`.
    Assistant messages carry `role: "assistant"`, `provider`, `model`,
    `responseModel?`, `responseId?`, `api`, `stopReason`, `timestamp` (Unix ms),
    `usage: { input, output, cacheRead, cacheWrite, reasoning?, totalTokens,
    cost: { input, output, cacheRead, cacheWrite, total, totalFromProvider? } }`.
    `message_end` fires **before** Pi persists the session entry, so the session
    entry id is not available in the hook (see Limitations).
  - `pi.on("session_start", ...)`: seeds session id/file/cwd/parent from
    `ctx.sessionManager.getSessionId()/getSessionFile()/getHeader()/getCwd()` and
    drains any offline spool.
  - `pi.on("agent_end", ...)`: opportunistic non-blocking flush.
  - `pi.on("session_shutdown", ...)`: synchronously spills queued events to the
    spool before Pi exits, then stops timers.
  - `pi.events.on("subagents:usage", ...)`: payload `{ id, type, description,
    depth, usage, model, thinking, parentAgentId?, workflowId? }`. `model` is
    `"provider/id"`; `usage` is a Pi `Usage` object. `description` is never read.
  - `pi.events.on("subagents:created" / "subagents:started")`:
    `{ id, sessionFile? }` used only to link an agent id to its child session
    file for duplicate suppression.
  - `pi.events.on("subagents:disposed")`: synchronous spool spill for
    `pi-subagents` shutdown (the documented final event before `process.exit`).
- Cross-extension bus events emitted by this extension:
  `"umr-usage:session"` (`{ sessionId, sessionFile, parentSession }`) and
  `"umr-usage:child-ack"` (`{ sessionId }`). These only coordinate duplicate
  suppression between a parent session and a subagent child session that also
  loads this extension; they carry no content and no usage.

## Setup

1. Keep this directory where UMR lives, for example:
   `/path/to/umr/extensions/pi/umr-usage-telemetry/`.
2. Register the extension in Pi **without modifying UMR or Pi files** from this
   repo. Either:
   - Add the directory (or `index.js`) to the `extensions` array in your user
     `~/.pi/agent/settings.json` (or project `.pi/settings.json`), e.g.:

     ```json
     {
       "extensions": [
         "/path/to/umr/extensions/pi/umr-usage-telemetry"
       ]
     }
     ```

     (Merge into your existing array; do not overwrite other entries.)
   - Or symlink the directory under `~/.pi/agent/extensions/umr-usage-telemetry`
     for global auto-discovery, or place it under
     `<project>/.pi/extensions/umr-usage-telemetry` for a trusted project.
   - Or test one-off with `pi -e /path/to/extensions/pi/umr-usage-telemetry`.
3. Ensure the UMR API is running locally (default `http://127.0.0.1:8787`) with
   the Inc-1 `/api/v1/usage/events` route. The endpoint requires
   `{"confirm": true}` in the body; the extension always sends it.
4. To disable without uninstalling, set `UMR_USAGE_TELEMETRY=0`.
5. Subagents: `@tintinweb/pi-subagents` loads discovered/configured extensions
   into child sessions by default (`extensions: true`). When this extension is
   loaded in a child session, the child's `message_end` is the primary capture
   (child session id + parent id) and the parent's `subagents:usage` copy is
   suppressed. If an agent uses `extensions: false`, `isolated: true`, or
   `exclude_extensions: umr-usage-telemetry`, the parent's `subagents:usage`
   event is emitted as a fallback (without a child session id).

## Configuration (environment variables)

No config file is required; all knobs are environment variables (or overrides in
tests through `createExtension(pi, { overrides })`):

| Variable | Default | Meaning |
|----------|---------|---------|
| `UMR_USAGE_TELEMETRY` | `1` | `0`/`false`/`off` disables the extension |
| `UMR_API_BASE` | `http://127.0.0.1:8787` | UMR local API base URL |
| `UMR_USAGE_ENDPOINT` | `/api/v1/usage/events` | Path appended to `UMR_API_BASE`, or a full `http(s)://` URL |
| `UMR_USAGE_SPOOL` | `~/.config/umr/pi-usage-spool.jsonl` | Offline JSONL spool file |
| `UMR_USAGE_BATCH_SIZE` | `32` | Max events per POST (1–500) |
| `UMR_USAGE_FLUSH_MS` | `2000` | Debounce delay before flushing a non-full batch |
| `UMR_USAGE_REQUEST_TIMEOUT_MS` | `3000` | Per-POST timeout (100–60000) |
| `UMR_USAGE_MAX_QUEUE` | `512` | In-memory queue cap; overflow spills to spool |
| `UMR_USAGE_MAX_SPOOL_ENTRIES` | `20000` | Spool cap (oldest entries dropped beyond cap) |
| `UMR_USAGE_RETRY_BASE_MS` | `5000` | Exponential backoff base after failure |
| `UMR_USAGE_RETRY_MAX_MS` | `60000` | Backoff cap |

## Delivery, spool and retry behaviour

- Events are queued in memory and deduplicated by `idempotency_key` (small
  in-memory recent-key set, 4096 keys). Full batches are flushed immediately;
  otherwise a debounce timer flushes after `UMR_USAGE_FLUSH_MS`. `agent_end`
  also triggers a flush.
- A flush POSTs `{"confirm": true, "events": [...]}` with
  `content-type: application/json` to `UMR_USAGE_ENDPOINT`.
- On any non-2xx response, network error or timeout, the unacknowledged events
  are written atomically to the offline JSONL spool (owner-only `0600` file,
  `0700` directory) and a retry is scheduled with exponential backoff
  (`retry_base * 2^attempt`, capped at `retry_max`). Nothing is thrown into Pi;
  failures are swallowed silently and nothing is logged (no payloads, no
  secrets).
- On `session_start` (startup/reload) and every later flush, spooled events are
  drained first and POSTed before newly queued events. Successful events are
  removed from the spool; if the spool becomes empty the file is deleted.
- On `session_shutdown` and `subagents:disposed`, queued events are spilled to
  the spool synchronously so they survive process exit and are delivered by the
  next session.
- The queue is bounded (`UMR_USAGE_MAX_QUEUE`): overflow is spilled to disk;
  the spool is capped (`UMR_USAGE_MAX_SPOOL_ENTRIES`, keeping newest).

## Canonical event mapping

Canonical fields follow `Markdowns/14-usage-telemetry.md` §7 and
`crates/umr-usage/src/event.rs` (`snake_case`; missing values are `null`).

| Field | Assistant `message_end` | `subagents:usage` fallback |
|-------|-------------------------|----------------------------|
| `source` / `adapter_id` / `adapter_schema_version` | `"pi"` / `"pi-extension"` / `"1"` | same |
| `agent_id` / `agent_application` / `agent_vendor` | `"pi"` / `"Pi"` / `null` | same |
| `agent_version` | `null` (Pi version not exposed by the hook; optional `options.piVersion`) | same |
| `agent_role` / `agent_instance_id` | `null` / `null` | `payload.type` / `payload.id` |
| `project_id` / `cwd` | `cwd` from `ctx.cwd` or session header (`project_id` mirrors `cwd` until a registry project mapping is applied on ingest) | parent session `cwd` |
| `session_id` / `parent_session_id` | session id from `ctx.sessionManager.getSessionId()`; parent id parsed from `header.parentSession` path (`<ts>_<id>.jsonl`), when present | `null` / parent Pi session id |
| `model_provider` / `provider_id` | Pi `message.provider` | provider part of `payload.model` (`"provider/id"`) |
| `model_identifier` / `model_id` | `message.responseModel || message.model` / `message.model || message.responseModel` | model part of `payload.model` (both) |
| `input_tokens` / `output_tokens` / `reasoning_tokens` / `cache_read_tokens` / `cache_write_tokens` | Pi `usage.{input,output,reasoning,cacheRead,cacheWrite}`; absent/undefined stays `null` (explicit `0` preserved; `reasoning` is not added to `output`) | `payload.usage.*`, same null rules |
| `request_count` | `1` | `1` |
| `duration_ms` / `ttft_ms` | `message.durationMs` when present; `ttft_ms` is `null` unless Pi provides one (not documented in `message_end`) | `null` (payload has no timing fields) |
| `occurred_at` | `message.timestamp` (Unix ms) -> RFC3339 UTC; falls back to receive time if absent | `payload.timestamp ?? payload.time` if ever present, else receive time |
| `actual_cost_nanos` | Pi `usage.cost.total` converted from USD to nanos only when `usage.cost.totalFromProvider === true` | never actual (pi-subagents cost is a Pi estimate) |
| `estimated_cost_nanos` | Pi `usage.cost.total` converted from USD to nanos when `totalFromProvider` is not `true` | `payload.usage.cost.total` converted to nanos |
| `currency` | `"USD"` whenever a cost value is recorded (Pi `Usage.cost` is USD), else `null` | same |
| `billing_source` | explicit `usage.billingSource`/`billing_source` if present; else `pay_as_you_go` for provider-reported actual, `free_tier` for local providers (`ollama`, `llama.cpp`, `lmstudio`, `omlx`, `vllm`, ...), otherwise `unknown` | same (explicit metadata or local = `free_tier`, else `unknown`) |
| `cost_provenance` / `cost_confidence` | `provider_reported_actual`/`high` for actual; `catalog_estimate`/`medium` for an estimate; `free_tier` for local without cost; `unknown`/`unknown` otherwise | same |
| `completeness` | `complete` for terminal stop with usage; `interrupted` for `aborted`; `partial` for `error`/`pending`/`deferred`; `unknown` when usage absent | `complete` when usage present, else `unknown` |
| `allowance_consumption` | `null` (Pi does not expose per-request allowance quantities) | `null` |
| `usage_metadata_json` / `raw_source_json` | Sanitized structural allow-list (`kind`, `source`, `event`, `role`, ids, model/provider/api, response model/id, stop reason, duration/ttft, thinking level, numeric usage/cost). No message `content`. | Sanitized structural allow-list including `depth`, `workflow_id`, `parent_agent_id`, `thinking`; `description` is never read. |
| `id` / `idempotency_key` | Deterministic from the fingerprint (below) | Deterministic from the fingerprint |

`usage_metadata_json` and `raw_source_json` are both produced by the structural
allow-list sanitizer in `src/sanitize.js`; only allow-listed keys survive, so
even an accidentally passed `content`/`prompt`/`completion`/tool output object
becomes `{}`.

## Idempotency / dedupe with the JSONL importer

Canonical schema has both `id` and `idempotency_key`. This extension always sets
both deterministically (never random):

```
sourceKey = sha256(stableStringify({
  v: 1,
  adapter: "pi",
  kind: "assistant_message" | "subagent_usage",
  session_id, parent_session_id, agent_instance_id, agent_role,
  timestamp_ms, model_identifier, model_provider, response_id, source_entry_id
})).hex.slice(0, 32)

idempotency_key = `pi:${session_id || "unknown-session"}:${sourceKey}`
id              = `pi-evt-${sha256(idempotency_key).slice(0, 32)}`
```

The programme convention for Pi is `pi:<session_id>:<entry_id>` (subagent uses
the child session id). Because Pi fires `message_end` **before** persisting the
message entry, the live hook has no entry id. The fingerprint therefore hashes
the structural identity that exists in both the live message and the persisted
JSONL entry (`role`/`kind`, message `timestamp` ms, `model`, `provider`,
`responseId`, session/parent ids) plus `source_entry_id` if a caller ever
supplies one. The JSONL importer should either:

- use the same structural fingerprint for extension-emitted events, or
- reconcile on `(session_id, timestamp_ms, model, provider, role/type)`.

`session_id` is the child session id in the primary subagent path (child
`message_end`), so that event shares the child session with the importer. The
`subagents:usage` fallback has no child session id (payload lacks it), so its
key is prefixed by the parent session id; it can only be reconciled with a child
JSONL import by structural fields or by skipping child sessions already captured
live.

Duplicate emission of the same structural message produces the same
`idempotency_key` and `id` (tested), and repeated HTTP retries reuse the same
spooled event/key. Server-side unique-key conflict handling (Inc-1) then makes
re-delivery a no-op.

## Privacy and security guarantees

- **No prompts, completions or message content.** The extension never reads
  `message.content`, tool call arguments/results, thinking text or subagent
  `description`/`result`. Tests inject canary prompt/completion/description
  strings and assert they never appear in serialized events, spool files or
  request bodies.
- **No credentials or account identifiers.** Only model/provider names, token
  counts, USD cost numbers, timing, structural ids and local session/cwd paths
  are emitted. Pi API keys and headers are never accessed.
- **Structural allow-list.** `usage_metadata_json`/`raw_source_json` pass through
  the allow-list sanitizer (`src/sanitize.js`, mirroring
  `crates/umr-usage/src/event.rs` plus `depth`/`source_entry_id`/
  `parent_agent_id`/`thinking`).
- **Local-only delivery.** Default destination is loopback UMR API; no cloud
  service. Nothing is logged by the extension, including error bodies.
- **Owner-only spool.** Spool writes are atomic, directory `0700`, file `0600`.
- **Opt-in.** Nothing is sent unless the extension is installed/listed and not
  disabled via `UMR_USAGE_TELEMETRY=0`.

## Tests

Run from the extension directory:

```sh
node --test
```

or explicitly:

```sh
node --test extensions/pi/umr-usage-telemetry/test/*.test.js
```

from the UMR repo root, and syntax check:

```sh
node --check extensions/pi/umr-usage-telemetry/index.js
```

The suite covers: assistant field mapping including present-vs-null
cache/reasoning tokens and explicit zero; provider-reported actual vs catalog
estimate vs local free-tier cost classification; interrupted/partial/unknown
completeness; parent session parsing; subagent `subagents:usage` mapping
(parent/role/depth/workflow, no description); content-free canary checks on
events, spool and request bodies; deterministic duplicate fingerprint; batching
with `confirm: true`; non-2xx/throw/timeout spool + retry flush; bounded queue
spill and synchronous shutdown spill; malformed spool tolerance; extension hook
wiring and cross-session subagent duplicate suppression; and the example
fixture.

## Example emitted event

Sanitized synthetic fixture: [`examples/event.json`](examples/event.json)
(assistant message with cache/reasoning tokens and provider-reported actual cost
in USD). No prompt or completion text.

## Limitations and open questions

- **No entry id in `message_end`.** Pi persists the session entry after
  `message_end` fires. The live fingerprint is a structural surrogate (see
  above); the JSONL importer must adopt the same rule (or reconcile on
  session/timestamp/model/provider) to share keys across live and historical
  paths. Open question from doc §15.4 remains for Inc-3a/3b coordination.
- **`parent_session_id` for subagents via `subagents:usage` fallback is unknown.**
  The payload has no child session id. In the default path (extension loaded in
  the child session), child `message_end` supplies `session_id` and derives
  `parent_session_id` from the child's `header.parentSession`. For agents that
  exclude extensions (`extensions: false`/`isolated`), the fallback emits
  `session_id: null`, `parent_session_id: <parent Pi session>`.
- **In-memory nested subagents.** Nested agents do not persist a session file
  (`persist_session` false for nested). They still load extensions by default,
  so their `message_end` emits, but the parent's `subagents:usage` cannot be
  matched to the child session file; both may emit for nested agents that loaded
  the extension. Use `exclude_extensions: umr-usage-telemetry` on nested agents
  or rely on the structural importer reconciliation if this matters. This is
  documented rather than guessed at runtime.
- **Fields Pi does not expose stay `null`:** `ttft_ms`, `tokens_per_second`,
  `agent_version` (unless supplied via `options.piVersion`), `inference_endpoint`,
  `billing_provider`, `task_id`, per-request `allowance_consumption`, and
  `model_version`. Pi's `usage` entries (`kind: "cache_warm"`, compaction/branch
  usage) are not emitted live by this extension because no documented event
  exposes them; the JSONL importer covers them.
- **`billing_source` is conservative.** Pi messages do not carry a billing
  source field. Provider-reported actual (`cost.totalFromProvider === true`) is
  classified `pay_as_you_go` unless explicit metadata overrides it; catalog
  estimates (including pi-subagents) stay `billing_source: "unknown"` with
  `cost_provenance: "catalog_estimate"` because Pi does not say whether the
  request was pay-as-you-go, subscription allowance, or BYOK. Subscription and
  allowance classification depends on provider metadata resolved elsewhere
  (gateway/billing adapter).
- **`project_id` mirrors `cwd`.** No registry/worktree lookup is available in
  the extension; ingest/analytics can normalize to a project key.
- **Best-effort capture.** A process crash between `message_end` and a flush
  can lose the in-memory event (the JSONL importer remains the reconciliation
  source); spool writes on shutdown are best effort. The 4096-key in-memory
  dedupe window can forget very old keys; the server's unique idempotency key
  remains authoritative.
- **Server allow-list drift.** `usage_metadata_json`/`raw_source_json` include
  structural keys `depth`, `source_entry_id`, `parent_agent_id`, `thinking`,
  `requested_thinking`. If the API's Rust sanitizer does not yet allow some of
  these, the server will drop those keys on ingest; the canonical event fields
  are unaffected.
- **Extension loading in subagent child sessions** adds a small duplicate-capture
  surface (addressed for persisted top-level subagents via the session-file
  announcement/ack handshake) and means the extension runs once per child session
  in the same process. It only subscribes to events and batches to the same
  spool endpoint; it does not modify Pi or the parent session.
