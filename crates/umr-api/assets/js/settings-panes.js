import { api, badge, errHtml, esc, field, settingsWindowMode } from "./core.js";
import { renderUsageSettingsPane } from "./usage-settings.js";
import { renderRemoteAccessPane } from "./remote-access.js";
import { renderOpenRouterPane } from "./openrouter-actions.js";
import { wireSettingsPane } from "./settings-actions.js";
import { SETTINGS_CATEGORIES, settingsCounts, settingsGatewayInfo, settingsPathDirname, settingsRegistryPath, settingsRow, settingsSection, settingsState, settingsValueHtml, switchControl } from "./settings-core.js";

function renderGeneralPane() {
  const s = settingsState.settings;
  const stats = settingsState.stats || {};
  const server = stats.server || {};
  const counts = settingsCounts();
  let html = "";

  if (!s && settingsState.settingsError) {
    html += '<div class="notice notice-err">Could not load registry settings: ' + errHtml(settingsState.settingsError) + "</div>";
  }
  if (!settingsState.stats && settingsState.statsError) {
    html += '<div class="notice notice-warn">Could not load stats: ' + errHtml(settingsState.statsError) + "</div>";
  }

  const currentDefault = s && s.default_profile ? String(s.default_profile) : "";
  const profileOptions = [{ value: "", label: "(none)" }].concat(
    (settingsState.profiles || []).map(function (p) {
      return { value: p.id, label: p.id + (p.name ? " — " + p.name : "") };
    })
  );
  if (currentDefault && !profileOptions.some(function (o) { return o.value === currentDefault; })) {
    profileOptions.push({ value: currentDefault, label: currentDefault + " (missing)" });
  }
  const profileSelect =
    '<select id="default-profile-select" class="settings-input" data-prev="' + esc(currentDefault) + '"' +
    (!s ? " disabled" : "") + ' aria-label="Default profile">' +
    profileOptions.map(function (o) {
      return '<option value="' + esc(o.value) + '"' + (o.value === currentDefault ? " selected" : "") + ">" + esc(o.label) + "</option>";
    }).join("") +
    "</select>";

  if (settingsState.profilesError) {
    html += '<div class="notice notice-warn">Profiles unavailable: ' + errHtml(settingsState.profilesError) + "</div>";
  }

  html += settingsSection("Registry",
    settingsRow("Registry path", "Active registry file on disk",
      '<span class="settings-row-value"><code>' + esc(settingsRegistryPath() || "—") + "</code></span>") +
    settingsRow("UMR version", "API and registry version",
      '<span class="settings-row-value">' + esc(server.version || (s && s.version) || "—") + "</span>") +
    settingsRow("Operating system", "Host platform",
      '<span class="settings-row-value">' + esc(server.os || "—") + "</span>") +
    settingsRow("Default profile", "Used by agents and gateway when no explicit profile is requested.",
      profileSelect + ' <span class="row-status" id="default-profile-status"></span>')
  );

  html += settingsSection("Registry contents",
    settingsRow("Providers", "Configured provider endpoints", '<span class="settings-count">' + settingsValueHtml(counts.providers) + "</span>") +
    settingsRow("Models", "Registered model entries", '<span class="settings-count">' + settingsValueHtml(counts.models) + "</span>") +
    settingsRow("Deployments", "Model and provider bindings", '<span class="settings-count">' + settingsValueHtml(counts.deployments) + "</span>") +
    settingsRow("Profiles", "Reusable deployment chains", '<span class="settings-count">' + settingsValueHtml(counts.profiles) + "</span>") +
    settingsRow("Agents", "Registry agent entries", '<span class="settings-count">' + settingsValueHtml(counts.agents) + "</span>") +
    settingsRow("Default profile (registry)", "Current default recorded in settings",
      '<span class="settings-row-value">' + (currentDefault ? badge(currentDefault, "info") : '<span class="settings-value-empty">(none)</span>') + "</span>")
  );

  html += settingsSection("Validation",
    '<div class="settings-row settings-row-stack">' +
    '<div class="settings-row-main"><div class="settings-row-label">Validate registry</div>' +
    '<div class="settings-row-desc">Read-only check of the active registry (or an explicit file). No files are written.</div></div>' +
    '<div class="settings-validate-form">' +
    '<input id="validate-file" class="settings-input" type="text" placeholder="Optional file path (blank = active registry)" aria-label="Registry file to validate">' +
    '<button id="validate-btn" class="btn btn-primary btn-sm">Validate registry</button>' +
    "</div>" +
    '<div id="validate-result" class="settings-validate-result"></div>' +
    "</div>"
  );

  return html;
}

