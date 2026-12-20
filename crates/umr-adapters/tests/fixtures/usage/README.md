# UMR Usage Telemetry — sanitized synthetic fixture pack

Fixtures for Inc-2/3a/4/5 usage adapters (`Markdowns/14-usage-telemetry.md` §7/§9/§12,
`Markdowns/design/18-usage-telemetry-tracking-test-sheet.md` T-GO-*, T-COST-*, T-PI-*,
T-OC-*, T-AD-*). No production code or existing repo file is modified by this pack.

## Sanitization rules

- Every id, session id, account/project id, path, timestamp offset, price/cost and
  token count is **synthetic** unless noted as observed shape only.
- All prompt/response text is synthetic. Several fixtures contain the marker
  `UMR_PROMPT_CANARY_SYNTHETIC_*` so parsers can assert that message content,
  `content` blocks, `parts`, and `text` fields are never read or stored.
- No real emails, account ids, org ids, OAuth tokens, API keys, cookies, or headers
  are present. `opencode_go_models.json` derives its **schema** from the public
  `/inference/go/v1/models` catalog probe, but all model ids/canonical ids/names/
  prices are replaced with `example-*` synthetic values.
- `opencode_go_usage.json` derives its **exact schema** from a read-only authenticated
  probe of `GET https://opencode.ai/inference/go/v1/usage` on 2026-12-20 (credential
  read in-memory from the console OAuth record; never printed or written), with
  illustrative percentages/reset timestamps replacing observed values.
- Local Pi/OpenCode shapes were inspected read-only to capture structural key names
  and types only; no real session content, ids, emails, or paths were copied.
- Sanitization safety check before use: scan all fixtures for real canaries/emails
  and confirm the only prompt canaries are the synthetic `UMR_PROMPT_CANARY_*` strings.

## Inventory

