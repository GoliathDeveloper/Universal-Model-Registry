import { api, appState, badge, esc, field, fmtNum, list, table } from "./core.js";
import { wireOpenRouterPanel } from "./openrouter-actions.js";
import { OPENROUTER_BASE, openRouterState, orActivityUrl, orConnectionInfo, orDateText, orFetchStatus, orKvList, orMs, orNotice, orNumText, orReconcileUrl, orRowMoney, orScopeCell, orUnavailable, orValueText } from "./openrouter-core.js";
import { orReconciliationCardHtml } from "./openrouter-reconcile.js";
import { usageFmtTimestamp, usagePickNumber, usagePickRaw } from "./usage-core.js";

async function loadOpenRouter(force) {
  if (openRouterState.loading && !force) return;
  const id = ++openRouterState.requestId;
  openRouterState.loading = true;
  renderOpenRouterPanel();

  const results = await Promise.allSettled([
    orFetchStatus(),
    api(OPENROUTER_BASE + "/credits"),
    api(OPENROUTER_BASE + "/purchases"),
    api(orReconcileUrl()),
    api(orActivityUrl())
  ]);
  if (id !== openRouterState.requestId) return;

  const conn = results[0];
  openRouterState.connection = conn.status === "fulfilled" ? (conn.value || null) : null;
  openRouterState.connectionError = conn.status === "rejected" ? conn.reason : null;

  const credits = results[1];
  openRouterState.credits = credits.status === "fulfilled" ? (credits.value || null) : null;
  openRouterState.creditsError = credits.status === "rejected" ? credits.reason : null;

  const purchases = results[2];
  openRouterState.purchases = purchases.status === "fulfilled" ? (purchases.value || null) : null;
  openRouterState.purchasesError = purchases.status === "rejected" ? purchases.reason : null;

  const rec = results[3];
  openRouterState.reconcile = rec.status === "fulfilled" ? (rec.value || null) : null;
  openRouterState.reconcileError = rec.status === "rejected" ? rec.reason : null;

  const act = results[4];
  openRouterState.activity = act.status === "fulfilled" ? (act.value || null) : null;
  openRouterState.activityError = act.status === "rejected" ? act.reason : null;

  openRouterState.loading = false;
  openRouterState.loaded = true;
  renderOpenRouterPanel();
}

function renderOpenRouterPanel() {
  if (appState.tab !== "usage") return;
  const el = document.getElementById("openrouter-panel");
  if (!el) return;
  el.innerHTML = orPanelHtml();
  wireOpenRouterPanel();
}

function orPanelHtml() {
  let html = '<div class="card"><div class="card-head"><h3>OpenRouter</h3>' +
    '<span class="row-status">' + (openRouterState.loading ? "Loading…" : "Optional integration · connection, aggregates, generation lookup, reconciliation") + "</span>" +
    '<button type="button" id="or-refresh-btn" class="btn btn-sm"' + (openRouterState.loading ? " disabled" : "") + ">" +
    (openRouterState.loading ? "Refreshing…" : "Refresh OpenRouter") + "</button></div>" +
    '<p class="usage-note">OpenRouter is optional — UMR works without it. <strong>API keys are stored in UMR secrets; never sent to the frontend.</strong> Only secret reference strings (e.g. <code>environment:OPENROUTER_API_KEY</code>) are shown or entered here.</p></div>';
  html += orConnectionCardHtml();
  html += orImportCardHtml();
  html += orGenerationCardHtml();
  html += orCreditsCardHtml();
  html += orReconciliationCardHtml();
  return html;
}