function renderDesktopPane() {
  const prefs = settingsState.prefs || null;
  const p = prefs && prefs.preferences && typeof prefs.preferences === "object" ? prefs.preferences : null;
  const available = !!p && !settingsState.prefsUnavailable;
  const showInDock = available && p.show_in_dock !== undefined ? !!p.show_in_dock : true;
  const autoStart = available && p.auto_start_gateway !== undefined ? !!p.auto_start_gateway : false;
  const readability = available && p.enhanced_readability !== undefined ? !!p.enhanced_readability : false;
  const refresh = available && p.refresh_interval_secs !== undefined ? Number(p.refresh_interval_secs) : 2;
  const numberScale = available && p.number_scale === "exact" ? "exact" : "higher";
  const tray = available && p.tray_items && typeof p.tray_items === "object" ? p.tray_items : null;
  const trayVal = function (key) { return tray && tray[key] !== undefined ? !!tray[key] : true; };
  let html = "";

  if (settingsState.prefsError && !available) {
    html += '<div class="notice notice-info">' +
      (settingsState.prefsUnavailable
        ? "Desktop preferences are unavailable in this build."
        : "Desktop preferences are currently unavailable: " + errHtml(settingsState.prefsError)) +
      "</div>";
  }

  function prefControl(attrs, checked, label, idAttr) {
    if (!available) return '<span class="settings-row-value">Unavailable</span>';
    return switchControl(attrs, checked, false, label);
  }

  const dockControl = prefControl('id="desktop-dock-toggle" data-desktop-pref="show_in_dock"', showInDock, "Show in Dock & Cmd+Tab");
  const autoStartControl = prefControl('id="desktop-auto-start-toggle" data-desktop-pref="auto_start_gateway"', autoStart, "Start gateway automatically on launch");
  const readabilityControl = prefControl('id="desktop-readability-toggle" data-desktop-pref="enhanced_readability"', readability, "Enhanced readability");

  html += settingsSection("Dock & launch",
    settingsRow(
      "Show in Dock &amp; Cmd+Tab",
      "Applied live by the desktop app; also available from the menu-bar tray toggle." +
        (available ? "" : ' <span class="settings-inline-note">Desktop preferences unavailable in this build.</span>'),
      dockControl,
      { stack: false }
    ) +
    settingsRow(
      "Start gateway automatically on launch",
      "Launch the loopback inference gateway when the desktop app starts.",
      autoStartControl,
      { stack: false }
    )
  );

  const intervalChoices = [1, 2, 5, 10, 30, 60];
  const intervals = intervalChoices.slice();
  if (available && intervals.indexOf(refresh) === -1 && Number.isFinite(refresh)) intervals.push(refresh);
  intervals.sort(function (a, b) { return a - b; });
  const intervalSelect = available
    ? '<select id="desktop-refresh-select" class="settings-input" data-desktop-pref-select="refresh_interval_secs" aria-label="Menu-bar refresh interval">' +
      intervals.map(function (sec) {
        return '<option value="' + sec + '"' + (sec === refresh ? " selected" : "") + ">" + sec + "s</option>";
      }).join("") +
      "</select>"
    : '<span class="settings-row-value">Unavailable</span>';

  const scaleControl = available
    ? '<div class="segmented" role="group" aria-label="Number scale">' +
      '<button type="button" class="segmented-btn' + (numberScale === "higher" ? " active" : "") + '" data-number-scale="higher" aria-pressed="' + (numberScale === "higher") + '">Higher units</button>' +
      '<button type="button" class="segmented-btn' + (numberScale === "exact" ? " active" : "") + '" data-number-scale="exact" aria-pressed="' + (numberScale === "exact") + '">Exact digits</button>' +
      "</div>"
    : '<span class="settings-row-value">Unavailable</span>';

  function trayRow(label, desc, key) {
    const attrs = 'data-tray-item="' + esc(key) + '"';
    return settingsRow(label, desc, prefControl(attrs, trayVal(key), label));
  }

  html += settingsSection("Menu bar",
    settingsRow("Menu-bar refresh interval", "How often the menu-bar stats are refreshed.", intervalSelect) +
    settingsRow("Number scale", "Format large numbers with higher units (K/M) or exact digits.", scaleControl) +
    trayRow("CPU stats", "Show CPU usage in the menu bar.", "cpu") +
    trayRow("GPU stats", "Show GPU usage in the menu bar.", "gpu") +
    trayRow("Memory stats", "Show memory usage in the menu bar.", "memory") +
    trayRow("Serving stats", "Show gateway serving stats in the menu bar.", "serving") +
    settingsRow("Settings… shortcut", "Open this Settings screen from the desktop app",
      '<span class="settings-row-value"><code>⌘,</code></span>') +
    settingsRow("Menu-bar icon", "The menu-bar icon is always present while UMR is running.",
      '<span class="settings-row-value">Always shown</span>') +
    settingsRow("Closing the window", "Closing the main window hides it to the menu bar; use the menu-bar icon or ⌘, to reopen.",
      '<span class="settings-row-value">Hides to menu bar</span>')
  );

  html += settingsSection("Readability",
    settingsRow(
      "Enhanced readability",
      "Raise low-contrast secondary text to the primary text color throughout the app.",
      readabilityControl
    )
  );

  const prefPath = prefs && prefs.path ? String(prefs.path) : "";
  let prefRows = settingsRow("Preference file", "Desktop preference file managed by the app.",
    '<span class="settings-row-value">' + (prefPath ? "<code>" + esc(prefPath) + "</code>" : '<span class="settings-value-empty">—</span>') + "</span>");
  if (prefs && prefs.platform) {
    prefRows += settingsRow("Platform", "Desktop integration target",
      '<span class="settings-row-value">' + esc(prefs.platform) + "</span>");
  }
  html += settingsSection("Preference storage", prefRows);
  return html;
}

