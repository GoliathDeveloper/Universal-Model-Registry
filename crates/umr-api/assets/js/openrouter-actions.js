import { api, badge, errHtml, esc, field, openModal, readForm, requireValue, selectInput, settingsWindowMode, textInput, toast, umrConfirm } from "./core.js";
import { settingsUsageObject } from "./usage-settings.js";
import { OPENROUTER_BASE, openRouterState, orConnectionInfo, orMutation, orReconcileUrl, orScopeCell, orUnavailable, orValidateSecretRef } from "./openrouter-core.js";
import { loadOpenRouter, refreshOrActivity, renderOpenRouterPanel } from "./openrouter-panels.js";
import { orParseMoneyInput } from "./openrouter-reconcile.js";
import { settingsRow, settingsSection, settingsState } from "./settings-core.js";
import { usageFmtAmount, usageFmtTimestamp } from "./usage-core.js";

function openOrConnectModal(mode) {
  const isRotate = mode === "rotate";
  const info = orConnectionInfo(openRouterState.connection || {});
  openModal({
    title: isRotate ? "Rotate OpenRouter credential" : "Connect OpenRouter",
    submitLabel: isRotate ? "Rotate…" : "Connect…",
    html: '<p class="usage-note">Enter a <strong>secret reference</strong> that UMR resolves through its secrets backend. The raw API key is never sent to, stored in, or displayed by the UI.</p>' +
      field("secret_ref", "Secret reference", textInput("secret_ref", "", { placeholder: "environment:OPENROUTER_API_KEY", autocomplete: true }), {
        help: "Examples: environment:OPENROUTER_API_KEY or keychain:umr/openrouter", wide: true
      }) +
      field("kind", "Key kind", selectInput("kind", [
        { value: "inference", label: "Inference key (runtime / generation lookup)" },
        { value: "management", label: "Management key (activity / analytics / keys)" }
      ], info.keyKind === "management" ? "management" : "inference")) +
      '<p class="usage-note">' + (isRotate
        ? "Current reference: <code>" + esc(info.ref ? String(info.ref) : "—") + "</code>. Rotation updates the stored reference and re-validates auth; it does not make destructive OpenRouter-side key changes."
        : "Management keys are used only for activity/analytics endpoints; inference keys are never used for management calls. A revoked connection blocks further calls until reconnected.") + "</p>",
    onSave: async function (form) {
      const values = readForm(form);
      const secretRef = orValidateSecretRef(values.secret_ref);
      const kind = values.kind === "management" ? "management" : "inference";
      if (!await umrConfirm((isRotate ? "Rotate" : "Connect") + " the OpenRouter connection to reference " + secretRef + "?\n\nOnly the reference string is sent; key material stays in UMR secrets.")) {
        return;
      }
      let res;
      try {
        if (isRotate) {
          res = await orMutation([
            { method: "POST", path: OPENROUTER_BASE + "/rotate" },
            { method: "PUT", path: OPENROUTER_BASE + "/connection" }
          ], { secret_ref: secretRef, kind: kind, rotate: true, confirm: true });
        } else {
          res = await orMutation([
            { method: "PUT", path: OPENROUTER_BASE + "/connection" },
            { method: "POST", path: OPENROUTER_BASE + "/connect" }
          ], { secret_ref: secretRef, kind: kind, confirm: true });
        }
      } catch (err) {
        if (orUnavailable(err)) {
          throw new Error("OpenRouter connection API is not available in this build yet (HTTP " + err.status + ").");
        }
        throw err;
      }
      toast(isRotate ? "OpenRouter credential rotated." : "OpenRouter connection saved.", "ok");
      await loadOpenRouter(true);
      return res;
    }
  });
}

