import { api, errHtml, esc, field, list, settingsWindowMode, toast, umrConfirm } from "./core.js";
import { showTab } from "./nav.js";
import { wireRemoteAccessPane } from "./remote-access.js";
import { pruneUsageData, saveUsageSettings } from "./usage-settings.js";
import { normalizeSettingsResponse, settingsState } from "./settings-core.js";
import { mountSettingsPane, setPaneNotice } from "./settings-panes.js";

function wireSettingsPane(pane) {
  wireRemoteAccessPane(pane);
  // Inline settings toggles (Discovery & Sync, Logging & usage history). The
  // toggle click itself is the confirmation; the API still receives the
  // required `confirm: true` field.
  pane.querySelectorAll('input[data-setting-toggle]').forEach(function (input) {
    input.addEventListener("change", function () {
      const field = input.getAttribute("data-setting-toggle");
      const next = !!input.checked;
      updateSettingField(input, field, next);
    });
  });

  const profileSelect = pane.querySelector("#default-profile-select");
  if (profileSelect) {
    profileSelect.addEventListener("change", function () {
      updateDefaultProfile(profileSelect);
    });
  }

  // Desktop preferences: boolean switches, interval select, scale segments,
  // and menu-bar item toggles.
  pane.querySelectorAll("input[data-desktop-pref]").forEach(function (input) {
    input.addEventListener("change", function () {
      updateDesktopPrefField(input.getAttribute("data-desktop-pref"), !!input.checked, input);
    });
  });
  pane.querySelectorAll("select[data-desktop-pref-select]").forEach(function (select) {
    select.addEventListener("change", function () {
      const field = select.getAttribute("data-desktop-pref-select");
      const value = field === "refresh_interval_secs" ? Number(select.value) : select.value;
      updateDesktopPrefField(field, value, select);
    });
  });
  pane.querySelectorAll("button[data-number-scale]").forEach(function (btn) {
    btn.addEventListener("click", function () {
      if (btn.classList.contains("active")) return;
      updateDesktopPrefField("number_scale", btn.getAttribute("data-number-scale"), btn);
    });
  });
  pane.querySelectorAll("input[data-tray-item]").forEach(function (input) {
    input.addEventListener("change", function () {
      const key = input.getAttribute("data-tray-item");
      const payload = {};
      payload[key] = !!input.checked;
      updateDesktopPrefField("tray_items", payload, input);
    });
  });

  // Endpoint copy buttons.
  pane.querySelectorAll("button[data-copy-url]").forEach(function (btn) {
    btn.addEventListener("click", function () {
      copyWithFeedback(btn);
    });
  });

  // Generation defaults.
  const genSave = pane.querySelector("#gen-defaults-save");
  if (genSave) {
    genSave.addEventListener("click", function () { saveGenerationDefaults(false); });
  }
  const genReset = pane.querySelector("#gen-defaults-reset");
  if (genReset) {
    genReset.addEventListener("click", function () { saveGenerationDefaults(true); });
  }
  pane.querySelectorAll("input[data-gen-default]").forEach(function (input) {
    input.addEventListener("keydown", function (event) {
      if (event.key === "Enter") {
        event.preventDefault();
        saveGenerationDefaults(false);
      }
    });
  });

  const logLevelSelect = pane.querySelector("#log-level-select");
  if (logLevelSelect) {
    logLevelSelect.addEventListener("change", function () {
      updateLogLevel(logLevelSelect);
    });
  }

  const gatewayBtn = pane.querySelector("#open-gateway-btn");
  if (gatewayBtn) {
    gatewayBtn.addEventListener("click", function () {
      showTab("gateway");
    });
  }
  const arcadeBtn = pane.querySelector("#open-arcadedb-btn");
  if (arcadeBtn) {
    arcadeBtn.addEventListener("click", function () {
      showTab("gateway");
    });
  }

  const openRouterUsageBtn = pane.querySelector("#openrouter-open-usage-btn");
  if (openRouterUsageBtn) {
    openRouterUsageBtn.addEventListener("click", function () {
      if (settingsWindowMode) return;
      showTab("usage");
    });
  }

  // Usage & Privacy settings: explicit Save persists the whole usage object;
  // toggles and number inputs only mark the form dirty.
  const usageSaveBtn = pane.querySelector("#usage-settings-save");
  if (usageSaveBtn) {
    usageSaveBtn.addEventListener("click", function () {
      saveUsageSettings();
    });
  }
  const usagePruneBtn = pane.querySelector("#usage-prune-btn");
  if (usagePruneBtn) {
    usagePruneBtn.addEventListener("click", function () {
      pruneUsageData();
    });
  }
  pane.querySelectorAll("input[data-usage-toggle], input[data-usage-number]").forEach(function (input) {
    const markDirty = function () {
      const status = document.getElementById("usage-settings-status");
      if (status) status.textContent = "Unsaved changes";
    };
    input.addEventListener("change", markDirty);
    input.addEventListener("input", markDirty);
  });
  pane.querySelectorAll("input[data-usage-number]").forEach(function (input) {
    input.addEventListener("keydown", function (event) {
      if (event.key === "Enter") {
        event.preventDefault();
        saveUsageSettings();
      }
    });
  });

  const validateBtn = pane.querySelector("#validate-btn");
  if (validateBtn) {
    validateBtn.addEventListener("click", function () {
      runValidateRegistry();
    });
  }
  const fileInput = pane.querySelector("#validate-file");
  if (fileInput) {
    fileInput.addEventListener("keydown", function (event) {
      if (event.key === "Enter") {
        event.preventDefault();
        runValidateRegistry();
      }
    });
  }
}