| File | Format / source | Fields covered | Test-matrix IDs | Basis |
|------|-----------------|----------------|-----------------|-------|
| `pi_v3_main.jsonl` | Pi v3 session JSONL. Header/entry/tree/message/usage-entry shapes match Pi 1.10.0 `session-format.md` and local observed session structure. | `session {version:3,id,timestamp,cwd}`, `model_change {provider,modelId}`, `session_info`, user/assistant `message` (`provider,model,api,responseId,stopReason,durationMs,thinkingLevel,usage.{input,output,reasoning,cacheRead,cacheWrite,totalTokens,cost.{input,output,cacheRead,cacheWrite,total,totalFromProvider}}`), `usage` entries with `kind: cache_warm` / `subagent`, `branch_summary` with `usage`, `parentId` tree | T-PI-01, T-PI-03, T-COST-02, T-ING-08, T-AN-01 | Shape observed/documented; values synthetic |
| `pi_v3_subagent.jsonl` | Pi v3 child session (folder-style under parent session id). Header has `parentSession`; `custom` entry `subagents:record` uses the observed `@tintinweb/pi-subagents` shape. | `parentSession` → `parent_session_id`; child session id; `custom` `subagents:record` (`id`,`type`,`description`,`status`,`startedAt`,`completedAt`,`sessionFile`) → optional `agent_instance_id`/`agent_role`; subagent `usage` entry | T-PI-02, T-PI-03 | Shape observed/documented; values synthetic |
| `pi_v3_malformed.jsonl` | Pi v3 JSONL with intentionally broken lines/cases. **Last two lines are intentionally invalid JSON/truncated.** | Assistant missing `usage`; assistant partial `usage` only `{input,output}` (missing reasoning/cache/cost → must stay `null`, no fabricated zeros); unknown entry type; `compaction` with `usage`; truncated JSON line; junk non-JSON line; `stopReason:"interrupted"` | T-PI-04, T-ING-05, T-ING-08, T-ING-12 | Synthetic adversarial |
| `opencode_export.json` | OpenCode `session export --sanitize` JSON. Shape matches observed OpenCode v2.6.4 export (`info` + `messages[]` with `type:"user"|"assistant"`). | `info.{id,parentID,projectID,agent,model{id,providerID,variant},cost,tokens{input,output,reasoning,cache{read,write}},outcome,time{created,updated,busy,idle},location.directory}`; assistant message `time.{created,firstToken,streamed,completed}`, `tokens`, `cost`, `model`, `agent`, `finish`, synthetic `content` canary | T-OC-01, T-OC-04, T-PI-06 (idempotency shape), T-ING-08 | Shape observed (v2.6.4); values/synthetic content |
| `opencode_session_rows.json` | OpenCode SQLite-derived JSON (`session` table rows + `message.data` JSON + `parts`). | Two sessions (parent + child with `parent_id`), `session.{id,project_id,parent_id,directory,agent,model,cost,tokens_input/output/reasoning/cache_read/cache_write,time_created/time_updated}`; user + assistant `message.data` (`parentID,role,mode,agent,path{cwd,root},cost,tokens{total,input,output,reasoning,cache{write,read}},modelID,providerID,time{created,completed},finish`); `parts` canary | T-OC-01, T-OC-02, T-OC-04, T-ING-08, T-AN-01 | Shape observed from local SQLite schema/rows; values synthetic |
| `opencode_schema_drift.json` | OpenCode rows with drifted/limited fields. | Missing token columns on session row; `message.data` missing `cost`/`tokens`/`time.completed`; `model` as JSON string; unknown column `future_column`; unknown `unknown_usage_alias`; content canary | T-OC-03, T-ING-01, T-ING-08 | Synthetic drift |
| `claude_code.jsonl` | Claude Code transcript JSONL (`~/.claude/projects/**`). Documented upstream shape; **not verified locally** (no `~/.claude`). | user entry; assistant `message.usage.{input_tokens,output_tokens,cache_creation_input_tokens,cache_read_input_tokens}`, `model`, `cwd`, `sessionId`, `uuid`, `parentUuid`, `isSidechain`, `requestId`, `timestamp`; sidechain assistant (`isSidechain:true`, optional assumed `agentId`); terminal `result` entry with `total_cost_usd`, `duration_ms`, `is_error`, aggregate `usage` | T-AD-01, T-ING-08, T-COST-01/T-AN-01 (result cost) | Documented/synthetic; `agentId` optional assumed alias |
| `claude_code_missing.jsonl` | Claude Code JSONL missing-field variants. | Assistant usage with only `input_tokens`/`output_tokens` (no cache/reasoning/cost → null); assistant with no `usage`; unknown entry type; error `result` lacking `total_cost_usd`; missing `cwd`/`model` on some rows | T-AD-01, T-ING-01, T-AD-05 | Synthetic adversarial |
| `codex_rollout.jsonl` | Codex rollout JSONL (`~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl`). Documented/known shape; **not verified locally** (no `~/.codex`). | `session_meta` (`id,cwd,originator,cli_version,model_provider`), `turn_context` (`model,cwd,effort`), `event_msg` `token_count` with `info.total_token_usage` and `info.last_token_usage` (`input_tokens,cached_input_tokens,output_tokens,reasoning_output_tokens,total_tokens`), optional `rate_limits`; no dollar cost | T-AD-02, T-ING-08 | Documented/synthetic |
| `codex_missing.jsonl` | Codex rollout missing-field variants. | `session_meta` without `cwd`/`cli_version`/`model_provider`; `turn_context` model only; `token_count` total usage without `last_token_usage`/cached/reasoning; `info:null`; unknown event type; status message | T-AD-02, T-ING-01, T-AD-05 | Synthetic adversarial |
| `gemini_cli_session.json` | Gemini CLI session JSON (`~/.gemini/tmp/<project_hash>/chats/session-*.json`). Documented upstream shape; **not verified locally** (local `~/.gemini` has Antigravity data only). | `sessionId`, `projectHash`, `startTime`, `lastUpdated`, assumed optional `cwd`; messages `type:"gemini"` with `model` and `tokens {input,output,cached,thoughts,tool,total}`; message with only `input/output/total` (cached/thoughts/tool null); message with no `tokens` object | T-AD-04, T-ING-01, T-ING-08 | Documented/synthetic; `cwd` optional assumed |
| `aider_analytics.jsonl` | Aider opt-in analytics JSONL (`~/.aider/analytics.jsonl`). Documented event class; **exact schema not verified locally** (no local analytics file). | `event:"message_send"` with `properties.{model,prompt_tokens,completion_tokens,cost?,stream,edit_format,anonymous_id}`, `timestamp`; no-cost line; non-usage `launched` line ignored | T-AD-03, T-ING-01 | Documented/low-confidence synthetic |
| `opencode_go_usage.json` | OpenCode Go usage endpoint response `GET /inference/go/v1/usage`. | `usage.{rolling,weekly,monthly}.{status,percent,resetsAt}` exact observed keys; no token quantities or dollar amounts | T-GO-01, T-GO-02, T-COST-03 | **Observed schema (probed 2026-12-20)**; percentages/timestamps synthetic |
| `opencode_go_models.json` | OpenCode Go models response `GET /inference/go/v1/models`. | `{object:"list", data:[{id,object,created,owned_by,name,canonical_id,type,family,open_weights,release_date,last_updated,modalities,capabilities,limit{context,output},cost{text{input{price,cache{read}},output{price}},multipliers[{when,factor}]},api{"chat-completions"{base_url,sdk,compatibility,capabilities}},recommended_api,go{monthly_usage{go,go-plus,go-teams},training,zdr,limited_regions,featured}}]}`, plus unknown extra field | T-GO-04, T-COST-05 | **Observed schema (probed 2026-12-20)**; ids/names/prices synthetic |
| `opencode_go_response_metadata_assumed.json` | Assumed inference response with `usage.cost` + `usage.opencode.*` (to verify with live Inc-2 request). | `usage.{prompt_tokens,completion_tokens,total_tokens,cost,opencode{billing_source,list_cost,estimated,allowance{window,percent,resetsAt},tokens{input,output,reasoning,cache{read,write}}}}` | T-GO-05, T-COST-03 | **Assumed shape** from `14-usage-telemetry.md` §10.4; must verify live |
| `openrouter_usage_cost.json` | OpenRouter PAYG completion response with `usage.cost`. | `usage.{prompt_tokens,completion_tokens,total_tokens,cost}` → `pay_as_you_go` + `provider_reported_actual`, high confidence | T-COST-01, T-GW-03 | Documented; values synthetic |
| `openrouter_generation_credit.json` | `GET /generation?id=...` envelope `{data:{...}}` for a credits-paid (non-BYOK) request. | `id`, `request_id`, `created_at`, `model`, `provider_name`, `provider_responses[]` (`provider_name`, `endpoint_id`, `id`, `is_byok`, `latency`, `model_permaslug`, `status`, `routed_service_tier`), `is_byok`, `tokens_prompt/completion`, `native_tokens_prompt/completion/cached/reasoning`, `total_cost`/`usage`, `upstream_inference_cost:0`, `cache_discount`, `finish_reason`, `native_finish_reason`, `latency`, `generation_time`, `moderation_latency`, `streamed`, `cancelled`, `api_type`, `router`, `service_tier`, `data_region`, `session_id`, `workspace_id`, `external_user`, `http_referer`, `origin`, `user_agent`, `app_id`, `preset_id`, `response_cache_source_id:null`, `metadata`, `web_search_engine:null`, `num_fetches/media/search_results`, `billed_duration_ms:null`, `upstream_id` | T-OR-01, T-OR-12, T-OR-15, T-OR-18, T-OR-19 | **Documented schema from `Markdowns/17-openrouter-integration.md` §4 (OpenAPI/docs verified 2026-12-20); values synthetic.** Assumptions: `latency`/`generation_time` units (docs table says ms, API commonly reports seconds) unverified live; `provider_responses[].status` is numeric 429/200 while the DTO tolerates number or string |
| `openrouter_generation_byok_fallbacks.json` | `GET /generation` BYOK request with provider fallback attempts. | `is_byok:true`, `total_cost`/`usage:0`, `upstream_inference_cost:0.0123` plus split lines `upstream_inference_prompt_cost:0.008` + `upstream_inference_completions_cost:0.0035` + `upstream_inference_request_cost:0.0002` (sum 0.0117 != total — split lines are **not** summed), `cache_discount:0.0005`, two `provider_responses[]` attempts (429 then 200), `streamed:true`, `finish_reason:"length"`, null `moderation_latency`/`data_region`/`session_id`/`external_user`/`metadata` | T-OR-02, T-OR-15 | **Documented schema (17 §4); values synthetic.** Split-line semantics (not the sum of `upstream_inference_cost`) and BYOK-only availability are documented |
| `openrouter_generation_deferred_tools.json` | `GET /generation` child turn of a `universal`-profile multi-turn deferred-tools request. | `parent_generation_id`, `spawned_by:"tool_search"`, `deferred_tools_details {turns:5,prompt_tokens:4500,completion_tokens:600,total_tokens:5100}`, single-generation `tokens_prompt:900`/`tokens_completion:120`, `total_cost:0.0041` covering all turns, `finish_reason:"tool_calls"` | T-OR-03, T-OR-15 | **Documented (17 §4.2); values synthetic.** Token fields cover the final turn only while `cost` covers all turns (caveat) |
| `openrouter_generation_missing.json` | Mixed fixture: `data` with mostly missing/null fields plus a separate 404 error body. | `data`: only `id`, `model`, `tokens_prompt:10`; null/missing `total_cost`, `usage`, `provider_name`, `finish_reason` (must parse as `None`, never zero); `not_found_error`: `{error:{code:404,message:"Generation not found"}}` for 404 pending/missing handling | T-OR-14, T-OR-15 | **Synthetic adversarial**; the 404 body shape follows the documented error envelope |
| `openrouter_activity_multi.json` | `GET /activity` envelope `{data:[...]}` with multi-date/model/provider/workspace aggregate rows. | 4 rows over 2026-12-18/19 across `example/model-beta`, `example/model-gamma`, `example/model-universal`, providers Alpha/Beta/Gamma, workspaces `ws-synth-or-0001/0002` and one row without `workspace_id`; fields `date`, `model`, `model_permaslug`, `endpoint_id`, `provider_name`, `usage` (credits), `byok_usage_inference`, `requests`, `prompt_tokens`, `completion_tokens`, `reasoning_tokens`, `cached_tokens`, `workspace_id`, `isAggregate:true`; rows with null `cached_tokens`, null `byok_usage_inference`, absent `reasoning_tokens` | T-OR-04, T-OR-05, T-OR-06, T-OR-15 | **Documented schema (17 §4); values synthetic.** Assumption: `isAggregate` row marker comes from the activity export/dashboard description (not listed in the OpenAPI field table) and is tolerated as optional; no `limit`/`offset` params exist |
| `openrouter_credits_grants.json` | `GET /credits` with active grants. | `total_credits:100`, `total_usage:42.5`, `grant_credits:5`, `grant_usage:1.25` (derived remaining = 57.5) | T-OR-07, T-OR-08 | **Documented schema (17 §4); values synthetic** |
| `openrouter_credits_no_grants.json` | `GET /credits` without grants. | `total_credits:25`, `total_usage:3`; `grant_credits`/`grant_usage` omitted -> null, `has_grants == false` | T-OR-08, T-OR-15 | **Documented schema (17 §4); values synthetic** (grant fields omitted when no active grants) |
| `openrouter_key.json` | `GET /key` metadata and spend counters (synthetic label; **no key value**). | `label`, `limit`, `limit_remaining`, `limit_reset`, `usage`, `usage_daily/weekly/monthly`, `byok_usage`, `byok_usage_daily/weekly/monthly`, `is_free_tier`, `is_management_key`, `is_provisioning_key`, `include_byok_in_limit`, `budgets[]`, `effective_budget`, `organization_id:null`, `workspace_id`, `allowed_data_regions`, `data_policy`, `expires_at:null`, `rate_limit`, `free_model_daily_requests`, `creator_user_id:null` | T-OR-18, T-OR-22, T-OR-23 | **Documented schema (17 §4); values synthetic.** Assumption: `budgets[]` element shape `{id,limit,remaining,reset}` is illustrative (docs list the field only) |
| `openrouter_analytics_meta.json` | `GET /analytics/meta` dynamic catalog. | `metrics[{name,display_label,is_rate,display_format}]`, `dimensions[{name,display_label}]`, `operators[{name,value_type}]`, `granularities[{name,display_label}]` | T-OR-24 | **Documented schema (17 §4); metric/dimension/operator names synthetic illustrative values** — the real catalog is served dynamically and must be read from `/meta` |
| `openrouter_analytics_query.json` | `POST /analytics/query` response `{data:{...}}`. | `data[]` rows keyed by dynamic columns (`date__day`, `model`, `total_usage`, `credits_usage`, `byok_usage`, `request_count`) with **string-encoded** counts/numbers; `metadata {query_time_ms:12.4,row_count:"2",truncated:true}` (string row_count, truncated flag); `warnings[{code,message}]`; `cachedAt` | T-OR-15, T-OR-24 | **Documented response shape (17 §4); values synthetic.** Assumptions: warning entry shape `{code,message}` illustrative; `row_count` may be numeric or string; `cachedAt` camelCase per OpenAPI naming |
| `openrouter_response_cost_details.json` | OpenRouter chat-completions response with full real-time `usage` metadata (for OR-2 capture and Inc-2 classification). | `id`, `model`, `provider:"OpenRouter"`, `choices[].message.content` (synthetic `UMR_PROMPT_CANARY_SYNTHETIC_openrouter_response_cost_details` prompt canary — must never be read/stored), `usage.{prompt_tokens,completion_tokens,total_tokens,cost,cost_details{upstream_inference_cost,upstream_inference_input_cost,upstream_inference_output_cost},is_byok,prompt_tokens_details{cached_tokens,cache_write_tokens,audio_tokens},completion_tokens_details{reasoning_tokens},deferred_tools_details{turns,prompt_tokens,completion_tokens,total_tokens}}` | T-OR-10, T-OR-12, T-OR-19 | **Documented schema (17 §4.2); values/ids synthetic.** Assumption: `cost_details` input/output split lines are documented for the Responses API example — Chat Completions inclusion is the tolerated superset (`E`); `deferred_tools_details` appears only on multi-turn `universal` requests |
| `example_usage_event.json` | Canonical `UsageEvent` JSON matching `crates/umr-usage/src/event.rs` (`UsageEvent`) and `14-usage-telemetry.md` §7. | All nullable token/cost/currency/provenance/completeness fields; `billing_source:"pay_as_you_go"`, `cost_provenance:"provider_reported_actual"`, `cost_confidence:"high"`, `currency:"USD"`; `actual_cost_nanos`/`estimated_cost_nanos` integer nano-units | Reference sample for T-ING-01/T-ING-06/T-PI-01/T-COST-02 | Canonical schema |