async function orRevokeConnection() {
  const info = orConnectionInfo(openRouterState.connection || {});
  if (!await umrConfirm("Revoke the OpenRouter connection" + (info.ref ? " (" + String(info.ref) + ")" : "") + "?\n\nUMR will refuse further OpenRouter calls until the connection is reconnected. No OpenRouter-side key is deleted automatically.")) {
    return;
  }
  openRouterState.connectionError = null;
  try {
    await orMutation([
      { method: "DELETE", path: OPENROUTER_BASE + "/connection" },
      { method: "POST", path: OPENROUTER_BASE + "/revoke" }
    ], { confirm: true });
  } catch (err) {
    if (orUnavailable(err)) {
      const wrapped = new Error("OpenRouter connection API is not available in this build yet (HTTP " + err.status + ")");
      wrapped.status = err.status;
      openRouterState.connectionError = wrapped;
    } else {
      openRouterState.connectionError = err;
    }
    renderOpenRouterPanel();
    return;
  }
  toast("OpenRouter connection revoked.", "ok");
  await loadOpenRouter(true);
}

async function orImportActivity() {
  const fromEl = document.getElementById("or-import-from");
  const toEl = document.getElementById("or-import-to");
  const from = (fromEl ? fromEl.value : openRouterState.importFrom || "").trim();
  const to = (toEl ? toEl.value : openRouterState.importTo || "").trim();
  openRouterState.importFrom = from;
  openRouterState.importTo = to;
  if (from && to && from > to) {
    openRouterState.syncError = new Error("From date must be on or before To date.");
    renderOpenRouterPanel();
    return;
  }
  const rangeText = from || to ? " for " + (from || "?") + " → " + (to || "?") : " for the default incremental window";
  if (!await umrConfirm("Import OpenRouter activity aggregates" + rangeText + "?\n\nProvider aggregates only — no individual request rows are created. Dates outside the 30-day API window are reported explicitly (never an empty success).")) {
    return;
  }
  const id = ++openRouterState.syncRequestId;
  openRouterState.syncLoading = true;
  openRouterState.syncError = null;
  openRouterState.syncResult = null;
  renderOpenRouterPanel();
  try {
    const body = { confirm: true };
    if (from) body.from = from;
    if (to) body.to = to;
    const res = await api(OPENROUTER_BASE + "/activity/sync", { method: "POST", body: body });
    if (id !== openRouterState.syncRequestId) return;
    openRouterState.syncResult = res || {};
    openRouterState.syncLoading = false;
    await refreshOrActivity();
    toast("OpenRouter activity import completed.", "ok");
  } catch (err) {
    if (id !== openRouterState.syncRequestId) return;
    openRouterState.syncLoading = false;
    if (orUnavailable(err)) {
      const wrapped = new Error("OpenRouter activity import is not available in this build yet (HTTP " + err.status + ")");
      wrapped.status = err.status;
      openRouterState.syncError = wrapped;
    } else {
      openRouterState.syncError = err;
    }
    renderOpenRouterPanel();
  }
}

async function orLookupGeneration() {
  const input = document.getElementById("or-gen-id");
  const idVal = (input ? input.value : openRouterState.generationId || "").trim();
  openRouterState.generationId = idVal;
  if (!idVal) {
    openRouterState.generationError = new Error("Enter an OpenRouter generation id (e.g. gen-…).");
    openRouterState.generationData = null;
    renderOpenRouterPanel();
    return;
  }
  openRouterState.generationLoading = true;
  openRouterState.generationError = null;
  openRouterState.generationData = null;
  renderOpenRouterPanel();
  try {
    const res = await api(OPENROUTER_BASE + "/generation?id=" + encodeURIComponent(idVal));
    if (res && typeof res === "object" && res.generation && typeof res.generation === "object") {
      openRouterState.generationData = res.generation;
    } else {
      openRouterState.generationData = res || null;
    }
  } catch (err) {
    openRouterState.generationData = null;
    openRouterState.generationError = err;
  }
  openRouterState.generationLoading = false;
  renderOpenRouterPanel();
}