function orConnectionCardHtml() {
  const err = openRouterState.connectionError;
  const unavailable = orUnavailable(err);
  const hasConn = !!openRouterState.connection;
  const info = orConnectionInfo(openRouterState.connection || {});
  let html = '<div class="card"><div class="card-head"><h3>OpenRouter connection</h3>';
  html += '<span class="row-status">' + badge(hasConn ? info.label : (unavailable ? "Not available" : (err ? "Error" : "Not loaded")), hasConn ? info.kind : (unavailable ? "muted" : (err ? "err" : "muted"))) + "</span></div>";
  if (err) html += orNotice(err, "OpenRouter connection status");
  if (hasConn) {
    html += orKvList([
      ["Connection status", badge(info.label, info.kind)],
      ["Credential reference", info.ref ? "<code>" + esc(String(info.ref)) + "</code>" : '<span class="settings-value-empty">—</span>'],
      ["Key kind", info.keyKind ? "<code>" + esc(String(info.keyKind)) + "</code>" : "—"],
      ["Scopes", orScopeCell(info.scopes)],
      ["Last checked", esc(usageFmtTimestamp(info.lastChecked))],
      info.rotatedAt ? ["Rotated at", esc(usageFmtTimestamp(info.rotatedAt))] : null,
      info.lastError ? ["Last error", '<span class="or-error-text">' + esc(String(info.lastError)) + "</span>"] : null
    ]);
  } else if (!err) {
    html += '<p class="state">' + (openRouterState.loading ? "Loading connection status…" : "No connection status loaded yet.") + "</p>";
  }
  html += '<div class="or-actions">' +
    '<button type="button" class="btn btn-primary btn-sm" data-or-action="connect"' + (unavailable ? " disabled" : "") + ">" +
    (hasConn && info.configured && !info.revoked ? "Reconnect…" : "Connect…") + "</button>" +
    '<button type="button" class="btn btn-sm" data-or-action="rotate"' + (unavailable || !hasConn || !info.configured || info.revoked ? " disabled" : "") + ">Rotate…</button>" +
    '<button type="button" class="btn btn-danger btn-sm" data-or-action="revoke"' + (unavailable || !hasConn || !info.configured || info.revoked ? " disabled" : "") + ">Revoke…</button>" +
    "</div>" +
    '<p class="usage-note">Connect stores only a <strong>secret reference</strong> resolved inside UMR secrets (<code>environment:OPENROUTER_API_KEY</code> or <code>keychain:umr/openrouter</code>). Rotate updates the reference and re-validates auth; revoke marks the connection revoked and blocks further OpenRouter calls.</p>' +
    "</div>";
  return html;
}

async function refreshOrActivity() {
  try {
    const data = await api(orActivityUrl());
    openRouterState.activity = data || null;
    openRouterState.activityError = null;
  } catch (err) {
    openRouterState.activity = null;
    openRouterState.activityError = err;
  }
  renderOpenRouterPanel();
}

function orActivityRows(data) {
  if (!data) return [];
  if (Array.isArray(data)) return data.filter(function (x) { return x && typeof x === "object"; });
  const list = usagePickRaw(data, ["rows", "aggregates", "items", "activity", "records"]);
  if (Array.isArray(list)) return list.filter(function (x) { return x && typeof x === "object"; });
  return [];
}

function orImportResultHtml() {
  const res = openRouterState.syncResult;
  if (!res) return "";
  const obj = res && typeof res === "object" && !Array.isArray(res) ? res : {};
  const imported = usagePickNumber(obj, ["imported", "imported_rows", "rows_imported", "inserted", "aggregates_imported", "imported_aggregates"]);
  const duplicates = usagePickNumber(obj, ["duplicates", "duplicate_rows", "duplicates_skipped", "deduplicated", "updated"]);
  const outside = usagePickRaw(obj, ["outside_window", "outside_api_window", "outside_window_dates", "outside_window_status"]);
  const status = usagePickRaw(obj, ["status", "result", "state"]);
  const range = usagePickRaw(obj, ["date_range", "range", "dates"]);
  const outsideFlag = outside === true || (Array.isArray(outside) && outside.length > 0) ||
    (outside && typeof outside === "object" && Object.keys(outside).length > 0) ||
    (typeof outside === "string" && outside !== "" && outside.toLowerCase() !== "false" && outside.toLowerCase() !== "none") ||
    (typeof status === "string" && /outside|window/i.test(status));
  const kind = outsideFlag ? "warn" : "ok";
  let html = '<div class="notice notice-' + kind + ' or-sync-result">';
  html += '<div class="or-sync-line">Imported: <strong>' + (imported === null ? "—" : esc(fmtNum(imported))) +
    "</strong> · Duplicates: <strong>" + (duplicates === null ? "—" : esc(fmtNum(duplicates))) + "</strong>" +
    (range !== undefined ? " · Range: <code>" + orValueText(range) + "</code>" : "") +
    (status !== undefined ? " · Status: <code>" + orValueText(status) + "</code>" : "") + "</div>";
  if (outside !== undefined) {
    html += '<div class="or-sync-line">Outside 30-day API window: <strong>' + orValueText(outside) + "</strong>" +
      (outsideFlag ? " — older dates are reported explicitly and no history was fabricated." : "") + "</div>";
  }
  html += '<div class="or-sync-line"><strong>Provider aggregates only — not individual request rows.</strong></div>';
  return html + "</div>";
}