## Observed vs documented/assumed summary

- **Observed locally (structure only):** Pi v3 header/entry/message/usage shapes
  (`~/.pi/agent/sessions/**` plus installed Pi `session-format.md`),
  OpenCode SQLite `session`/`message` rows and `session export --sanitize`
  v2.6.4 shape, OpenCode Go `/usage` and `/models` response schemas (read-only
  authenticated/unauthenticated probes on 2026-12-20).
- **Documented upstream but not locally verifiable:** Claude Code transcript
  JSONL, Codex rollout JSONL, Gemini CLI session JSON, Aider analytics JSONL.
  These are synthetic fixtures shaped from `14-usage-telemetry.md` §9 and
  `15-extended-coding-agent-integration.md` §4.1; treat parser field names as
  `Experimental` until real user logs confirm them.
- **Assumed shape:** `opencode_go_response_metadata_assumed.json`
  (`usage.opencode.*` keys from §10.4, explicitly marked to verify in Inc-2).

## Uncertain fields / aliases parser agents should tolerate

- **Pi:** `message.usage.cost.totalFromProvider` absent → treat as estimate/unknown
  provenance, never actual. `usage` entries with unknown `kind` are still normal
  usage (Pi docs). `compaction`/`branch_summary` carry optional `usage` that is
  included in session totals. `parentSession` is a path; parent session id must be
  extracted from it. Subagent `agent_role`/`agent_instance_id` may come from the
  folder layout or `custom` `subagents:record` (`data.id`, `data.type`); if absent
  leave null.
