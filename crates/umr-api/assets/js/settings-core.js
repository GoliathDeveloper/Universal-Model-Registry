import { esc } from "./core.js";

const settingsState = {
  category: "general",
  search: "",
  settings: null,
  settingsError: null,
  registryFromSettings: null,
  stats: null,
  statsError: null,
  prefs: null,
  prefsError: null,
  prefsUnavailable: false,
  gateway: null,
  gatewayError: null,
  arcadedb: null,
  arcadedbError: null,
  profiles: [],
  profilesError: null,
  openrouterStatus: null,
  openrouterError: null,
  remoteKeys: null,
  remoteKeysError: null,
  deployments: [],
  paneNotice: null
};

const SETTINGS_CATEGORIES = [
  {
    id: "general",
    label: "General",
    icon: '<circle cx="12" cy="12" r="3"/><path d="M12 2.8v2.1M12 19.1v2.1M4.5 7.2l1.8 1.1M17.7 15.7l1.8 1.1M4.5 16.8l1.8-1.1M17.7 8.3l1.8-1.1M9.4 4.4l1 1.8M13.6 17.8l1 1.8M9.4 19.6l1-1.8M13.6 6.2l1-1.8"/>'
  },
  {
    id: "desktop",
    label: "Appearance & Desktop",
    icon: '<rect x="3" y="4" width="18" height="12" rx="2"/><path d="M8 20h8M12 16v4"/>'
  },
  {
    id: "gateway",
    label: "Gateway",
    icon: '<circle cx="12" cy="12" r="9"/><path d="M3 12h18M12 3c2.5 2.4 3.8 5.4 3.8 9S14.5 18.6 12 21c-2.5-2.4-3.8-5.4-3.8-9S9.5 5.4 12 3Z"/>'
  },
  {
    id: "discovery",
    label: "Discovery & Sync",
    icon: '<path d="M20 12a8 8 0 1 1-2.6-5.9"/><path d="M20 4v4h-4"/><path d="M12 8v4l1.8 2.2" stroke-width="1.5"/>'
  },
  {
    id: "backups",
    label: "Backups & Retention",
    icon: '<rect x="3" y="4" width="18" height="5" rx="1.5"/><path d="M5 9v9.5A1.5 1.5 0 0 0 6.5 20h11a1.5 1.5 0 0 0 1.5-1.5V9"/><path d="M10 13h4"/>'
  },
  {
    id: "usage",
    label: "Usage & Privacy",
    icon: '<path d="M4 20V4"/><path d="M4 20h16"/><path d="M8 15.5l3.4-4.2 2.9 2.4 4.2-5.2"/><circle cx="18.5" cy="8.5" r="1.5"/>'
  },
  {
    id: "openrouter",
    label: "OpenRouter",
    icon: '<circle cx="12" cy="12" r="9"/><path d="M4 12h16M12 3c2.5 2.4 3.8 5.4 3.8 9S14.5 18.6 12 21c-2.5-2.4-3.8-5.4-3.8-9S9.5 5.4 12 3Z"/>'
  },
  {
    id: "remote",
    label: "Remote Access",
    icon: '<rect x="5" y="11" width="14" height="9" rx="2"/><path d="M8 11V8a4 4 0 0 1 8 0v3"/>'
  },
  {
    id: "about",
    label: "About",
    icon: '<circle cx="12" cy="12" r="9"/><path d="M12 11v5M12 8h.01"/>'
  }
];

function normalizeSettingsResponse(res) {
  if (!res || typeof res !== "object") return {};
  if (res.settings && typeof res.settings === "object") return Object.assign({}, res.settings);
  return Object.assign({}, res);
}

function settingsPathDirname(p) {
  const s = String(p || "");
  const i = s.lastIndexOf("/");
  if (i < 0) return "";
  return i === 0 ? "/" : s.slice(0, i);
}

function settingsRegistryPath() {
  const stats = settingsState.stats || {};
  const server = stats.server || {};
  const s = settingsState.settings || {};
  return server.registry_path || settingsState.registryFromSettings || s.registry || "";
}

function settingsCounts() {
  const stats = settingsState.stats || {};
  const reg = stats.registry || {};
  return {
    providers: reg.providers,
    models: reg.models,
    deployments: reg.deployments,
    profiles: reg.profiles,
    agents: reg.agents
  };
}

function settingsGatewayInfo() {
  const g = settingsState.gateway;
  if (g && typeof g === "object") return g;
  const stats = settingsState.stats || {};
  if (stats.gateway && typeof stats.gateway === "object") return stats.gateway;
  return null;
}

function settingsRow(label, desc, controlHtml, opts) {
  opts = opts || {};
  return (
    '<div class="settings-row' + (opts.stack ? " settings-row-stack" : "") + '">' +
    '<div class="settings-row-main"><div class="settings-row-label">' + label + "</div>" +
    (desc ? '<div class="settings-row-desc">' + desc + "</div>" : "") +
    "</div>" +
    '<div class="settings-row-control">' + (controlHtml || "") +
    (opts.status ? ' <span class="row-status">' + esc(opts.status) + "</span>" : "") +
    "</div></div>"
  );
}

function settingsSection(title, rowsHtml) {
  return (
    '<section class="settings-section">' +
    (title ? '<h3 class="settings-section-title">' + esc(title) + "</h3>" : "") +
    '<div class="inset-group">' + rowsHtml + "</div></section>"
  );
}

function switchControl(attrs, checked, disabled, label) {
  return (
    '<label class="switch" title="' + esc(label || "") + '">' +
    '<input type="checkbox" role="switch" aria-label="' + esc(label || "") + '" ' + attrs +
    (checked ? " checked" : "") + (disabled ? " disabled" : "") + ">" +
    '<span class="switch-track"><span class="switch-thumb"></span></span>' +
    "</label>"
  );
}

function settingsValueHtml(value) {
  if (value === null || value === undefined || value === "") return '<span class="settings-value-empty">—</span>';
  return esc(value);
}

export { settingsState, SETTINGS_CATEGORIES, normalizeSettingsResponse, settingsPathDirname, settingsRegistryPath, settingsCounts, settingsGatewayInfo, settingsRow, settingsSection, switchControl, settingsValueHtml };