function orImportCardHtml() {
  const unavailable = orUnavailable(openRouterState.activityError);
  let html = '<div class="card"><div class="card-head"><h3>OpenRouter historical activity import</h3>' +
    '<span class="row-status">Provider aggregates only — not individual request rows</span></div>';
  html += '<div class="or-toolbar">' +
    '<div class="field"><label for="or-import-from">From (optional)</label>' +
    '<input id="or-import-from" class="settings-input" type="date" value="' + esc(openRouterState.importFrom) + '" aria-label="Import from date"></div>' +
    '<div class="field"><label for="or-import-to">To (optional)</label>' +
    '<input id="or-import-to" class="settings-input" type="date" value="' + esc(openRouterState.importTo) + '" aria-label="Import to date"></div>' +
    '<button type="button" class="btn btn-sm" data-or-action="import-activity"' + (openRouterState.syncLoading || unavailable ? " disabled" : "") + ">" +
    (openRouterState.syncLoading ? "Importing…" : "Import activity…") + "</button>" +
    '<button type="button" class="btn btn-sm" data-or-action="refresh-activity"' + (unavailable ? " disabled" : "") + ">Refresh aggregates</button>" +
    "</div>" +
    '<p class="usage-note">Activity import is bounded by OpenRouter\'s rolling <strong>30 completed UTC days</strong> window. Leave dates blank for the default incremental sync; older ranges are reported as outside the API window (never an empty success). Re-imports are idempotent and rows stay labelled <strong>provider aggregates</strong> (<code>is_aggregate=1</code>) — they are never converted into individual request events.</p>';
  if (openRouterState.syncError) html += orNotice(openRouterState.syncError, "OpenRouter activity import");
  if (openRouterState.syncResult) html += orImportResultHtml();
  html += '<h4 class="or-subhead">Imported activity aggregates</h4>';
  if (openRouterState.activityError) {
    html += orNotice(openRouterState.activityError, "OpenRouter activity aggregates");
  } else {
    const rows = orActivityRows(openRouterState.activity);
    if (!rows.length) {
      html += '<p class="empty">No activity aggregates imported yet.</p>';
    } else {
      const shown = rows.slice(0, 200);
      const body = shown.map(function (r) {
        return [
          orDateText(usagePickRaw(r, ["activity_date", "date", "day"])),
          "<code>" + esc(String(usagePickRaw(r, ["model", "model_permaslug", "model_id"]) || "—")) + "</code>",
          esc(String(usagePickRaw(r, ["provider_name", "provider", "upstream_provider"]) || "—")),
          orNumText(usagePickRaw(r, ["requests", "request_count"])),
          orNumText(usagePickRaw(r, ["prompt_tokens", "min_input_tokens"])),
          orNumText(usagePickRaw(r, ["completion_tokens", "min_output_tokens"])),
          orNumText(usagePickRaw(r, ["reasoning_tokens"])),
          orNumText(usagePickRaw(r, ["cached_tokens", "cache_read_tokens", "cache_tokens"])),
          orRowMoney(r, ["usage_nanos", "usage_usd", "usage", "total_usage_nanos"], "USD"),
          orRowMoney(r, ["byok_usage_inference_nanos", "byok_usage_inference_usd", "byok_usage_inference", "byok_usage"], "USD")
        ];
      });
      html += table(["Date", "Model", "Provider", "Requests", "Prompt", "Completion", "Reasoning", "Cached", "Usage (credits)", "BYOK inference"], body);
      if (rows.length > shown.length) {
        html += '<p class="usage-note">Showing first ' + shown.length + " of " + rows.length + " aggregate rows.";
      }
    }
  }
  return html + "</div>";
}