- **OpenCode:** `model` may be a JSON object or a JSON string (SQLite text).
  Export assistant `time` adds `firstToken`/`streamed` while SQLite `message.data`
  has `time.created/completed`; absent `completed` → duration null. `tokens.total`
  present in `message.data` but absent in export `tokens`; do not fabricate it.
  Session-level `tokens_*`/`cost` vs per-message rows: prefer per-message events and
  only use session totals as fallback/reconciliation. `session_v2`/export v2.6.4
  uses `parentID`/`projectID`/`location.directory`, SQLite rows use
  `parent_id`/`project_id`/`directory`; support both spellings.
- **Claude Code:** `message.usage.cache_creation_input_tokens` / `cache_read_input_tokens`
  map to cache-write/cache-read; reasoning not reported → null. `total_cost_usd`
  appears on `result` entries (session aggregate) and may be absent; do not assume
  every assistant row is billed separately if only aggregate cost exists. Optional
  `agentId` on sidechain rows is an **assumed** alias; rely on `isSidechain` +
  `parentUuid` first. Provider (Anthropic/Bedrock/Vertex) is not in the transcript
  → leave `model_provider`/billing provider null/Unknown unless endpoint/config
  supplies it.
- **Codex:** `session_meta.payload.model_provider` (e.g. `openai` or custom) maps to
  provider; `token_count` can appear multiple times with cumulative
  `total_token_usage` and delta `last_token_usage`. Prefer `last_token_usage` per
  turn/request and avoid double-counting cumulative totals; if only total exists,
  emit one event or derive delta carefully. No dollar cost field exists → actual
  null; registry estimate optional. `cached_input_tokens` → cache-read;
  `reasoning_output_tokens` → reasoning. `info` may be `null`.