async function updateSettingField(input, field, next) {
  const row = input.closest(".settings-row");
  const status = row ? row.querySelector(".row-status") : null;
  input.disabled = true;
  if (status) status.textContent = "Saving…";
  try {
    const body = { confirm: true };
    body[field] = next;
    const res = await api("/api/v1/settings", { method: "PUT", body: body });
    const updated = normalizeSettingsResponse(res);
    const merged = Object.assign({}, settingsState.settings || {}, updated);
    if (typeof merged[field] !== "boolean") merged[field] = next;
    settingsState.settings = merged;
    if (settingsState.settingsError) settingsState.settingsError = null;
    input.checked = typeof merged[field] === "boolean" ? merged[field] : next;
    input.disabled = false;
    if (status) status.textContent = "";
    toast("Setting saved: <code>" + esc(field) + "</code> is now <strong>" + (merged[field] ? "on" : "off") + "</strong>.", "ok");
  } catch (err) {
    input.checked = !next;
    input.disabled = false;
    if (status) status.textContent = "";
    setPaneNotice("err", "Could not save <code>" + esc(field) + "</code>: " + errHtml(err));
    mountSettingsPane();
  }
}

async function updateDefaultProfile(select) {
  const prev = select.getAttribute("data-prev") || "";
  const next = select.value || "";
  const nextVal = next ? next : null;
  if (!await umrConfirm(nextVal ? 'Set default profile to "' + nextVal + '"?' : "Clear the default profile?")) {
    select.value = prev;
    return;
  }
  select.disabled = true;
  const status = document.getElementById("default-profile-status");
  if (status) status.textContent = "Saving…";
  try {
    const res = await api("/api/v1/settings", {
      method: "PUT",
      body: { confirm: true, default_profile: nextVal }
    });
    const updated = normalizeSettingsResponse(res);
    const merged = Object.assign({}, settingsState.settings || {}, updated);
    if (!("default_profile" in updated)) merged.default_profile = nextVal;
    settingsState.settings = merged;
    settingsState.settingsError = null;
    select.setAttribute("data-prev", next);
    select.disabled = false;
    if (status) status.textContent = "";
    toast(nextVal ? "Default profile set to <code>" + esc(nextVal) + "</code>." : "Default profile cleared.", "ok");
    mountSettingsPane();
  } catch (err) {
    select.value = prev;
    select.disabled = false;
    if (status) status.textContent = "";
    setPaneNotice("err", "Could not update default profile: " + errHtml(err));
    mountSettingsPane();
  }
}

async function copyTextToClipboard(text) {
  if (navigator.clipboard && navigator.clipboard.writeText) {
    try {
      await navigator.clipboard.writeText(text);
      return true;
    } catch (_) { /* fall through to execCommand */ }
  }
  try {
    const ta = document.createElement("textarea");
    ta.value = text;
    ta.setAttribute("readonly", "");
    ta.style.position = "fixed";
    ta.style.top = "-1000px";
    ta.style.opacity = "0";
    document.body.appendChild(ta);
    ta.select();
    ta.setSelectionRange(0, text.length);
    const ok = document.execCommand("copy");
    document.body.removeChild(ta);
    return ok;
  } catch (_) {
    return false;
  }
}

