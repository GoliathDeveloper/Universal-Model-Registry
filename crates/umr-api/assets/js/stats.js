import { api, appState, badge, esc, fmtCost, fmtLatency, fmtNum, loading, localDriftSummary, localTelemetryLine, pageHeader, setHtml, showError, table } from "./core.js";


// -- Stats / telemetry tab -------------------------------------------------
let statsRequestId = 0;

async function showStats() {
  const requestId = ++statsRequestId;
  loading("stats");
  try {
    const data = await api("/api/v1/stats");
    if (requestId !== statsRequestId || appState.tab !== "stats") return;
    renderStats(data);
  } catch (err) {
    if (requestId !== statsRequestId || appState.tab !== "stats") return;
    showError(err);
  }
}

function renderStats(data) {
  const g = data.gateway || {};
  const usage = g.usage || null;
  const running = !!g.running;

  let html = pageHeader("Stats", "Gateway usage, per-model breakdown, and local server telemetry");
  html += '<div class="row"><button id="stats-refresh-btn" class="btn">Refresh</button></div>';

  const cards = [
    ["Requests", usage ? fmtNum(usage.requests) : "—"],
    ["Total Tokens", usage ? fmtNum(usage.total_tokens) : "—"],
    ["Prompt Tokens", usage ? fmtNum(usage.prompt_tokens) : "—"],
    ["Output Tokens", usage ? fmtNum(usage.completion_tokens) : "—"],
    ["Estimated Cost (USD)", usage ? fmtCost(usage.estimated_cost) : "—"],
    ["Last Latency (ms)", usage ? fmtLatency(usage.last_latency_ms) : "—"]
  ];
  html += '<div class="cards">';
  cards.forEach(function (c) {
    html += '<div class="stat"><div class="label">' + esc(c[0]) +
      '</div><div class="value">' + esc(c[1]) + "</div></div>";
  });
  html += "</div>";

  html += '<div class="card"><h3>Gateway</h3><p>Status: ' +
    (running ? badge("Running", "ok") : badge("Stopped", "muted"));
  if (running && g.url) {
    html += ' · URL: <code>' + esc(g.url) + "</code>";
  }
  html += "</p>";
  if (!usage) {
    html += '<p class="state">Start the gateway in the Gateway tab to collect live usage.</p>';
  }
  html += "</div>";

  const modelRows = [];
  if (usage && usage.models) {
    Object.keys(usage.models).sort().forEach(function (model) {
      const m = usage.models[model] || {};
      modelRows.push([
        "<code>" + esc(model) + "</code>",
        esc(fmtNum(m.requests || 0)),
        esc(fmtNum(m.prompt_tokens || 0)),
        esc(fmtNum(m.completion_tokens || 0)),
        esc(fmtNum(m.total_tokens || 0)),
        esc(fmtCost(m.estimated_cost || 0))
      ]);
    });
  }
  html += '<div class="card"><h3>Per-model usage</h3>' +
    table(["Model", "Requests", "Prompt", "Output", "Total", "Cost"], modelRows) +
    "</div>";

  html += '<div class="card"><h3>Local servers telemetry</h3>' +
    '<div id="stats-local"><p class="state">Loading local telemetry…</p></div></div>';

  const activity = data.activity || {};
  const counts = activity.counts || {};
  const runs = (activity.sync_history || []).map(function (r) {
    return [esc(r.kind), esc(r.at), "<code>" + esc(JSON.stringify(r.detail)) + "</code>"];
  });
  html += '<div class="card"><h3>Activity</h3>' +
    '<p>Recorded write runs: ' + esc(counts.total === undefined ? 0 : counts.total) + "</p>" +
    table(["Kind", "When (unix)", "Detail"], runs) + "</div>";

  const server = data.server || {};
  html += '<div class="card"><h3>Server</h3><p>Version <code>' + esc(server.version || "—") +
    "</code> · OS <code>" + esc(server.os || "—") + "</code> · Registry <code>" +
    esc(server.registry_path || "—") + "</code></p></div>";

  setHtml(html);

  const refreshBtn = document.getElementById("stats-refresh-btn");
  if (refreshBtn) {
    refreshBtn.addEventListener("click", function () {
      showStats();
    });
  }
  loadStatsLocalTelemetry();
}

async function loadStatsLocalTelemetry() {
  const initial = document.getElementById("stats-local");
  if (!initial) return;
  initial.innerHTML = '<p class="state">Loading local telemetry…</p>';
  try {
    const data = await api("/api/v1/discovery/local");
    if (appState.tab !== "stats") return;
    const el = document.getElementById("stats-local");
    if (!el) return;
    const servers = data.servers || [];
    if (!servers.length) {
      el.innerHTML = '<p class="empty">No local servers configured.</p>';
      return;
    }
    let h = "";
    servers.forEach(function (s) {
      if (!s.reachable) {
        h += '<div class="local-row local-unreachable"><p><code>' + esc(s.url) + "</code> " +
          badge("unreachable", "muted") + "</p></div>";
        return;
      }
      const st = s.stats;
      const drift = s.drift || {};
      h += '<div class="local-row"><p><code>' + esc(s.url) + "</code> " +
        badge("reachable", "ok") + " " + localDriftSummary(drift) + "</p>" +
        localTelemetryLine(st) + "</div>";
    });
    el.innerHTML = h;
  } catch (err) {
    if (appState.tab !== "stats") return;
    const el = document.getElementById("stats-local");
    if (el) {
      el.innerHTML = '<div class="notice notice-err">' + esc(err.message) + "</div>";
    }
  }
}
export { loadStatsLocalTelemetry, renderStats, showStats, statsRequestId };