function settingsCopyRow(label, desc, url) {
  const safeUrl = esc(url);
  return settingsRow(label, desc,
    '<span class="settings-row-value settings-copy-url"><code>' + safeUrl + "</code></span>" +
    ' <button type="button" class="btn btn-sm settings-copy-btn" data-copy-url="' + safeUrl + '" aria-label="Copy ' + esc(label) + '">Copy</button>'
  );
}

function renderGatewayPane() {
  const g = settingsGatewayInfo();
  const running = !!(g && g.running);
  const url = g && g.url ? String(g.url) : "";
  let port = g && g.port !== undefined && g.port !== null ? Number(g.port) : null;
  if (running && (port === null || !Number.isFinite(port)) && url) {
    const m = url.match(/:(\d+)/);
    if (m) port = Number(m[1]);
  }
  const gwPort = running && port !== null && Number.isFinite(port) ? port : 8765;
  const openaiBase = "http://127.0.0.1:" + gwPort + "/v1";
  const modelsUrl = openaiBase + "/models";
  const usageUrl = openaiBase + "/usage";
  const localBase = location.origin + "/api/v1";
  const localStats = localBase + "/stats";
  const s = settingsState.settings;
  const dg = s && s.default_generation && typeof s.default_generation === "object" ? s.default_generation : {};
  const prefObj = settingsState.prefs && settingsState.prefs.preferences && typeof settingsState.prefs.preferences === "object"
    ? settingsState.prefs.preferences
    : null;
  const prefAvailable = !!prefObj && !settingsState.prefsUnavailable;
  const autoStart = !!(prefAvailable && prefObj.auto_start_gateway);
  const autoStartControl = prefAvailable
    ? switchControl('id="gateway-auto-start-toggle" data-desktop-pref="auto_start_gateway"', autoStart, false, "Start gateway automatically on launch")
    : '<span class="settings-row-value">Unavailable</span>';
  let html = "";

  if (!g && settingsState.gatewayError) {
    html += '<div class="notice notice-warn">Gateway status unavailable: ' + errHtml(settingsState.gatewayError) + "</div>";
  }
  if (!s && settingsState.settingsError) {
    html += '<div class="notice notice-err">Could not load settings: ' + errHtml(settingsState.settingsError) + "</div>";
  }

  const gatewayExternal = !!(g && g.managed === "external");
  html += settingsSection("Gateway status",
    settingsRow("Running status", "Loopback OpenAI-compatible inference gateway",
      running
        ? badge(gatewayExternal ? "Running (background service)" : "Running", "ok")
        : badge("Stopped", "muted")) +
    settingsRow("URL", "Loopback endpoint while the gateway is running",
      '<span class="settings-row-value">' + (running && url ? "<code>" + esc(url) + "</code>" : '<span class="settings-value-empty">Not running</span>') + "</span>") +
    settingsRow("Default port", "Gateway listens on loopback only",
      '<span class="settings-row-value"><code>' + esc(gwPort) + "</code></span>") +
    settingsRow(
      "Start gateway automatically on launch",
      "Launch the loopback inference gateway when the desktop app starts.",
      autoStartControl,
      { stack: false }
    )
  );

  if (settingsState.arcadedbError) {
    html += '<div class="notice notice-warn">ArcadeDB status unavailable: ' + errHtml(settingsState.arcadedbError) + "</div>";
  }
  const a = settingsState.arcadedb || null;
  const aState = a && a.state ? String(a.state) : "unknown";
  const aBadge = aState === "ok"
    ? badge("OK", "ok")
    : (aState === "disabled" ? badge("Disabled", "muted")
      : badge(aState.replace(/_/g, " "), "warn"));
  let arcadeRows =
    settingsRow("ArcadeDB status", "Optional Stage 1 experience-graph backend (HTTP loopback API)",
      aBadge + (aState === "disabled"
        ? ' <span class="settings-row-value">enable in <code>settings.arcadedb</code></span>'
        : "")) +
    settingsRow("Database", "Configured database name",
      '<span class="settings-row-value">' + (a && a.database ? "<code>" + esc(a.database) + "</code>" : '<span class="settings-value-empty">—</span>') + "</span>") +
    settingsRow("Base URL", "Loopback ArcadeDB HTTP endpoint",
      '<span class="settings-row-value">' + (a && a.base_url ? "<code>" + esc(a.base_url) + "</code>" : '<span class="settings-value-empty">—</span>') + "</span>");
  if (a && a.server_version) {
    arcadeRows += settingsRow("Server version", "Reported by ArcadeDB",
      '<span class="settings-row-value">' + esc(a.server_version) + "</span>");
  }
  if (a && a.schema_version !== undefined && a.schema_version !== null) {
    arcadeRows += settingsRow("Schema version", "Applied UMR memory schema version",
      '<span class="settings-row-value">' + esc(String(a.schema_version)) + "</span>");
  }
  if (a && a.counts && typeof a.counts === "object") {
    arcadeRows += settingsRow("Counts", "Trajectories / steps / sources",
      '<span class="settings-row-value">' + esc(String(a.counts.trajectories ?? 0)) + " / " +
      esc(String(a.counts.steps ?? 0)) + " / " + esc(String(a.counts.sources ?? 0)) + "</span>");
  }
  if (a && a.message) {
    arcadeRows += settingsRow("Message", "Status detail", '<span class="settings-row-value">' + esc(a.message) + "</span>");
  }
  arcadeRows += settingsRow("Management", "Configure connection, migrate, import, query",
    '<button id="open-arcadedb-btn" class="btn btn-sm">Manage ArcadeDB</button>');
  html += settingsSection("ArcadeDB memory backend", arcadeRows);

  html += settingsSection("Endpoint URLs",
    settingsCopyRow("OpenAI-compatible base", "Base URL for OpenAI-compatible clients (when gateway is running).", openaiBase) +
    settingsCopyRow("Models", "List models served by the gateway.", modelsUrl) +
    settingsCopyRow("Usage", "Gateway usage counters and per-model breakdown.", usageUrl) +
    settingsCopyRow("Local API base", "Loopback management API for this UMR instance.", localBase) +
    settingsCopyRow("Local API stats", "Server, registry, and gateway usage stats.", localStats)
  );

  function genInput(field, label, step, min, max, placeholder) {
    const raw = dg[field];
    const val = raw === null || raw === undefined ? "" : String(raw);
    return '<div class="field settings-gen-field">' +
      '<label for="gen-default-' + field + '">' + esc(label) + "</label>" +
      '<input id="gen-default-' + field + '" type="number" data-gen-default="' + field + '" step="' + step + '" min="' + min + '"' +
      (max !== null ? ' max="' + max + '"' : "") +
      ' value="' + esc(val) + '" placeholder="' + esc(placeholder) + '"' + (s ? "" : " disabled") + ">" +
      "</div>";
  }

  html += settingsSection("Generation defaults",
    '<div class="settings-row settings-row-stack">' +
    '<div class="settings-row-main"><div class="settings-row-label">Default sampling parameters</div>' +
    '<div class="settings-row-desc">Applied by the gateway when a request omits these values; client values win. Leave a field blank to clear it.</div></div>' +
    '<div class="settings-row-control settings-gen-grid">' +
    genInput("temperature", "Temperature", "0.01", "0", null, "unset") +
    genInput("top_p", "Top P", "0.01", "0", "1", "unset") +
    genInput("top_k", "Top K", "1", "1", null, "unset") +
    genInput("repetition_penalty", "Repetition penalty", "0.01", "0", null, "unset") +
    genInput("max_tokens", "Max tokens", "1", "1", null, "unset") +
    "</div>" +
    '<div class="settings-gen-actions">' +
    '<button type="button" id="gen-defaults-save" class="btn btn-primary btn-sm"' + (s ? "" : " disabled") + '>Save</button>' +
    '<button type="button" id="gen-defaults-reset" class="btn btn-sm"' + (s ? "" : " disabled") + '>Reset to defaults</button>' +
    '<span id="gen-defaults-status" class="row-status"></span>' +
    "</div>" +
    '<div id="gen-defaults-error" class="settings-validate-result"></div>' +
    "</div>"
  );

  const LOG_LEVELS = ["error", "warn", "info", "debug", "trace"];
  const logLevel = s && s.log_level ? String(s.log_level) : "info";
  const logLevelSelect = '<select id="log-level-select" class="settings-input" data-prev="' + esc(logLevel) + '" aria-label="Log level"' + (s ? "" : " disabled") + ">" +
    LOG_LEVELS.map(function (lvl) {
      return '<option value="' + lvl + '"' + (lvl === logLevel ? " selected" : "") + ">" + lvl + "</option>";
    }).join("") + "</select>";

  html += settingsSection("Logging & usage history",
    settingsRow("Log level", "Minimum severity recorded by the API and gateway logs.", logLevelSelect) +
    settingsRow("Save logs to disk", "Persist log output in addition to the in-memory log buffer.",
      switchControl('data-setting-toggle="save_logs_to_disk"', !!(s && s.save_logs_to_disk), !s, "Save logs to disk")) +
    settingsRow("Record usage history", "Persist gateway usage events so history survives restarts.",
      switchControl('data-setting-toggle="record_usage_history"', !s || !!s.record_usage_history, !s, "Record usage history"))
  );

  html += settingsSection("Actions",
    settingsRow("Gateway controls", "Start, stop, and inspect the gateway from its dedicated tab.",
      '<button id="open-gateway-btn" class="btn btn-sm">Open Gateway tab</button>')
  );

  html += settingsSection("Usage counters",
    settingsRow("Counter lifetime", "Usage counters reset when the gateway restarts.",
      '<span class="settings-row-value">Session-scoped</span>')
  );
  return html;
}