async function copyWithFeedback(btn) {
  if (btn.disabled) return;
  const text = btn.getAttribute("data-copy-url") || "";
  if (!text) return;
  if (!btn.getAttribute("data-label")) btn.setAttribute("data-label", btn.textContent || "Copy");
  const orig = btn.getAttribute("data-label") || "Copy";
  btn.disabled = true;
  const ok = await copyTextToClipboard(text);
  btn.textContent = ok ? "Copied" : "Copy failed";
  setTimeout(function () {
    if (btn.isConnected) {
      btn.textContent = orig;
      btn.disabled = false;
    }
  }, 1400);
}

async function saveGenerationDefaults(forceNull) {
  const pane = document.getElementById("settings-pane");
  if (!pane) return;
  const errEl = document.getElementById("gen-defaults-error");
  const status = document.getElementById("gen-defaults-status");
  const btn = document.getElementById("gen-defaults-save");
  const resetBtn = document.getElementById("gen-defaults-reset");
  const fields = ["temperature", "top_p", "top_k", "repetition_penalty", "max_tokens"];
  const payload = {};
  let allEmpty = true;
  if (!forceNull) {
    for (let i = 0; i < fields.length; i++) {
      const f = fields[i];
      const input = pane.querySelector('input[data-gen-default="' + f + '"]');
      const raw = input ? input.value.trim() : "";
      if (raw === "") {
        payload[f] = null;
        continue;
      }
      const num = Number(raw);
      if (!Number.isFinite(num)) {
        if (errEl) errEl.innerHTML = '<div class="notice notice-err"><code>' + esc(f) + "</code> must be a number.</div>";
        return;
      }
      payload[f] = num;
      allEmpty = false;
    }
  }
  const body = { confirm: true, default_generation: (forceNull || allEmpty) ? null : payload };
  if (errEl) errEl.innerHTML = "";
  if (status) status.textContent = "Saving…";
  if (btn) btn.disabled = true;
  if (resetBtn) resetBtn.disabled = true;
  try {
    const res = await api("/api/v1/settings", { method: "PUT", body: body });
    const updated = normalizeSettingsResponse(res);
    settingsState.settings = Object.assign({}, settingsState.settings || {}, updated);
    settingsState.settingsError = null;
    if (status) status.textContent = "";
    toast(forceNull || allEmpty ? "Generation defaults cleared." : "Generation defaults saved.", "ok");
    mountSettingsPane();
  } catch (err) {
    if (status) status.textContent = "";
    if (btn) btn.disabled = false;
    if (resetBtn) resetBtn.disabled = false;
    if (errEl) {
      errEl.innerHTML = '<div class="notice notice-err">Could not save generation defaults: ' +
        esc(err && err.message ? err.message : String(err)) +
        (err && err.status ? " (HTTP " + esc(err.status) + ")" : "") + "</div>";
    }
  }
}

async function updateLogLevel(select) {
  const prev = select.getAttribute("data-prev") || "info";
  const next = select.value;
  select.disabled = true;
  try {
    const res = await api("/api/v1/settings", {
      method: "PUT",
      body: { confirm: true, log_level: next }
    });
    const updated = normalizeSettingsResponse(res);
    settingsState.settings = Object.assign({}, settingsState.settings || {}, updated);
    if (!updated.log_level) settingsState.settings.log_level = next;
    settingsState.settingsError = null;
    select.setAttribute("data-prev", next);
    select.disabled = false;
    toast("Log level set to <code>" + esc(next) + "</code>.", "ok");
  } catch (err) {
    select.value = prev;
    select.disabled = false;
    setPaneNotice("err", "Could not update log level: " + errHtml(err) +
      (err && err.status ? " (HTTP " + esc(err.status) + ")" : ""));
    mountSettingsPane();
  }
}

function applyEnhancedReadability() {
  const p = settingsState.prefs && settingsState.prefs.preferences && typeof settingsState.prefs.preferences === "object"
    ? settingsState.prefs.preferences
    : null;
  const on = !!(p && p.enhanced_readability === true);
  document.documentElement.classList.toggle("enhanced-readability", on);
  if (document.body) document.body.classList.toggle("enhanced-readability", on);
}

