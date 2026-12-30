import { api, appState, loading, pageHeader, setHtml, settingsWindowMode } from "./core.js";
import { orFetchStatus } from "./openrouter-core.js";
import { applyEnhancedReadability } from "./settings-actions.js";
import { normalizeSettingsResponse, settingsState } from "./settings-core.js";
import { mountSettingsPane, settingsNavHtml } from "./settings-panes.js";

function renderSettings() {
  let html = settingsWindowMode
    ? ""
    : pageHeader("Settings", "Registry, desktop, gateway, and maintenance preferences");
  if (settingsWindowMode) {
    // Transparent drag strip spanning the top of the Settings window
    // (covers the right pane's top edge; the categories header already has
    // its own drag region). Sits in the reserved top padding, above the
    // category buttons, so it never blocks controls.
    html += '<div class="settings-drag-strip" data-tauri-drag-region="deep" aria-hidden="true"></div>';
  }
  html += '<div class="settings-layout">' +
    '<nav id="settings-nav" class="settings-nav" aria-label="Settings categories">' + settingsNavHtml() + "</nav>" +
    '<div id="settings-pane" class="settings-pane"></div>' +
    "</div>";
  setHtml(html);
  mountSettingsPane();
}

async function showSettings() {
  loading("settings");
  const results = await Promise.allSettled([
    api("/api/v1/settings"),
    api("/api/v1/stats"),
    api("/api/v1/desktop/preferences"),
    api("/api/v1/gateway/status"),
    api("/api/v1/profiles"),
    orFetchStatus(),
    api("/api/v1/remote-keys"),
    api("/api/v1/deployments"),
    api("/api/v1/arcadedb/status")
  ]);
  if (appState.tab !== "settings") return;

  const settingsRes = results[0];
  if (settingsRes.status === "fulfilled") {
    const raw = settingsRes.value || {};
    settingsState.settings = normalizeSettingsResponse(raw);
    settingsState.registryFromSettings = raw.registry || (raw.settings && raw.settings.registry) || null;
    settingsState.settingsError = null;
  } else {
    settingsState.settings = settingsState.settings || null;
    settingsState.settingsError = settingsRes.reason;
  }

  const statsRes = results[1];
  if (statsRes.status === "fulfilled") {
    settingsState.stats = statsRes.value || {};
    settingsState.statsError = null;
  } else {
    settingsState.stats = settingsState.stats || null;
    settingsState.statsError = statsRes.reason;
  }

  const prefsRes = results[2];
  if (prefsRes.status === "fulfilled") {
    const val = prefsRes.value || {};
    settingsState.prefs = val;
    settingsState.prefsError = null;
    settingsState.prefsUnavailable = !val.preferences || typeof val.preferences !== "object";
  } else {
    settingsState.prefs = settingsState.prefs || null;
    settingsState.prefsError = prefsRes.reason;
    settingsState.prefsUnavailable = !!(prefsRes.reason && prefsRes.reason.status === 404);
  }
  applyEnhancedReadability();

  const gwRes = results[3];
  if (gwRes.status === "fulfilled") {
    settingsState.gateway = gwRes.value || {};
    settingsState.gatewayError = null;
  } else {
    settingsState.gateway = settingsState.gateway || null;
    settingsState.gatewayError = gwRes.reason;
  }

  const profRes = results[4];
  if (profRes.status === "fulfilled") {
    settingsState.profiles = (profRes.value && profRes.value.profiles) || [];
    settingsState.profilesError = null;
  } else {
    settingsState.profiles = settingsState.profiles || [];
    settingsState.profilesError = profRes.reason;
  }

  const orRes = results[5];
  if (orRes && orRes.status === "fulfilled") {
    settingsState.openrouterStatus = orRes.value || {};
    settingsState.openrouterError = null;
  } else if (orRes) {
    settingsState.openrouterStatus = settingsState.openrouterStatus || null;
    settingsState.openrouterError = orRes.reason;
  }

  const rkRes = results[6];
  if (rkRes && rkRes.status === "fulfilled") {
    settingsState.remoteKeys = rkRes.value || { keys: [] };
    settingsState.remoteKeysError = null;
  } else if (rkRes) {
    settingsState.remoteKeys = null;
    settingsState.remoteKeysError = rkRes.reason;
  }

  const depRes = results[7];
  if (depRes && depRes.status === "fulfilled") {
    settingsState.deployments = (depRes.value && depRes.value.deployments) || [];
  }

  const arcadeRes = results[8];
  if (arcadeRes && arcadeRes.status === "fulfilled") {
    settingsState.arcadedb = arcadeRes.value || {};
    settingsState.arcadedbError = null;
  } else if (arcadeRes) {
    settingsState.arcadedb = settingsState.arcadedb || null;
    settingsState.arcadedbError = arcadeRes.reason;
  }

  settingsState.paneNotice = null;
  renderSettings();
}

export { renderSettings, showSettings };