function renderDiscoveryPane() {
  const s = settingsState.settings;
  const disabled = !s;
  let html = "";
  if (!s && settingsState.settingsError) {
    html += '<div class="notice notice-err">Could not load settings: ' + errHtml(settingsState.settingsError) + "</div>";
  }

  function toggleRow(label, desc, field, value) {
    return settingsRow(
      label,
      desc,
      switchControl('data-setting-toggle="' + esc(field) + '"', !!value, disabled, label),
      { }
    );
  }

  html += settingsSection("Discovery & sync",
    toggleRow("Background discovery", "Periodically probe well-known local servers for available models.",
      "background_discovery", s && s.background_discovery) +
    toggleRow("Auto-sync", "Automatically sync agent configurations when registry settings change.",
      "auto_sync", s && s.auto_sync) +
    toggleRow("Backup before sync", "Create a backup of the agent config before writing changes during sync.",
      "backup_before_sync", s && s.backup_before_sync)
  );

  html += settingsSection("Background scheduler",
    settingsRow("Scheduler units", "Background work is driven by the installed user service units.",
      '<span class="settings-row-value"><code>installer/systemd</code> · <code>installer/launchd</code></span>')
  );
  return html;
}

function renderBackupsPane() {
  const registryPath = settingsRegistryPath();
  const registryDir = settingsPathDirname(registryPath) || "<registry_dir>";
  const prefs = settingsState.prefs || null;
  const configDir = (prefs && prefs.path && settingsPathDirname(String(prefs.path))) || "~/.config/umr";
  let html = "";

  html += settingsSection("Agent-config backups",
    settingsRow("Location", "Per-config backups are written next to the agent config directory.",
      '<span class="settings-row-value"><code>' + esc(configDir) + '/.umr-backups/&lt;stem&gt;-&lt;n&gt;/</code></span>') +
    settingsRow("Retention", "Retention is manual — prune old backups explicitly to keep only the newest N.",
      '<span class="settings-row-value"><code>umr sync prune &lt;agent&gt; &lt;config&gt; --keep N --yes</code></span>') +
    settingsRow("Permissions", "Backups are owner-only on Unix (restricted to the current user).",
      '<span class="settings-row-value">Owner-only</span>')
  );

  html += settingsSection("Registry snapshots",
    settingsRow("Location", "Registry snapshots are created before writes and deletions.",
      '<span class="settings-row-value"><code>' + esc(registryDir) + '/.umr-backups/registry-*/registry.json</code></span>') +
    settingsRow("Rollback", "Restore an agent configuration from a recorded backup.",
      '<span class="settings-row-value"><code>umr sync rollback</code></span>')
  );
  return html;
}