- **Gemini CLI:** `tokens` fields `input,output,cached,thoughts,tool,total`; treat
  `thoughts` as reasoning, `cached` as cache-read, `tool` as tool tokens (no canonical
  field → usage metadata only). Missing subfields stay null. `projectHash` needs
  `~/.gemini/projects.json` mapping when available; `cwd` is optional/assumed.
  Detection must not confuse Antigravity `~/.gemini/antigravity*` or
  `conversation_summaries.db` with Gemini CLI chats.
- **Aider:** analytics is opt-in and events may be aggregate/anonymous; no
  session/parent/session-id field → synthesize or null per adapter policy and
  declare low capability. `cost` may be absent → null. `model` may be a litellm
  string `provider/model` (e.g. `openrouter/...`, `ollama/...`); provider resolution
  is ambiguous (especially local models) → null/Unknown when unsure. Non-`message_send`
  events (e.g. `launched`) carry no usage tokens and should be ignored for the ledger.
- **OpenCode Go usage:** window key is `rolling` in the response but canonical window
  is `rolling_5h`; `status` is a free-form string (e.g. `"ok"`, future rate-limit
  statuses) and must be preserved, not enum-rejected; `percent` is integer/f64
  consumed percent; `resetsAt` camelCase RFC3339 UTC. No token/dollar fields.