async function orRunReconciliation() {
  const fromEl = document.getElementById("or-reconcile-from");
  const toEl = document.getElementById("or-reconcile-to");
  const from = (fromEl ? fromEl.value : openRouterState.reconcileFrom || "").trim();
  const to = (toEl ? toEl.value : openRouterState.reconcileTo || "").trim();
  if (from && to && from > to) {
    openRouterState.reconcileError = new Error("From date must be on or before To date.");
    renderOpenRouterPanel();
    return;
  }
  openRouterState.reconcileFrom = from;
  openRouterState.reconcileTo = to;
  openRouterState.reconcileLoading = true;
  openRouterState.reconcileError = null;
  renderOpenRouterPanel();
  try {
    const res = await api(orReconcileUrl());
    openRouterState.reconcile = res || null;
    openRouterState.reconcileError = null;
  } catch (err) {
    openRouterState.reconcile = null;
    if (orUnavailable(err)) {
      const wrapped = new Error("OpenRouter reconciliation is not available in this build yet (HTTP " + err.status + ")");
      wrapped.status = err.status;
      openRouterState.reconcileError = wrapped;
    } else {
      openRouterState.reconcileError = err;
    }
  }
  openRouterState.reconcileLoading = false;
  renderOpenRouterPanel();
}

function openOrPurchaseModal() {
  const today = new Date().toISOString().slice(0, 10);
  openModal({
    title: "Add OpenRouter credit purchase",
    submitLabel: "Add purchase…",
    html: '<p class="usage-note">Manually record an OpenRouter credit purchase. OpenRouter provides no purchase-history or create-purchase API, so this is a local record only. Purchases are prepayments — they are not counted as inference spend.</p>' +
      field("purchased_at", "Purchase date", textInput("purchased_at", today, { type: "date" }), { help: "YYYY-MM-DD (UTC date of purchase)" }) +
      field("credit_amount", "Credit amount", textInput("credit_amount", "", { type: "number", step: "0.01", min: "0", placeholder: "e.g. 10.00" }), { help: "Major units in the selected currency — converted to nano-units (1 USD = 1e9) for the API." }) +
      field("platform_fee", "Platform fee (optional)", textInput("platform_fee", "", { type: "number", step: "0.01", min: "0", placeholder: "0.00" }), { help: "Optional fee paid on top of the credits; kept separate from inference spend." }) +
      field("currency", "Currency", textInput("currency", "USD", { placeholder: "USD" }), { help: "Explicit currency code, e.g. USD. Never mixed with other currencies." }) +
      field("source", "Record kind", selectInput("source", [
        { value: "manual", label: "Manual" },
        { value: "csv", label: "CSV import" },
        { value: "mpp", label: "MPP receipt" }
      ], "manual")) +
      field("external_id", "Reference / external id (optional)", textInput("external_id", "", { placeholder: "Optional receipt or reference" }), { wide: true }) +
      field("notes", "Note (optional)", textInput("notes", "", { placeholder: "Optional note" }), { wide: true }),
    onSave: async function (form) {
      const v = readForm(form);
      const dateStr = requireValue(v.purchased_at, "Purchase date");
      if (!/^\d{4}-\d{2}-\d{2}$/.test(dateStr)) throw new Error("Purchase date must be formatted YYYY-MM-DD.");
      const amount = orParseMoneyInput(v.credit_amount, "Credit amount", true);
      const fee = String(v.platform_fee || "").trim() === "" ? null : orParseMoneyInput(v.platform_fee, "Platform fee", false);
      const currency = String(v.currency || "USD").trim().toUpperCase();
      if (!/^[A-Z0-9]{2,8}$/.test(currency)) throw new Error("Currency must be a short code such as USD.");
      const creditNanos = Math.round(amount * 1e9);
      const feeNanos = fee === null ? null : Math.round(fee * 1e9);
      if (!await umrConfirm("Record a " + currency + " " + usageFmtAmount(amount) + " credit purchase" +
        (feeNanos !== null ? " with a " + usageFmtAmount(fee) + " platform fee" : "") +
        " dated " + dateStr + "?\n\nPurchases are prepayments and are not double-counted as inference spend.")) {
        return;
      }
      const body = {
        confirm: true,
        purchased_at: dateStr,
        credit_amount_nanos: creditNanos,
        currency: currency,
        source: v.source || "manual"
      };
      if (feeNanos !== null) {
        body.platform_fee_nanos = feeNanos;
        body.total_charged_nanos = creditNanos + feeNanos;
      }
      if (v.external_id) body.external_id = v.external_id;
      if (v.notes) body.notes = v.notes;
      try {
        await api(OPENROUTER_BASE + "/purchases", { method: "POST", body: body });
      } catch (err) {
        if (orUnavailable(err)) {
          throw new Error("OpenRouter purchases API is not available in this build yet (HTTP " + err.status + ").");
        }
        throw err;
      }
      toast("OpenRouter credit purchase recorded.", "ok");
      await loadOpenRouter(true);
    }
  });
}

