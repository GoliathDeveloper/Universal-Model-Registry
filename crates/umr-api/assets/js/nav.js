import { appState, settingsWindowMode, tabs } from "./core.js";

// Tab renderers registry — populated by the app entry module (`/app.js`).
export const renderers = {};

function showTab(name) {
  const tab = String(name || "").replace(/^#\/?/, "").toLowerCase();
  if (!renderers[tab]) return false;
  // In settings-window mode only the Settings view exists; other tab
  // requests are harmless no-ops (the main nav is hidden).
  if (settingsWindowMode && tab !== "settings") return false;
  appState.tab = tab;
  const btn = tabs.querySelector('button[data-tab="' + tab + '"]');
  tabs.querySelectorAll("button[data-tab]").forEach(function (b) {
    b.classList.toggle("active", b === btn);
  });
  const titleEl = document.getElementById("topbar-title");
  if (titleEl) titleEl.textContent = btn ? btn.textContent.trim() : tab;
  renderers[tab]();
  return true;
}

function tabFromHash() {
  const raw = String(location.hash || "").replace(/^#\/?/, "").toLowerCase();
  return raw === "settings-window" ? "" : raw;
}

export { showTab, tabFromHash };
