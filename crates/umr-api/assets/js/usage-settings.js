import { api, badge, errHtml, esc, fmtNum, toast, umrConfirm } from "./core.js";
import { normalizeSettingsResponse, settingsRow, settingsSection, settingsState, switchControl } from "./settings-core.js";
import { mountSettingsPane } from "./settings-panes.js";
import { usageIsMissing, usagePickNumber } from "./usage-core.js";


// ---- Settings: Usage & Privacy pane --------------------------------------

const USAGE_SETTING_KEYS = [
  "retention_days",
  "snapshot_retention_days",
  "keep_raw_metadata",
  "import_agent_sessions",
  "capture_provider_cost_metadata"
];

// Reads `settings.usage` (nested, preferred) with a fallback to flat
// `settings.usage_<key>` keys; returns null when neither shape is present.
function settingsUsageObject() {
  const s = settingsState.settings || {};
  const nested = s.usage && typeof s.usage === "object" && !Array.isArray(s.usage) ? s.usage : null;
  const flat = {};
  let hasFlat = false;
  USAGE_SETTING_KEYS.forEach(function (k) {
    if (s["usage_" + k] !== undefined) {
      flat[k] = s["usage_" + k];
      hasFlat = true;
    }
  });
  if (nested) return Object.assign({}, flat, nested);
  if (hasFlat) return flat;
  return null;
}

function renderUsageSettingsPane() {
  const s = settingsState.settings || null;
  const u = settingsUsageObject();
  const available = !!u;
  const recordOn = !s || !!s.record_usage_history;
  let html = "";

  if (!s && settingsState.settingsError) {
    html += '<div class="notice notice-err">Could not load settings: ' + errHtml(settingsState.settingsError) + "</div>";
  } else if (!available) {
    html += '<div class="notice notice-info">Usage settings unavailable in this build.</div>';
  }

  const masterNote = recordOn
    ? "Master recording switch for the usage ledger (also under Gateway → Logging &amp; usage history)."
    : "Usage history recording is currently off; new usage events are not recorded until it is enabled under Gateway → Logging &amp; usage history.";
  html += settingsSection("Usage history",
    settingsRow("Record usage history", masterNote,
      recordOn ? badge("On", "ok") : badge("Off", "warn")) +
    settingsRow("Retention window (days)", "Usage events older than this are pruned by the retention job.",
      '<input id="usage-retention-days" class="settings-input usage-number-input" type="number" min="1" step="1" data-usage-number="retention_days" aria-label="Usage event retention days" placeholder="e.g. 90" value="' +
      esc(u && u.retention_days !== undefined && u.retention_days !== null ? String(u.retention_days) : "") + '"' +
      (available ? "" : " disabled") + ">") +
    settingsRow("Snapshot retention (days)", "Allowance snapshots older than this are pruned by the retention job.",
      '<input id="usage-snapshot-retention-days" class="settings-input usage-number-input" type="number" min="1" step="1" data-usage-number="snapshot_retention_days" aria-label="Allowance snapshot retention days" placeholder="e.g. 365" value="' +
      esc(u && u.snapshot_retention_days !== undefined && u.snapshot_retention_days !== null ? String(u.snapshot_retention_days) : "") + '"' +
      (available ? "" : " disabled") + ">") +
    settingsRow("Keep raw metadata", "Store the allow-listed structural raw metadata alongside usage events (never prompts or secrets).",
      switchControl('id="usage-toggle-keep-raw-metadata" data-usage-toggle="keep_raw_metadata"', !!(u && u.keep_raw_metadata), !available, "Keep raw metadata")) +
    settingsRow("Import agent sessions", "Allow adapters to import historical coding-agent session logs into the usage ledger.",
      switchControl('id="usage-toggle-import-agent-sessions" data-usage-toggle="import_agent_sessions"', !!(u && u.import_agent_sessions), !available, "Import agent sessions")) +
    settingsRow("Capture provider cost metadata", "Capture provider-reported cost metadata from inference responses when available.",
      switchControl('id="usage-toggle-capture-provider-cost-metadata" data-usage-toggle="capture_provider_cost_metadata"', !!(u && u.capture_provider_cost_metadata), !available, "Capture provider cost metadata")) +
    '<div class="settings-row settings-row-stack">' +
    '<div class="settings-row-main"><div class="settings-row-label">Save usage &amp; retention settings</div>' +
    '<div class="settings-row-desc">Writes the <code>usage</code> object to registry settings (with <code>confirm: true</code>). Changes apply to subsequent retention/prune runs; invalid values are rejected inline.</div></div>' +
    '<div class="settings-row-control"><div class="usage-settings-actions">' +
    '<button type="button" id="usage-settings-save" class="btn btn-primary btn-sm"' + (available ? "" : " disabled") + '>Save</button>' +
    '<span id="usage-settings-status" class="row-status"></span>' +
    '<span class="usage-settings-note">Retention changes do not delete existing data until a prune runs.</span>' +
    '</div><div id="usage-settings-error" class="settings-validate-result"></div></div>' +
    "</div>"
  );

  html += settingsSection("Prune usage data",
    '<div class="settings-row settings-row-stack">' +
    '<div class="settings-row-main"><div class="settings-row-label">Prune usage events and allowance snapshots</div>' +
    '<div class="settings-row-desc">Permanently deletes usage events and allowance snapshots older than the configured retention windows. This cannot be undone. Requires explicit confirmation.</div></div>' +
    '<div class="settings-row-control"><div class="usage-settings-actions">' +
    '<button type="button" id="usage-prune-btn" class="btn btn-danger btn-sm">Prune usage data…</button>' +
    '</div><div id="usage-prune-result" class="settings-validate-result"></div></div>' +
    "</div>"
  );

  return html;
}