function orGenerationCardHtml() {
  const unavailable = orUnavailable(openRouterState.generationError);
  let html = '<div class="card"><div class="card-head"><h3>OpenRouter generation lookup</h3>' +
    '<span class="row-status">Per-request model, upstream provider, tokens, costs, and fallback attempts</span></div>';
  html += '<div class="or-toolbar">' +
    '<div class="field"><label for="or-gen-id">Generation id</label>' +
    '<input id="or-gen-id" class="settings-input or-gen-input" type="text" placeholder="gen-…" value="' + esc(openRouterState.generationId) + '" aria-label="OpenRouter generation id" autocomplete="off" spellcheck="false"></div>' +
    '<button type="button" class="btn btn-primary btn-sm" data-or-action="lookup-generation"' + (openRouterState.generationLoading || unavailable ? " disabled" : "") + ">" +
    (openRouterState.generationLoading ? "Looking up…" : "Look up") + "</button>" +
    "</div>" +
    '<p class="usage-note">Looks up a single generation by id (<code>GET /generation?id=…</code>). Prompt and completion content is never fetched — UMR never calls the OpenRouter generation-content endpoint. Missing fields render as <code>—</code>, never fabricated zeros.</p>';
  html += orGenerationResultHtml();
  return html + "</div>";
}

function orProviderResponses(gen) {
  if (!gen || typeof gen !== "object") return [];
  let arr = usagePickRaw(gen, ["provider_responses", "providerResponses", "providers"]);
  if (!arr) return [];
  if (typeof arr === "string") {
    try { arr = JSON.parse(arr); } catch (_) { return []; }
  }
  if (!Array.isArray(arr)) return [];
  return arr.filter(function (x) { return x && typeof x === "object"; });
}