function renderAboutPane() {
  const stats = settingsState.stats || {};
  const server = stats.server || {};
  const s = settingsState.settings || {};
  const version = server.version || s.version || "—";
  const os = server.os || "—";
  let html = "";

  html += settingsSection("Application",
    settingsRow("UMR — Universal Model Registry", "Local-first model registry, inference gateway, and agent sync tooling.",
      '<span class="settings-row-value">' + badge("v" + version, "info") + "</span>") +
    settingsRow("Version", "Registry and API version",
      '<span class="settings-row-value"><code>' + esc(version) + "</code></span>") +
    settingsRow("License", "Open-source license",
      '<span class="settings-row-value">MIT</span>') +
    settingsRow("Operating system", "Host platform",
      '<span class="settings-row-value">' + esc(os) + "</span>") +
    settingsRow("Description", "Manage providers, models, deployments, profiles, and agents from one local registry served over loopback only.",
      '')
  );

  html += settingsSection("Documentation",
    settingsRow("Project docs", "Technical documents and process records",
      '<span class="settings-row-value"><code>Markdowns/</code></span>') +
    settingsRow("Audit reports", "Security and milestone audit reports",
      '<span class="settings-row-value"><code>Markdowns/audit/</code></span>')
  );

  html += settingsSection("Desktop shell",
    settingsRow("Built with Tauri 2", "Native macOS window, menu-bar integration, and loopback-only API access.",
      '<span class="settings-row-value">Tauri 2</span>')
  );
  return html;
}