function syncDesktopControls() {
  const pane = document.getElementById("settings-pane");
  const p = settingsState.prefs && settingsState.prefs.preferences && typeof settingsState.prefs.preferences === "object"
    ? settingsState.prefs.preferences
    : null;
  if (!pane || !p) return;
  pane.querySelectorAll("input[data-desktop-pref]").forEach(function (el) {
    const k = el.getAttribute("data-desktop-pref");
    if (typeof p[k] === "boolean") el.checked = p[k];
    el.disabled = false;
  });
  pane.querySelectorAll("select[data-desktop-pref-select]").forEach(function (el) {
    const k = el.getAttribute("data-desktop-pref-select");
    if (k === "refresh_interval_secs" && p.refresh_interval_secs !== undefined) {
      const val = String(p.refresh_interval_secs);
      const has = Array.prototype.some.call(el.options, function (o) { return o.value === val; });
      if (!has) {
        const opt = document.createElement("option");
        opt.value = val;
        opt.textContent = val + "s";
        el.appendChild(opt);
      }
      el.value = val;
    }
    el.disabled = false;
  });
  pane.querySelectorAll("button[data-number-scale]").forEach(function (btn) {
    const active = btn.getAttribute("data-number-scale") === p.number_scale;
    btn.classList.toggle("active", active);
    btn.setAttribute("aria-pressed", active ? "true" : "false");
    btn.disabled = false;
  });
  const tray = p.tray_items && typeof p.tray_items === "object" ? p.tray_items : null;
  pane.querySelectorAll("input[data-tray-item]").forEach(function (el) {
    const k = el.getAttribute("data-tray-item");
    if (tray && typeof tray[k] === "boolean") el.checked = tray[k];
    el.disabled = false;
  });
}

async function updateDesktopPrefField(field, value, sourceEl) {
  if (sourceEl) sourceEl.disabled = true;
  try {
    const body = { confirm: true };
    body[field] = value;
    const res = await api("/api/v1/desktop/preferences", { method: "PUT", body: body });
    const prefs = res && res.preferences && typeof res.preferences === "object" ? res.preferences : null;
    if (prefs) {
      settingsState.prefs = Object.assign({}, settingsState.prefs || {}, res, { preferences: prefs });
    } else if (settingsState.prefs) {
      const cur = Object.assign({}, settingsState.prefs.preferences || {});
      cur[field] = value;
      settingsState.prefs = Object.assign({}, settingsState.prefs, { preferences: cur });
    }
    settingsState.prefsError = null;
    settingsState.prefsUnavailable = false;
    settingsState.paneNotice = null;
    applyEnhancedReadability();
    syncDesktopControls();
    if (field === "enhanced_readability") {
      const on = prefs && prefs.enhanced_readability !== undefined ? !!prefs.enhanced_readability : !!value;
      toast("Enhanced readability is now <strong>" + (on ? "on" : "off") + "</strong>.", "ok");
    } else {
      toast("Desktop preference saved.", "ok");
    }
  } catch (err) {
    if (err && err.status === 404) settingsState.prefsUnavailable = true;
    applyEnhancedReadability();
    setPaneNotice("err",
      (err && err.status === 404
        ? "Desktop preferences are unavailable in this build."
        : "Could not update desktop preference: " + errHtml(err) +
          (err && err.status ? " (HTTP " + esc(err.status) + ")" : "")));
    mountSettingsPane();
  }
}

function validateResultHtml(res) {
  if (!res) return "";
  if (res.valid) {
    return '<div class="notice notice-ok">Valid: <code>' + esc(res.file || "registry") + "</code></div>";
  }
  return '<div class="notice notice-err">Invalid: <code>' + esc(res.file || "registry") + "</code>" +
    list(res.errors) + "</div>";
}

async function runValidateRegistry() {
  const fileInput = document.getElementById("validate-file");
  const file = fileInput ? fileInput.value.trim() : "";
  const el = document.getElementById("validate-result");
  const btn = document.getElementById("validate-btn");
  if (el) el.innerHTML = '<p class="state">Validating…</p>';
  if (btn) btn.disabled = true;
  try {
    const body = file ? { file: file } : {};
    const res = await api("/api/v1/settings/validate", { body: body });
    if (el) el.innerHTML = validateResultHtml(res);
  } catch (err) {
    if (el) el.innerHTML = '<div class="notice notice-err">' + errHtml(err) + "</div>";
  } finally {
    if (btn) btn.disabled = false;
  }
}

export { wireSettingsPane, updateSettingField, updateDefaultProfile, copyTextToClipboard, copyWithFeedback, saveGenerationDefaults, updateLogLevel, applyEnhancedReadability, syncDesktopControls, updateDesktopPrefField, validateResultHtml, runValidateRegistry };