function orGenerationResultHtml() {
  if (openRouterState.generationError) {
    const err = openRouterState.generationError;
    if (err && err.status === 404) {
      return '<div class="notice notice-info usage-notice">Generation not found yet — the record may be delayed or not finalized. Retry the lookup later; no values were fabricated.</div>';
    }
    return orNotice(err, "OpenRouter generation lookup");
  }
  if (!openRouterState.generationData) {
    if (openRouterState.generationLoading) return '<p class="state">Looking up generation…</p>';
    return '<p class="empty">Enter a generation id and choose Look up.</p>';
  }
  const gen = openRouterState.generationData;
  if (typeof gen !== "object" || Array.isArray(gen)) {
    return '<p class="empty">No generation data returned.</p>';
  }
  const gid = usagePickRaw(gen, ["id", "generation_id"]) || openRouterState.generationId;
  const model = usagePickRaw(gen, ["model", "model_permaslug", "resolved_model", "requested_model"]);
  const provider = usagePickRaw(gen, ["provider_name", "upstream_provider", "provider"]);
  const ts = usagePickRaw(gen, ["created_at", "timestamp", "generated_at", "time"]);
  const finish = usagePickRaw(gen, ["finish_reason", "native_finish_reason"]);
  const status = usagePickRaw(gen, ["status", "state"]);
  const byokRaw = usagePickRaw(gen, ["is_byok", "byok"]);
  const byokHtml = byokRaw === undefined ? "—" : ((byokRaw === true || byokRaw === "true") ? badge("BYOK", "info") : badge("OpenRouter credits", "muted"));
  const totalCost = orRowMoney(gen, ["total_cost", "usage", "total_cost_usd", "usage_cost"], "USD");
  const upActual = orRowMoney(gen, ["upstream_inference_cost", "upstream_inference_cost_usd", "actual_upstream_cost"], "USD");
  const estCost = orRowMoney(gen, ["estimated_upstream_cost", "estimated_upstream_cost_usd", "estimated_cost", "estimated_cost_usd"], "USD");
  const cacheDiscount = orRowMoney(gen, ["cache_discount", "cache_discount_usd"], "USD");
  const upIn = orRowMoney(gen, ["upstream_inference_input_cost", "upstream_inference_input_cost_usd"], "USD");
  const upOut = orRowMoney(gen, ["upstream_inference_output_cost", "upstream_inference_output_cost_usd"], "USD");
  const upReq = orRowMoney(gen, ["upstream_inference_request_cost", "upstream_inference_request_cost_usd"], "USD");
  const latency = usagePickNumber(gen, ["latency", "latency_ms"]);
  const genTime = usagePickNumber(gen, ["generation_time", "generation_time_ms"]);
  const modLatency = usagePickNumber(gen, ["moderation_latency", "moderation_latency_ms"]);
  const ttft = usagePickNumber(gen, ["ttft", "ttft_ms"]);
  const rows = [
    ["Generation id", gid ? "<code>" + esc(String(gid)) + "</code>" : "—"],
    ["Model", model ? "<code>" + esc(String(model)) + "</code>" : "—"],
    ["Upstream provider", provider ? esc(String(provider)) : "—"],
    ["Timestamp", orDateText(ts)],
    ["Status / finish reason", esc((status !== undefined ? String(status) : "—") + (finish !== undefined ? " · " + String(finish) : ""))],
    ["BYOK status", byokHtml],
    ["Prompt tokens", orNumText(usagePickRaw(gen, ["native_tokens_prompt", "prompt_tokens", "tokens_prompt", "native_tokens_input", "input_tokens"]))],
    ["Completion tokens", orNumText(usagePickRaw(gen, ["native_tokens_completion", "completion_tokens", "tokens_completion", "native_tokens_output", "output_tokens"]))],
    ["Cached tokens (native)", orNumText(usagePickRaw(gen, ["native_tokens_cached", "cached_tokens", "cache_read_tokens", "native_tokens_cache_read"]))],
    ["Cache-write tokens", orNumText(usagePickRaw(gen, ["native_tokens_cache_write", "cache_write_tokens"]))],
    ["Reasoning tokens", orNumText(usagePickRaw(gen, ["native_tokens_reasoning", "reasoning_tokens", "native_tokens_reasoning"]) )],
    ["Total tokens", orNumText(usagePickRaw(gen, ["native_tokens_total", "total_tokens"]))],
    ["Total cost / usage", totalCost],
    ["Upstream inference cost (BYOK actual, explicit only)", upActual],
    ["Estimated upstream market cost (informational)", estCost === "—" ? "—" : estCost + ' <span class="tag-inferred">estimate</span>'],
    ["Cache discount", cacheDiscount],
    ["Upstream split lines (not summed into total)", (upIn === "—" && upOut === "—" && upReq === "—") ? "—" :
      '<span class="currency-list">' + [upIn, upOut, upReq].join(" ") + "</span>"],
    ["Latency", orMs(latency)],
    ["Generation time", orMs(genTime)],
    ["Moderation latency", orMs(modLatency)],
    ["Time to first token (TTFT)", orMs(ttft)]
  ];
  let html = orKvList(rows);
  const prs = orProviderResponses(gen);
  html += '<h4 class="or-subhead">Provider attempts &amp; fallbacks</h4>';
  if (!prs.length) {
    html += '<p class="usage-note">No provider attempt/fallback details reported for this generation.</p>';
  } else {
    const prRows = prs.map(function (r, idx) {
      const p = usagePickRaw(r, ["provider_name", "provider", "name", "id"]);
      const st = usagePickRaw(r, ["status", "status_code", "state", "code"]);
      const lat = usagePickNumber(r, ["latency_ms", "latency", "generation_time"]);
      const by = usagePickRaw(r, ["is_byok", "byok"]);
      const fr = usagePickRaw(r, ["finish_reason", "native_finish_reason"]);
      return [
        esc(String(idx + 1)),
        p !== undefined ? "<code>" + esc(String(p)) + "</code>" : "—",
        st !== undefined ? esc(String(st)) : "—",
        lat === null ? "—" : orMs(lat),
        by === undefined ? "—" : ((by === true || by === "true") ? badge("BYOK", "info") : badge("Credits", "muted")),
        fr !== undefined ? esc(String(fr)) : "—"
      ];
    });
    html += table(["#", "Provider", "Status", "Latency", "BYOK", "Finish reason"], prRows);
  }
  return html;
}

