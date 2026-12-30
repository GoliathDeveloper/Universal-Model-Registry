// UMR browser app — ES module entry. Imports the view modules and wires the
// tab router (see ./js/nav.js) and startup behaviour.

import { api, appState, settingsWindowMode, tabs } from "./js/core.js";
import { renderers, showTab, tabFromHash } from "./js/nav.js";
import { applyEnhancedReadability } from "./js/settings-actions.js";
import { settingsState } from "./js/settings-core.js";
import { showSettings } from "./js/settings-view.js";
import { showDashboard } from "./js/dashboard.js";
import { showProviders } from "./js/providers.js";
import { showModels } from "./js/models.js";
import { showDeployments } from "./js/deployments.js";
import { showProfiles } from "./js/profiles.js";
import { showAgents } from "./js/agents.js";
import { showImport } from "./js/import.js";
import { showSync } from "./js/sync.js";
import { showUsage } from "./js/usage-core.js";
import { showCompatibility } from "./js/compatibility.js";
import { showStats } from "./js/stats.js";
import { showGateway } from "./js/gateway.js";

Object.assign(renderers, {
  dashboard: showDashboard,
  stats: showStats,
  usage: showUsage,
  compatibility: showCompatibility,
  providers: showProviders,
  models: showModels,
  deployments: showDeployments,
  profiles: showProfiles,
  agents: showAgents,
  import: showImport,
  sync: showSync,
  settings: showSettings,
  gateway: showGateway
});

// Called by the desktop shell (Settings… menu item / window event) and from
// hash links such as #settings.
window.__umrShowTab = showTab;

tabs.addEventListener("click", function (event) {
  const btn = event.target.closest("button[data-tab]");
  if (!btn) return;
  showTab(btn.getAttribute("data-tab"));
});

window.addEventListener("hashchange", function () {
  if (settingsWindowMode) return;
  const tab = tabFromHash();
  if (tab && renderers[tab] && tab !== appState.tab) showTab(tab);
});

// Apply the enhanced-readability preference as early as possible so the
// class is present even before the Settings screen is opened.
api("/api/v1/desktop/preferences").then(function (res) {
  const p = res && res.preferences && typeof res.preferences === "object" ? res.preferences : null;
  if (!p) return;
  if (!settingsState.prefs) settingsState.prefs = res;
  applyEnhancedReadability();
}).catch(function () {});

if (settingsWindowMode) {
  showTab("settings");
} else {
  const initialTab = tabFromHash();
  if (initialTab && renderers[initialTab]) {
    showTab(initialTab);
  } else {
    renderers[appState.tab]();
  }
}