- **OpenCode Go models:** `cost.multipliers[].when` is a nested predicate
  (`utc_days.in`, `any[]` of `all[]` with `utc_hours.gte/lt`), `factor` numeric;
  `go.monthly_usage` keys are plan names (`go`, `go-plus`, `go-teams`), values
  numbers; unknown fields (e.g. `future_field_unknown_to_parser`) must be ignored;
  models may be `type:"chat"|"embedding"|"decision"` with varying `api` keys.
- **OpenCode Go response metadata (assumed):** `usage.opencode.billing_source` string
  (`subscription_allowance`), `list_cost` number (currency not in fixture → assume
  USD only if provider convention confirmed, otherwise null currency),
  `estimated` bool, `allowance` object (shape to verify live), `tokens` may carry
  `cache.{read,write}` or flat `cache_read`/`cache_write`; accept both when present.
- **OpenRouter:** `usage.cost` numeric USD per OpenRouter; `usage.cost_details`
  may appear later and is optional. `usage.cost = 0` must be treated as explicit
  zero actual cost if present, distinct from absent/null.

## Validation

Validated with Python/Node JSON parsing:
- All JSON files parse with `python3 -m json.tool` / `json.load`.
- JSONL files parse line-by-line except the two intentionally invalid/truncated
  lines in `pi_v3_malformed.jsonl` (documented above).
- No secrets/emails/account identifiers present; synthetic canary markers enumerated
  in the scan report.