function orLatestCredits(data) {
  if (!data) return null;
  if (data.latest && typeof data.latest === "object" && !Array.isArray(data.latest)) return data.latest;
  let list = null;
  if (Array.isArray(data)) list = data;
  else if (Array.isArray(data.snapshots)) list = data.snapshots;
  else if (Array.isArray(data.rows)) list = data.rows;
  else if (Array.isArray(data.items)) list = data.items;
  if (list && list.length) {
    let best = null;
    let bestTs = -Infinity;
    list.forEach(function (s) {
      if (!s || typeof s !== "object") return;
      const tsRaw = usagePickRaw(s, ["observed_at", "captured_at", "created_at", "timestamp"]);
      let ts = -Infinity;
      if (tsRaw !== undefined) {
        if (typeof tsRaw === "number" && isFinite(tsRaw)) ts = tsRaw < 1e12 ? tsRaw * 1000 : tsRaw;
        else {
          const d = new Date(String(tsRaw));
          if (!isNaN(d.getTime())) ts = d.getTime();
        }
      }
      if (best === null || ts > bestTs) { best = s; bestTs = ts; }
    });
    return best || list[list.length - 1];
  }
  if (typeof data === "object" && (
    data.total_credits !== undefined || data.total_credits_nanos !== undefined ||
    data.remaining_credit !== undefined || data.remaining_credit_nanos !== undefined ||
    data.total_usage !== undefined || data.total_usage_nanos !== undefined)) return data;
  return null;
}

function orCreditsCount(data) {
  if (Array.isArray(data)) return data.length;
  if (data && Array.isArray(data.snapshots)) return data.snapshots.length;
  if (data && Array.isArray(data.rows)) return data.rows.length;
  return usagePickNumber(data, ["count", "snapshot_count", "snapshots_count"]);
}

function orPurchasesList(data) {
  if (!data) return [];
  if (Array.isArray(data)) return data.filter(function (x) { return x && typeof x === "object"; });
  const list = usagePickRaw(data, ["purchases", "rows", "items", "records"]);
  if (Array.isArray(list)) return list.filter(function (x) { return x && typeof x === "object"; });
  return [];
}