function wireOpenRouterPanel() {
  const panel = document.getElementById("openrouter-panel");
  if (!panel) return;
  const refreshBtn = panel.querySelector("#or-refresh-btn");
  if (refreshBtn) refreshBtn.addEventListener("click", function () { loadOpenRouter(true); });
  panel.querySelectorAll("[data-or-action]").forEach(function (btn) {
    btn.addEventListener("click", function () {
      const action = btn.getAttribute("data-or-action");
      if (action === "connect") openOrConnectModal("connect");
      else if (action === "rotate") openOrConnectModal("rotate");
      else if (action === "revoke") orRevokeConnection();
      else if (action === "import-activity") orImportActivity();
      else if (action === "refresh-activity") refreshOrActivity();
      else if (action === "lookup-generation") orLookupGeneration();
      else if (action === "add-purchase") openOrPurchaseModal();
      else if (action === "reconcile") orRunReconciliation();
      else if (action === "refresh-all") loadOpenRouter(true);
    });
  });
  const importFrom = panel.querySelector("#or-import-from");
  if (importFrom) importFrom.addEventListener("change", function () { openRouterState.importFrom = importFrom.value || ""; });
  const importTo = panel.querySelector("#or-import-to");
  if (importTo) importTo.addEventListener("change", function () { openRouterState.importTo = importTo.value || ""; });
  const recFrom = panel.querySelector("#or-reconcile-from");
  if (recFrom) recFrom.addEventListener("change", function () { openRouterState.reconcileFrom = recFrom.value || ""; });
  const recTo = panel.querySelector("#or-reconcile-to");
  if (recTo) recTo.addEventListener("change", function () { openRouterState.reconcileTo = recTo.value || ""; });
  const genId = panel.querySelector("#or-gen-id");
  if (genId) {
    genId.addEventListener("input", function () { openRouterState.generationId = genId.value; });
    genId.addEventListener("keydown", function (event) {
      if (event.key === "Enter") {
        event.preventDefault();
        orLookupGeneration();
      }
    });
  }
}

// ---- Settings: OpenRouter pane --------------------------------------------

