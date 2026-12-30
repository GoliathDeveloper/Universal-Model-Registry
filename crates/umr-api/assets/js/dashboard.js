import { api, badge, errHtml, esc, list, loading, pageHeader, setHtml, showError, table, toast, umrConfirm } from "./core.js";
import { refreshAgentModels } from "./compatibility.js";


async function showDashboard() {
  loading("dashboard");
  try {
    const results = await Promise.all([
      api("/api/v1/summary"),
      api("/api/v1/sync/history"),
      api("/api/v1/agents/pi/extension").catch(function () { return null; })
    ]);
    const s = results[0];
    const history = results[1];
    const piExt = results[2];
    const stats = [
      ["Providers", s.providers],
      ["Models", s.models],
      ["Deployments", s.deployments],
      ["Profiles", s.profiles],
      ["Agents", s.agents]
    ];
    let html = pageHeader(
      "Dashboard",
      "Registry overview and recent write activity",
      '<button id="dashboard-refresh-models-btn" class="btn btn-primary btn-sm" title="Refresh the umr-gateway model list in every detected coding agent">Refresh models in agents</button>'
    ) + '<div class="cards">';
    stats.forEach(function (st) {
      html +=
        '<div class="stat"><div class="label">' + esc(st[0]) +
        '</div><div class="value">' + esc(st[1]) + "</div></div>";
    });
    html += "</div>";
    html +=
      '<div class="card"><h3>Registry</h3><p><code>' + esc(s.registry) + "</code></p>" +
      "<p>Default profile: " +
      (s.settings.default_profile
        ? badge(s.settings.default_profile, "info")
        : '<span class="empty">(none)</span>') +
      "</p>";
    if (s.errors && s.errors.length) {
      html += '<div class="notice notice-err">Validation problems:' + list(s.errors) + "</div>";
    } else {
      html += '<div class="notice notice-ok">Registry is valid.</div>';
    }
    html += "</div>";

    const runs = (history.runs || []).slice().reverse();
    html += '<div class="card"><h3>Recent write runs</h3>';
    html += table(
      ["Kind", "When (unix)", "Detail"],
      runs.map(function (r) {
        return [esc(r.kind), esc(r.at), "<code>" + esc(JSON.stringify(r.detail)) + "</code>"];
      })
    );
    html += "</div>";

    // First-launch prompt: if Pi is installed and its UMR gateway provider
    // extension is missing or outdated, offer to install it.
    if (piExt && piExt.detected && !piExt.up_to_date) {
      html += '<div class="card"><h3>Pi extension</h3>' +
        '<p class="state">Pi was detected, but the UMR gateway provider extension is ' +
        (piExt.installed ? "out of date" : "not installed") +
        '. It lets Pi discover UMR gateway models dynamically (refreshModels).</p>' +
        '<div class="row"><button id="dashboard-install-pi-ext-btn" class="btn btn-primary btn-sm">' +
        (piExt.installed ? "Update" : "Install") + ' Pi extension</button></div>' +
        '<p class="field-help">Installs <code>' + esc(piExt.path) +
        '</code> (UMR-managed extension file).</p></div>';
    }

    setHtml(html);
    const dashRefresh = document.getElementById("dashboard-refresh-models-btn");
    if (dashRefresh) dashRefresh.addEventListener("click", refreshAgentModels);
    const piExtBtn = document.getElementById("dashboard-install-pi-ext-btn");
    if (piExtBtn) piExtBtn.addEventListener("click", async function () {
      if (!await umrConfirm("Install the UMR gateway provider extension for Pi?\n\nWrites " + piExt.path + ".")) return;
      try {
        const r = await api("/api/v1/agents/pi/extension", { body: { confirm: true } });
        toast("Pi extension " + (r.updated ? "installed" : "up to date") + ".", "ok");
        showDashboard();
      } catch (err) {
        toast("Could not install Pi extension: " + errHtml(err), "err");
      }
    });
  } catch (err) {
    showError(err);
  }
}
export { showDashboard };