function renderPaneForCategory(id) {
  switch (id) {
    case "desktop": return renderDesktopPane();
    case "gateway": return renderGatewayPane();
    case "discovery": return renderDiscoveryPane();
    case "backups": return renderBackupsPane();
    case "usage": return renderUsageSettingsPane();
    case "openrouter": return renderOpenRouterPane();
    case "remote": return renderRemoteAccessPane();
    case "about": return renderAboutPane();
    case "general":
    default:
      return renderGeneralPane();
  }
}

function settingsPaneHtml() {
  let html = "";
  if (settingsState.paneNotice) {
    const n = settingsState.paneNotice;
    html += '<div class="notice notice-' + esc(n.kind) + '">' + n.html + "</div>";
  }
  return html + renderPaneForCategory(settingsState.category);
}

function settingsNavHtml() {
  const header = settingsWindowMode
    ? '<div class="settings-nav-header" data-tauri-drag-region="deep">' +
      '<span class="settings-nav-title" data-tauri-drag-region>Settings</span></div>'
    : "";
  const search =
    '<div class="settings-search">' +
    '<input id="settings-search" type="search" class="settings-search-input" placeholder="Search Settings" ' +
    'aria-label="Search settings" autocomplete="off" spellcheck="false" value="' + esc(settingsState.search || "") + '">' +
    "</div>";
  return header + search + SETTINGS_CATEGORIES.map(function (c) {
    const active = c.id === settingsState.category;
    return (
      '<button type="button" class="settings-nav-item' + (active ? " active" : "") + '" data-settings-cat="' + esc(c.id) + '"' +
      ' aria-current="' + (active ? "page" : "false") + '" title="' + esc(c.label) + '">' +
      '<svg class="settings-nav-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">' +
      c.icon + "</svg>" +
      "<span>" + esc(c.label) + "</span></button>"
    );
  }).join("");
}