function showUsageSettingsError(errEl, msg) {
  if (!errEl) return;
  errEl.innerHTML = '<div class="notice notice-err">' + esc(msg) + "</div>";
}

async function saveUsageSettings() {
  const pane = document.getElementById("settings-pane");
  if (!pane) return;
  const errEl = document.getElementById("usage-settings-error");
  const status = document.getElementById("usage-settings-status");
  const btn = document.getElementById("usage-settings-save");
  if (errEl) errEl.innerHTML = "";

  function readPositiveInt(input, label) {
    const raw = input ? String(input.value).trim() : "";
    if (raw === "") return { error: label + " is required (positive integer number of days)." };
    const n = Number(raw);
    if (!isFinite(n) || !Number.isInteger(n) || n < 1) return { error: label + " must be a positive integer." };
    return { value: n };
  }

  const retentionInput = pane.querySelector("#usage-retention-days");
  const retention = readPositiveInt(retentionInput, "Retention window (days)");
  if (retention.error) {
    showUsageSettingsError(errEl, retention.error);
    if (retentionInput) retentionInput.focus();
    return;
  }
  const snapshotInput = pane.querySelector("#usage-snapshot-retention-days");
  const snapshot = readPositiveInt(snapshotInput, "Snapshot retention (days)");
  if (snapshot.error) {
    showUsageSettingsError(errEl, snapshot.error);
    if (snapshotInput) snapshotInput.focus();
    return;
  }

  function readToggle(key) {
    const el = pane.querySelector('input[data-usage-toggle="' + key + '"]');
    return !!(el && el.checked);
  }

  const payload = {
    retention_days: retention.value,
    snapshot_retention_days: snapshot.value,
    keep_raw_metadata: readToggle("keep_raw_metadata"),
    import_agent_sessions: readToggle("import_agent_sessions"),
    capture_provider_cost_metadata: readToggle("capture_provider_cost_metadata")
  };

  if (status) status.textContent = "Saving…";
  if (btn) btn.disabled = true;
  try {
    const res = await api("/api/v1/settings", {
      method: "PUT",
      body: { confirm: true, usage: payload }
    });
    const updated = normalizeSettingsResponse(res);
    settingsState.settings = Object.assign({}, settingsState.settings || {}, updated);
    const current = settingsState.settings.usage && typeof settingsState.settings.usage === "object" && !Array.isArray(settingsState.settings.usage)
      ? settingsState.settings.usage
      : {};
    settingsState.settings.usage = Object.assign({}, payload, current);
    settingsState.settingsError = null;
    if (status) status.textContent = "";
    toast("Usage &amp; retention settings saved.", "ok");
    mountSettingsPane();
  } catch (err) {
    if (status) status.textContent = "";
    if (btn) btn.disabled = false;
    if (errEl) {
      errEl.innerHTML = '<div class="notice notice-err">Could not save usage settings: ' + errHtml(err) +
        (err && err.status === 404 ? " Usage settings are unavailable in this build." : "") + "</div>";
    }
  }
}

async function pruneUsageData() {
  const out = document.getElementById("usage-prune-result");
  const btn = document.getElementById("usage-prune-btn");
  if (!await umrConfirm("Prune usage data older than the configured retention window?\n\nThis permanently deletes old usage events and allowance snapshots and cannot be undone.")) {
    return;
  }
  if (btn) btn.disabled = true;
  if (out) out.innerHTML = '<p class="state">Pruning usage data…</p>';
  try {
    const res = await api("/api/v1/usage/prune", { method: "POST", body: { confirm: true } });
    const events = usagePickNumber(res, ["events_pruned", "pruned_events", "events_deleted", "events", "deleted_events"]);
    const snaps = usagePickNumber(res, ["snapshots_pruned", "pruned_snapshots", "snapshots_deleted", "snapshots", "allowance_snapshots_pruned", "deleted_snapshots"]);
    const parts = [
      (events === null ? "—" : esc(fmtNum(events))) + " usage events",
      (snaps === null ? "—" : esc(fmtNum(snaps))) + " allowance snapshots"
    ];
    if (out) out.innerHTML = '<div class="notice notice-ok">Pruned ' + parts.join(" and ") + ".</div>";
    toast("Usage data pruned.", "ok");
  } catch (err) {
    const missing = usageIsMissing(err);
    if (out) {
      out.innerHTML = '<div class="notice notice-' + (missing ? "info" : "err") + '">' +
        (missing
          ? "Usage pruning is unavailable in this build (API not enabled yet)."
          : "Could not prune usage data: " + errHtml(err)) + "</div>";
    }
  } finally {
    if (btn) btn.disabled = false;
  }
}
export { USAGE_SETTING_KEYS, pruneUsageData, renderUsageSettingsPane, saveUsageSettings, settingsUsageObject, showUsageSettingsError };