function renderOpenRouterPane() {
  let html = "";
  const err = settingsState.openrouterError;
  const missing = orUnavailable(err);
  if (err) {
    html += missing
      ? '<div class="notice notice-info">OpenRouter integration is not available in this build yet. UMR works without it — this section becomes active when the OpenRouter routes are enabled.</div>'
      : '<div class="notice notice-err">Could not load OpenRouter connection status: ' + errHtml(err) + "</div>";
  }
  const hasStatus = !!settingsState.openrouterStatus;
  const info = orConnectionInfo(settingsState.openrouterStatus || {});
  const statusCell = hasStatus ? badge(info.label, info.kind) : badge(missing ? "Unavailable" : "Not loaded", "muted");
  const refHtml = info.ref ? "<code>" + esc(String(info.ref)) + "</code>" : '<span class="settings-value-empty">Not configured</span>';
  html += settingsSection("OpenRouter integration",
    settingsRow("Optional integration", "OpenRouter is optional — UMR has no hard dependency on it and makes no OpenRouter network calls unless a connection is configured.",
      '<span class="settings-row-value">' + badge("Optional", "info") + "</span>") +
    settingsRow("Connection status", "Connection state reported by UMR (no keys, account ids, or raw auth headers).",
      '<span class="settings-row-value">' + statusCell + "</span>") +
    settingsRow("Credential reference", "Read-only secret reference stored with the connection. Raw API keys live in UMR secrets and are never sent to the frontend; edit the reference from the Usage tab OpenRouter panel (connect/rotate).",
      '<span class="settings-row-value">' + refHtml + "</span>") +
    settingsRow("Key kind", "Inference keys serve runtime/generation lookups; management keys serve activity/analytics. Separate refs support least privilege; never use a management key for inference.",
      '<span class="settings-row-value">' + (info.keyKind ? "<code>" + esc(String(info.keyKind)) + "</code>" : '<span class="settings-value-empty">—</span>') + "</span>") +
    settingsRow("Scopes", "Reported credential scopes/capabilities (management scope may be required for activity and analytics endpoints).",
      '<span class="settings-row-value">' + orScopeCell(info.scopes) + "</span>") +
    settingsRow("Last checked", "Last successful credential verification by UMR.",
      '<span class="settings-row-value">' + esc(usageFmtTimestamp(info.lastChecked)) + "</span>") +
    (info.lastError ? settingsRow("Last error", "Fixed safe error message from credential resolution (never a key or header).", '<span class="settings-row-value">' + esc(String(info.lastError)) + "</span>") : "") +
    settingsRow("Manage connection", "Connect, rotate, or revoke the credential reference from the Usage tab OpenRouter panel.",
      settingsWindowMode
        ? '<span class="settings-row-value"><span class="settings-inline-note">Open the main window’s Usage tab to manage the connection.</span></span>'
        : '<button type="button" id="openrouter-open-usage-btn" class="btn btn-sm">Open Usage → OpenRouter</button>')
  );
  const s = settingsState.settings || {};
  const u = settingsUsageObject() || {};
  let capture = null;
  if (u.capture_provider_cost_metadata !== undefined) capture = !!u.capture_provider_cost_metadata;
  else if (s.capture_provider_cost_metadata !== undefined) capture = !!s.capture_provider_cost_metadata;
  const recordOn = s.record_usage_history === undefined ? null : !!s.record_usage_history;
  html += settingsSection("OpenRouter cost capture & history",
    settingsRow("Provider cost metadata", "OpenRouter cost capture (<code>usage.cost</code>, <code>cost_details</code>, <code>is_byok</code>, cache-write/reasoning detail) honours <code>settings.usage.capture_provider_cost_metadata</code>.",
      '<span class="settings-row-value">' + (capture === null ? '<span class="settings-value-empty">—</span>' : badge(capture ? "On" : "Off", capture ? "ok" : "warn")) + "</span>") +
    settingsRow("Usage history recording", "Request-level OpenRouter events are recorded only while <code>record_usage_history</code> is enabled; the integration stays inert otherwise.",
      '<span class="settings-row-value">' + (recordOn === null ? '<span class="settings-value-empty">—</span>' : badge(recordOn ? "On" : "Off", recordOn ? "ok" : "warn")) + "</span>") +
    settingsRow("Historical activity window", "Activity import covers OpenRouter’s rolling 30 completed UTC days; older dates are reported as outside the API window, never fabricated.",
      '<span class="settings-row-value">30 completed UTC days</span>') +
    settingsRow("Scheduling", "Background activity sync is opt-in/on-demand only — never auto-enabled; manual import and reconciliation stay available from the Usage tab.",
      '<span class="settings-row-value">Manual / opt-in</span>')
  );
  html += settingsSection("OpenRouter data & privacy",
    settingsRow("Secrets", "API keys are resolved inside UMR secrets from a reference (<code>environment:OPENROUTER_API_KEY</code>, <code>keychain:umr/openrouter</code>). No key material, raw auth headers, account ids, or emails reach the UI, API responses, events, or logs.",
      '<span class="settings-row-value">Reference only</span>') +
    settingsRow("Content", "Prompt and completion content is never fetched or stored; UMR never calls the OpenRouter generation-content endpoint.",
      '<span class="settings-row-value">No content</span>') +
    settingsRow("Aggregates vs request events", "Imported historical activity rows are provider aggregates (<code>is_aggregate=1</code>) and are never converted into individual request events.",
      '<span class="settings-row-value">Aggregates labelled</span>') +
    settingsRow("Purchases & fees", "OpenRouter exposes no purchase-history or create-purchase API; credit purchases and fees are manual/CSV records kept separate from inference spend (no double count).",
      '<span class="settings-row-value">Manual records</span>')
  );
  return html;
}

export { openOrConnectModal, orRevokeConnection, orImportActivity, orLookupGeneration, orRunReconciliation, openOrPurchaseModal, wireOpenRouterPanel, renderOpenRouterPane };