function setPaneNotice(kind, html) {
  settingsState.paneNotice = { kind: kind, html: html };
}

function settingsCategoryMatchText(id) {
  const c = SETTINGS_CATEGORIES.filter(function (x) { return x.id === id; })[0];
  const label = c ? c.label : id;
  const wrapper = document.createElement("div");
  wrapper.innerHTML = renderPaneForCategory(id);
  let text = label;
  wrapper.querySelectorAll(".settings-row").forEach(function (row) {
    text += " " + (row.textContent || "");
  });
  return text.toLowerCase();
}

function applySettingsSearch() {
  const nav = document.getElementById("settings-nav");
  const pane = document.getElementById("settings-pane");
  if (!nav || !pane) return;
  const raw = String(settingsState.search || "");
  const q = raw.trim().toLowerCase();
  const navButtons = Array.prototype.slice.call(nav.querySelectorAll("button[data-settings-cat]"));
  const hadEmptyState = !!pane.querySelector(".settings-search-empty");

  if (!q) {
    navButtons.forEach(function (b) { b.hidden = false; });
    if (hadEmptyState) {
      pane.innerHTML = settingsPaneHtml();
      wireSettingsPane(pane);
    }
    pane.querySelectorAll(".settings-row, .settings-section").forEach(function (el) { el.hidden = false; });
    return;
  }

  const matches = {};
  let firstMatch = null;
  SETTINGS_CATEGORIES.forEach(function (c) {
    const labelOk = c.label.toLowerCase().indexOf(q) !== -1;
    const textOk = settingsCategoryMatchText(c.id).indexOf(q) !== -1;
    const ok = labelOk || textOk;
    matches[c.id] = { ok: ok, labelOk: labelOk };
    if (ok && !firstMatch) firstMatch = c.id;
  });
  navButtons.forEach(function (b) {
    const m = matches[b.getAttribute("data-settings-cat")];
    b.hidden = !(m && m.ok);
  });

  if (!firstMatch) {
    pane.innerHTML = '<div class="settings-search-empty">' +
      '<div class="settings-search-empty-title">No settings match</div>' +
      '<div class="settings-search-empty-desc">No categories or settings rows match <strong>' + esc(raw) +
      '</strong>. Try a different search or clear the field.</div>' +
      "</div>";
    return;
  }

  if (!matches[settingsState.category] || !matches[settingsState.category].ok || hadEmptyState) {
    settingsState.category = firstMatch;
    navButtons.forEach(function (b) {
      const active = b.getAttribute("data-settings-cat") === firstMatch;
      b.classList.toggle("active", active);
      b.setAttribute("aria-current", active ? "page" : "false");
    });
    pane.innerHTML = settingsPaneHtml();
    wireSettingsPane(pane);
  }

  // A category matched by its own name shows all of its rows; otherwise only
  // the rows whose title/description/control text matches the query remain.
  if (matches[settingsState.category] && matches[settingsState.category].labelOk) {
    pane.querySelectorAll(".settings-row, .settings-section").forEach(function (el) { el.hidden = false; });
    return;
  }
  pane.querySelectorAll(".settings-section").forEach(function (sec) {
    const rows = Array.prototype.slice.call(sec.querySelectorAll(".settings-row"));
    if (!rows.length) {
      sec.hidden = (sec.textContent || "").toLowerCase().indexOf(q) === -1;
      return;
    }
    let anyVisible = false;
    rows.forEach(function (row) {
      const ok = (row.textContent || "").toLowerCase().indexOf(q) !== -1;
      row.hidden = !ok;
      if (ok) anyVisible = true;
    });
    sec.hidden = !anyVisible;
  });
}

function mountSettingsPane() {
  const nav = document.getElementById("settings-nav");
  if (nav) {
    nav.innerHTML = settingsNavHtml();
    const search = nav.querySelector("#settings-search");
    if (search) {
      search.addEventListener("input", function () {
        settingsState.search = search.value;
        applySettingsSearch();
      });
    }
    nav.querySelectorAll("button[data-settings-cat]").forEach(function (btn) {
      btn.addEventListener("click", function () {
        const id = btn.getAttribute("data-settings-cat");
        if (!id || id === settingsState.category) return;
        settingsState.category = id;
        settingsState.paneNotice = null;
        mountSettingsPane();
      });
    });
  }
  const pane = document.getElementById("settings-pane");
  if (!pane) return;
  pane.innerHTML = settingsPaneHtml();
  wireSettingsPane(pane);
  applySettingsSearch();
}

export { renderGeneralPane, renderDesktopPane, settingsCopyRow, renderGatewayPane, renderDiscoveryPane, renderBackupsPane, renderAboutPane, renderPaneForCategory, settingsPaneHtml, settingsNavHtml, setPaneNotice, settingsCategoryMatchText, applySettingsSearch, mountSettingsPane };