function orCreditsCardHtml() {
  let html = '<div class="card"><div class="card-head"><h3>OpenRouter credits, purchases &amp; fees</h3>' +
    '<span class="row-status">Balance snapshot and manual purchase/fee records · per currency</span></div>';
  if (openRouterState.creditsError) {
    html += orNotice(openRouterState.creditsError, "OpenRouter credits");
  } else if (!openRouterState.credits) {
    html += '<p class="state">' + (openRouterState.loading ? "Loading credits…" : "No credits snapshot yet.") + "</p>";
  } else {
    const snap = orLatestCredits(openRouterState.credits);
    if (!snap) {
      html += '<p class="empty">No credits snapshot recorded yet.</p>';
    } else {
      const cur = snap.currency || snap.currency_code || "USD";
      const count = orCreditsCount(openRouterState.credits);
      const remaining = orRowMoney(snap, ["remaining_credit_nanos", "remaining_balance_nanos", "remaining_nanos", "remaining_credit_usd", "remaining_balance_usd", "remaining_credit", "remaining_balance", "remaining"], cur);
      const totalCredits = orRowMoney(snap, ["total_credits_nanos", "total_credits_usd", "total_credits"], cur);
      const totalUsage = orRowMoney(snap, ["total_usage_nanos", "total_usage_usd", "total_usage"], cur);
      const grantCredits = orRowMoney(snap, ["grant_credits_nanos", "grant_credits_usd", "grant_credits"], cur);
      const grantUsage = orRowMoney(snap, ["grant_usage_nanos", "grant_usage_usd", "grant_usage"], cur);
      const observed = usagePickRaw(snap, ["observed_at", "captured_at", "created_at", "timestamp"]);
      html += '<div class="or-metrics">' +
        '<div class="or-metric"><div class="or-metric-label">Remaining balance</div><div class="or-metric-value">' + remaining + "</div></div>" +
        '<div class="or-metric"><div class="or-metric-label">Total credits</div><div class="or-metric-value">' + totalCredits + "</div></div>" +
        '<div class="or-metric"><div class="or-metric-label">Total usage (lifetime)</div><div class="or-metric-value">' + totalUsage + "</div></div>" +
        '<div class="or-metric"><div class="or-metric-label">Grant credits</div><div class="or-metric-value">' + grantCredits + "</div></div>" +
        '<div class="or-metric"><div class="or-metric-label">Grant usage</div><div class="or-metric-value">' + grantUsage + "</div></div>" +
        '<div class="or-metric"><div class="or-metric-label">Captured</div><div class="or-metric-value">' + orDateText(observed) + "</div></div>" +
        "</div>";
      html += '<p class="usage-note">Snapshots recorded: <strong>' + (count === null ? "—" : esc(fmtNum(count))) +
        "</strong>. <strong>Grants caveat:</strong> grant credits/usages are active-only; the remaining balance is a snapshot asset (not an expense) and lifetime <code>total_usage</code> is not a period total — compare against a range delta in reconciliation. Currency is never mixed or FX-converted.</p>";
    }
  }
  html += '<h4 class="or-subhead">Credit purchases (manual records)</h4>';
  html += '<p class="usage-note">OpenRouter exposes no purchase-history or create-purchase API — records below are manual/CSV only. Purchases are prepayments (cash flow), not inference spend; platform fees are kept separate and neither is double-counted as inference expense.</p>';
  if (openRouterState.purchasesError) {
    html += orNotice(openRouterState.purchasesError, "OpenRouter purchases");
  } else {
    const list = orPurchasesList(openRouterState.purchases);
    if (!list.length) {
      html += '<p class="empty">No purchase records yet.</p>';
    } else {
      const body = list.map(function (p) {
        const cur = p.currency || p.currency_code || "unspecified";
        return [
          orDateText(usagePickRaw(p, ["purchased_at", "date", "purchased_on", "created_at"])),
          orRowMoney(p, ["credit_amount_nanos", "credit_amount_usd", "credit_amount"], cur),
          orRowMoney(p, ["platform_fee_nanos", "platform_fee_usd", "platform_fee"], cur),
          orRowMoney(p, ["total_charged_nanos", "total_charged_usd", "total_charged"], cur),
          esc(String(usagePickRaw(p, ["source", "kind"]) || "manual")),
          p.external_id ? "<code>" + esc(String(p.external_id)) + "</code>" : "—",
          esc(String(usagePickRaw(p, ["notes", "note", "memo"]) || "—"))
        ];
      });
      html += table(["Date", "Credit amount", "Platform fee", "Total charged", "Kind", "Reference", "Note"], body);
    }
  }
  html += '<div class="or-actions"><button type="button" class="btn btn-sm" data-or-action="add-purchase"' +
    (orUnavailable(openRouterState.purchasesError) ? " disabled" : "") + ">Add purchase…</button></div></div>";
  return html;
}

export { loadOpenRouter, renderOpenRouterPanel, orPanelHtml, orConnectionCardHtml, refreshOrActivity, orActivityRows, orImportResultHtml, orImportCardHtml, orGenerationCardHtml, orProviderResponses, orGenerationResultHtml, orLatestCredits, orCreditsCount, orPurchasesList, orCreditsCardHtml };
