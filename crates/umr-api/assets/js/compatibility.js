import { api, errHtml, esc, list, loading, pageHeader, setHtml, toast, umrConfirm, view } from "./core.js";
import { usageState } from "./usage-core.js";
import { usageIntegrationsHtml } from "./usage-view.js";


// ---- Compatibility & integrations tab ------------------------------------
async function showCompatibility() {
  loading("compatibility");
  try {
    const data = await api("/api/v1/usage/integrations");
    usageState.integrations = data || null;
    usageState.integrationsError = null;
  } catch (err) {
    usageState.integrations = null;
    usageState.integrationsError = err;
  }
  renderCompatibility();
}

function renderCompatibility() {
  let html = pageHeader(
    "Compatibility & integrations",
    "Agent adapter capability and telemetry coverage",
    '<button id="compatibility-refresh-btn" class="btn btn-sm">Refresh</button>'
  );
  html += '<div class="card"><div class="card-head"><h3>Compatibility &amp; integrations</h3>' +
    '<span class="row-status">Agent adapter capability and telemetry coverage</span></div>' +
    usageIntegrationsHtml() + "</div>";
  setHtml(html);
  const refreshBtn = document.getElementById("compatibility-refresh-btn");
  if (refreshBtn) refreshBtn.addEventListener("click", function () { showCompatibility(); });
  view.querySelectorAll('[data-usage-retry="all"]').forEach(function (btn) {
    btn.addEventListener("click", function () { showCompatibility(); });
  });
}

async function refreshAgentModels() {
  if (!await umrConfirm(
    "Refresh the umr-gateway model list in every detected coding agent (OpenCode, Pi) from UMR's enabled gateway models?\n\nEach agent config file is backed up first."
  )) return;
  try {
    const res = await api("/api/v1/agents/refresh-models", { body: { confirm: true } });
    const parts = (res.agents || []).map(function (a) {
      if (a.error) return esc(a.agent) + ": " + esc(a.error);
      if (!a.detected) return esc(a.agent) + ": not detected";
      if (!a.updated) return esc(a.agent) + ": " + esc(a.reason || "unchanged");
      return esc(a.agent) + ": " + esc(a.models) + " models (backup " + esc(a.backup) + ")";
    });
    toast("Models refreshed — " + (parts.join(" · ") || "no agents"), "ok");
  } catch (err) {
    toast("Could not refresh models: " + errHtml(err), "err");
  }
}
export { refreshAgentModels, renderCompatibility, showCompatibility };
