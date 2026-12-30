const view = document.getElementById("view");
const tabs = document.getElementById("tabs");
const appState = { tab: "dashboard" };

// Separate native Settings window mode: the desktop shell opens the UI with
// `#settings-window`. Body gets `.settings-window` so CSS hides the main
// sidebar/topbar/footer and fills the window with the settings categories
// column + pane. Plain `#settings` keeps the normal main-window behaviour.
const settingsWindowMode = location.hash === "#settings-window";
if (settingsWindowMode && document.body) {
  document.body.classList.add("settings-window");
}

// -- API helper -----------------------------------------------------------
async function api(path, options) {
  const opts = Object.assign({}, options || {});
  opts.headers = Object.assign({}, opts.headers || {});
  // Optional remote-access token stored in this browser (Settings → Remote access).
  try {
    const token = window.localStorage.getItem("umr_api_token");
    if (token && !opts.headers.Authorization) {
      opts.headers.Authorization = "Bearer " + token;
    }
  } catch (_) {}
  if (opts.body !== undefined) {
    opts.method = opts.method || "POST";
    opts.headers["Content-Type"] = opts.headers["Content-Type"] || "application/json";
    opts.body = JSON.stringify(opts.body);
  }
  const res = await fetch(path, opts);
  let data = null;
  try {
    data = await res.json();
  } catch (_) {
    data = null;
  }
  if (!res.ok) {
    const info = data && data.error ? data.error : {};
    const err = new Error(info.message || "HTTP " + res.status);
    err.type = info.type || "error";
    err.status = res.status;
    throw err;
  }
  return data;
}

function esc(value) {
  return String(value === undefined || value === null ? "" : value).replace(
    /[&<>"']/g,
    function (c) {
      return { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c];
    }
  );
}

function setHtml(html) {
  view.innerHTML = html;
}

// -- In-page dialogs -------------------------------------------------------
// WKWebView (the Tauri desktop webview on macOS) does not implement the JS
// dialog panels behind window.confirm / alert / prompt, so those calls
// silently return false / undefined and confirm-gated buttons do nothing.
// These promise-based equivalents render through the existing modal styles.

function umrDialog(opts) {
  return new Promise(function (resolve) {
    closeModal();
    const backdrop = document.createElement("div");
    backdrop.className = "modal-backdrop";
    const modal = document.createElement("div");
    modal.className = "modal";
    modal.setAttribute("role", "dialog");
    modal.setAttribute("aria-modal", "true");

    const form = document.createElement("form");
    form.className = "modal-form";
    form.setAttribute("novalidate", "");
    let html =
      '<div class="modal-header"><h2>' + esc(opts.title || "Confirm") + "</h2></div>" +
      '<div class="modal-body"><p class="state" style="white-space: pre-wrap">' + esc(opts.message || "") + "</p>";
    if (opts.input) {
      html += '<div class="field"><input id="umr-dialog-input" type="text" value="' + esc(opts.defaultValue || "") + '"></div>';
    }
    html += "</div>" +
      '<div class="modal-footer">' +
      (opts.hideCancel ? "" : '<button type="button" class="btn modal-cancel">Cancel</button>') +
      '<button type="submit" class="btn ' + (opts.danger ? "btn-danger" : "btn-primary") + '">' +
      esc(opts.submitLabel || "OK") + "</button></div>";
    form.innerHTML = html;
    modal.appendChild(form);
    backdrop.appendChild(modal);
    document.body.appendChild(backdrop);

    let done = false;
    function finish(value) {
      if (done) return;
      done = true;
      document.removeEventListener("keydown", onKey, true);
      if (backdrop.parentNode) backdrop.parentNode.removeChild(backdrop);
      modalClose = null;
      resolve(value);
    }
    function cancelValue() {
      return opts.input ? null : false;
    }
    function onKey(event) {
      if (event.key === "Escape") {
        event.preventDefault();
        finish(cancelValue());
      }
    }
    modalClose = function () { finish(cancelValue()); };
    document.addEventListener("keydown", onKey, true);

    const cancelBtn = form.querySelector(".modal-cancel");
    if (cancelBtn) cancelBtn.addEventListener("click", function () { finish(cancelValue()); });
    backdrop.addEventListener("mousedown", function (event) {
      if (event.target === backdrop) finish(cancelValue());
    });
    form.addEventListener("submit", function (event) {
      event.preventDefault();
      const input = form.querySelector("#umr-dialog-input");
      finish(opts.input ? input.value : true);
    });
    const input = form.querySelector("#umr-dialog-input");
    if (input) {
      input.focus();
      input.select();
    } else {
      const submitBtn = form.querySelector('button[type="submit"]');
      if (submitBtn) submitBtn.focus();
    }
  });
}

function umrConfirm(message, opts) {
  opts = opts || {};
  return umrDialog({
    title: opts.title || "Confirm",
    message: message,
    submitLabel: opts.submitLabel || "Continue",
    danger: opts.danger === true,
    hideCancel: false,
  }).then(function (v) { return v === true; });
}

function umrAlert(message) {
  return umrDialog({
    title: "Notice",
    message: message,
    submitLabel: "OK",
    hideCancel: true,
  }).then(function () {});
}

function umrPrompt(message, defaultValue) {
  return umrDialog({
    title: "Input",
    message: message,
    input: true,
    defaultValue: defaultValue || "",
    submitLabel: "OK",
  });
}

function loading(label) {
  setHtml('<p class="state">Loading ' + esc(label || "") + '…</p>');
}

function showError(err) {
  setHtml(
    '<div class="notice notice-err"><strong>Error:</strong> ' +
      esc(err && err.message ? err.message : String(err)) +
      (err && err.type ? ' <span class="mono">(' + esc(err.type) + ")</span>" : "") +
      "</div>"
  );
}

let pendingNotice = null;

function setNotice(kind, html) {
  pendingNotice = { kind: kind, html: html };
}

function pageHeader(title, subtitle, actionsHtml) {
  let html = '<header class="page-header"><div class="page-header-main"><h1>' + esc(title) + "</h1>" +
    (subtitle ? '<p class="page-subtitle">' + esc(subtitle) + "</p>" : "") +
    "</div>" +
    (actionsHtml ? '<div class="page-actions">' + actionsHtml + "</div>" : "") +
    "</header>";
  if (pendingNotice) {
    const n = pendingNotice;
    pendingNotice = null;
    html += '<div class="notice notice-' + esc(n.kind) + '">' + n.html + "</div>";
  }
  return html;
}

function badge(text, kind) {
  return '<span class="pill pill-' + esc(kind) + '">' + esc(text) + "</span>";
}

function table(headers, rows) {
  if (!rows.length) return '<p class="empty">Nothing to show.</p>';
  let html = '<div class="table-scroll"><table><thead><tr>';
  headers.forEach(function (h) {
    html += "<th>" + esc(h) + "</th>";
  });
  html += "</tr></thead><tbody>";
  rows.forEach(function (row) {
    html += "<tr>";
    row.forEach(function (cell) {
      const isActions = /class="row-actions"/.test(cell);
      html += isActions ? '<td class="actions-cell">' + cell + "</td>" : "<td>" + cell + "</td>";
    });
    html += "</tr>";
  });
  html += "</tbody></table></div>";
  return html;
}

function list(items, cls) {
  if (!items || !items.length) return '<p class="empty">(none)</p>';
  return (
    '<ul class="' + (cls || "list") + '">' +
    items.map(function (i) { return "<li>" + esc(i) + "</li>"; }).join("") +
    "</ul>"
  );
}

// -- Toast, modal dialog and form helpers ---------------------------------
let toastTimer = null;

function toast(html, kind) {
  let el = document.getElementById("umr-toast");
  if (!el) {
    el = document.createElement("div");
    el.id = "umr-toast";
    el.setAttribute("role", "status");
    document.body.appendChild(el);
  }
  el.className = "toast toast-" + (kind || "ok");
  el.innerHTML = html;
  el.hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(function () { el.hidden = true; }, 5000);
}

function errHtml(err) {
  const msg = err && err.message ? err.message : String(err);
  return esc(msg) + (err && err.status ? ' <span class="mono">HTTP ' + esc(err.status) + "</span>" : "");
}

function field(name, label, inputHtml, opts) {
  opts = opts || {};
  return (
    '<div class="field' + (opts.wide ? " field-wide" : "") + '"' +
    (opts.wrapperId ? ' id="' + esc(opts.wrapperId) + '"' : "") + ">" +
    '<label for="f-' + esc(name) + '">' + esc(label) + "</label>" +
    inputHtml +
    (opts.help ? '<span class="field-help">' + esc(opts.help) + "</span>" : "") +
    "</div>"
  );
}

function textInput(name, value, opts) {
  opts = opts || {};
  const v = value === undefined || value === null ? "" : value;
  return (
    '<input id="f-' + esc(name) + '" name="' + esc(name) + '" type="' + esc(opts.type || "text") + '" value="' + esc(v) + '"' +
    (opts.placeholder ? ' placeholder="' + esc(opts.placeholder) + '"' : "") +
    (opts.disabled ? " disabled" : "") +
    (opts.step !== undefined ? ' step="' + esc(opts.step) + '"' : "") +
    (opts.min !== undefined ? ' min="' + esc(opts.min) + '"' : "") +
    (opts.max !== undefined ? ' max="' + esc(opts.max) + '"' : "") +
    (opts.autocomplete ? ' autocomplete="off"' : "") +
    ">"
  );
}

function selectInput(name, options, value, opts) {
  opts = opts || {};
  const current = value === undefined || value === null ? "" : String(value);
  let html = '<select id="f-' + esc(name) + '" name="' + esc(name) + '"' +
    (opts.disabled ? " disabled" : "") + ">";
  (options || []).forEach(function (o) {
    const val = typeof o === "string" ? o : o.value;
    const lab = typeof o === "string" ? o : o.label;
    html += '<option value="' + esc(val) + '"' +
      (String(val) === current ? " selected" : "") + ">" + esc(lab) + "</option>";
  });
  return html + "</select>";
}

function textareaInput(name, value, opts) {
  opts = opts || {};
  const v = value === undefined || value === null ? "" : value;
  return (
    '<textarea id="f-' + esc(name) + '" name="' + esc(name) + '" rows="' + esc(opts.rows || 3) + '"' +
    (opts.placeholder ? ' placeholder="' + esc(opts.placeholder) + '"' : "") +
    ">" + esc(v) + "</textarea>"
  );
}

function checkboxField(name, label, checked) {
  return (
    '<label class="check-field" for="f-' + esc(name) + '">' +
    '<input id="f-' + esc(name) + '" name="' + esc(name) + '" type="checkbox"' +
    (checked ? " checked" : "") + "> <span>" + esc(label) + "</span></label>"
  );
}

function readForm(form) {
  const values = {};
  Array.from(form.elements).forEach(function (el) {
    if (!el.name) return;
    if (el.type === "checkbox") values[el.name] = el.checked;
    else values[el.name] = String(el.value === undefined || el.value === null ? "" : el.value).trim();
  });
  return values;
}

function requireValue(value, label) {
  const s = String(value === undefined || value === null ? "" : value).trim();
  if (!s) throw new Error(label + " is required.");
  return s;
}

function parseList(raw) {
  return String(raw || "")
    .split(",")
    .map(function (s) { return s.trim(); })
    .filter(function (s) { return s.length > 0; });
}

function parseJsonInput(raw, label) {
  const text = String(raw || "").trim();
  if (!text) return null;
  try {
    return JSON.parse(text);
  } catch (e) {
    throw new Error("Invalid JSON in " + label + ": " + e.message);
  }
}

function parseOptionalNumber(raw, label) {
  const s = String(raw === undefined || raw === null ? "" : raw).trim();
  if (!s) return undefined;
  const n = Number(s);
  if (!isFinite(n)) throw new Error(label + " must be a number.");
  return n;
}

function parseOptionalInt(raw, label) {
  const s = String(raw === undefined || raw === null ? "" : raw).trim();
  if (!s) return undefined;
  const n = Number(s);
  if (!isIntegerNumber(n) || n < 0) throw new Error(label + " must be a non-negative integer.");
  return n;
}

function isIntegerNumber(n) {
  return isFinite(n) && Math.floor(n) === n;
}

let modalClose = null;

function closeModal() {
  if (modalClose) {
    const fn = modalClose;
    modalClose = null;
    fn();
  }
}

function openModal(opts) {
  closeModal();
  const backdrop = document.createElement("div");
  backdrop.className = "modal-backdrop";
  const modal = document.createElement("div");
  modal.className = "modal";
  modal.setAttribute("role", "dialog");
  modal.setAttribute("aria-modal", "true");

  const form = document.createElement("form");
  form.className = "modal-form";
  form.setAttribute("novalidate", "");
  form.innerHTML =
    '<div class="modal-header"><h2>' + esc(opts.title || "") + "</h2></div>" +
    '<div class="modal-body">' + (opts.html || "") + "</div>" +
    '<div class="notice notice-err modal-error" hidden></div>' +
    '<div class="modal-footer">' +
    '<button type="button" class="btn modal-cancel">Cancel</button>' +
    '<button type="submit" class="btn ' + (opts.danger ? "btn-danger" : "btn-primary") + '">' +
    esc(opts.submitLabel || "Save") + "</button></div>";
  modal.appendChild(form);
  backdrop.appendChild(modal);
  document.body.appendChild(backdrop);

  const errorEl = form.querySelector(".modal-error");
  const saveBtn = form.querySelector('button[type="submit"]');
  const cancelBtn = form.querySelector(".modal-cancel");
  const originalLabel = saveBtn.textContent;
  let busy = false;

  function cleanup() {
    document.removeEventListener("keydown", onKey, true);
    if (backdrop.parentNode) backdrop.parentNode.removeChild(backdrop);
  }
  function close() {
    cleanup();
    modalClose = null;
  }
  modalClose = close;

  function setError(err) {
    errorEl.innerHTML = errHtml(err);
    errorEl.hidden = false;
  }

  function onKey(event) {
    if (event.key === "Escape" && !busy) {
      event.preventDefault();
      close();
    }
  }
  document.addEventListener("keydown", onKey, true);

  cancelBtn.addEventListener("click", function () {
    if (!busy) close();
  });
  backdrop.addEventListener("mousedown", function (event) {
    if (event.target === backdrop && !busy) close();
  });

  form.addEventListener("submit", async function (event) {
    event.preventDefault();
    if (busy) return;
    errorEl.hidden = true;
    busy = true;
    saveBtn.disabled = true;
    cancelBtn.disabled = true;
    saveBtn.textContent = "Saving…";
    try {
      await opts.onSave(form, { setError: setError });
      close();
    } catch (err) {
      setError(err);
      busy = false;
      saveBtn.disabled = false;
      cancelBtn.disabled = false;
      saveBtn.textContent = originalLabel;
    }
  });

  const first = modal.querySelector("input:not([disabled]), select, textarea");
  if (first) {
    try { first.focus(); } catch (_) {}
  }
  return { form: form, close: close, setError: setError };
}

function findById(items, id) {
  for (let i = 0; i < (items || []).length; i++) {
    if (items[i] && items[i].id === id) return items[i];
  }
  return null;
}

const ALL_PROTOCOLS = [
  "openai-chat-completions",
  "openai-responses",
  "anthropic-messages",
  "gemini",
  "openai-compatible"
];
const AGENT_KINDS = ["opencode", "pi", "aider", "codex", "claude", "gemini"];
const AGENT_KIND_LABELS = {
  opencode: "OpenCode", pi: "Pi", aider: "Aider", codex: "Codex", claude: "Claude", gemini: "Gemini"
};
const CAP_FIELDS = [
  "streaming", "tools", "reasoning", "vision", "audio",
  "parallel_tools", "prompt_caching", "structured_output"
];
const CAP_LABELS = {
  streaming: "Streaming", tools: "Tools", reasoning: "Reasoning", vision: "Vision",
  audio: "Audio", parallel_tools: "Parallel tools", prompt_caching: "Prompt caching",
  structured_output: "Structured output"
};
const TRI_STATES = ["supported", "unsupported", "unknown"];
const PROVENANCE_VALUES = ["verified", "provider_reported", "imported", "user_configured"];

// Shared row-action cell: one consistent flex row (secondary actions first,
// then Edit, then Delete), same button size, right-aligned and never wrapping.
function rowActions(items) {
  return (
    '<div class="row-actions">' +
    (items || []).map(function (it) {
      const cls = "btn btn-sm" + (it.danger ? " btn-danger" : "");
      return '<button type="button" class="' + cls + '" ' + (it.attrs || "") +
        (it.disabled ? " disabled" : "") + ">" + esc(it.label) + "</button>";
    }).join("") +
    "</div>"
  );
}

const caches = { providers: [], models: [], deployments: [], profiles: [], registryAgents: [] };

// -- Number formatting helpers (K/M, no external libs) ---------------------
function fmtNum(value) {
  if (value === null || value === undefined || value === "") return "—";
  const n = Number(value);
  if (!isFinite(n)) return "—";
  const abs = Math.abs(n);
  if (abs >= 1000000) return (n / 1000000).toFixed(1).replace(/\.0$/, "") + "M";
  if (abs >= 1000) return (n / 1000).toFixed(1).replace(/\.0$/, "") + "K";
  return String(Math.round(n));
}

function fmtCost(value) {
  if (value === null || value === undefined) return "—";
  const n = Number(value);
  if (!isFinite(n)) return "—";
  if (n === 0) return "$0.00";
  if (Math.abs(n) < 0.01) return "$" + n.toFixed(4);
  return "$" + n.toFixed(2);
}

function fmtLatency(value) {
  if (value === null || value === undefined) return "—";
  const n = Number(value);
  if (!isFinite(n)) return "—";
  return n >= 100 ? String(Math.round(n)) : String(Math.round(n * 10) / 10);
}

function fmtBytes(value) {
  if (value === null || value === undefined) return "—";
  const n = Number(value);
  if (!isFinite(n)) return "—";
  if (n >= 1073741824) return (n / 1073741824).toFixed(1).replace(/\.0$/, "") + " GB";
  if (n >= 1048576) return (n / 1048576).toFixed(1).replace(/\.0$/, "") + " MB";
  if (n >= 1024) return (n / 1024).toFixed(1).replace(/\.0$/, "") + " KB";
  return String(Math.round(n)) + " B";
}

function fmtMemory(used, total) {
  if (used === null || used === undefined) return "—";
  const u = fmtBytes(used);
  if (total === null || total === undefined) return u;
  return u + " / " + fmtBytes(total);
}

function localDriftSummary(drift) {
  if (!drift) return "";
  if (drift.in_sync) return badge("in sync", "ok");
  const added = drift.added || [];
  const updated = drift.updated || [];
  const removed = drift.removed || [];
  const parts = [];
  if (added.length) parts.push("+" + added.length + " add");
  if (updated.length) parts.push("~" + updated.length + " update");
  if (removed.length) parts.push("-" + removed.length + " remove");
  return badge("drift", "warn") + (parts.length ? " " + esc(parts.join(" · ")) : "");
}

function localTelemetryLine(stats) {
  if (!stats) {
    return '<p class="local-meta">No <code>/v1/status</code> telemetry reported.</p>';
  }
  const loaded = stats.loaded_models && stats.loaded_models.length
    ? stats.loaded_models.join(", ")
    : "—";
  const parts = [
    "Models: " + esc(stats.model_count === null || stats.model_count === undefined ? "—" : stats.model_count),
    "Loaded: " + esc(loaded),
    "Busy tokens: " + esc(stats.busy_tokens === null || stats.busy_tokens === undefined ? "—" : stats.busy_tokens),
    "Memory: " + esc(fmtMemory(stats.memory_used, stats.memory_total)),
    "CPU: " + esc(stats.cpu || "—")
  ];
  if (stats.load_duration_ms !== null && stats.load_duration_ms !== undefined) {
    parts.push("Load: " + esc(fmtLatency(stats.load_duration_ms)) + " ms");
  }
  return '<p class="local-meta">' + parts.join(" · ") + "</p>";
}
export { AGENT_KINDS, AGENT_KIND_LABELS, ALL_PROTOCOLS, CAP_FIELDS, CAP_LABELS, PROVENANCE_VALUES, TRI_STATES, api, appState, badge, caches, checkboxField, closeModal, errHtml, esc, field, findById, fmtBytes, fmtCost, fmtLatency, fmtMemory, fmtNum, isIntegerNumber, list, loading, localDriftSummary, localTelemetryLine, modalClose, openModal, pageHeader, parseJsonInput, parseList, parseOptionalInt, parseOptionalNumber, pendingNotice, readForm, requireValue, rowActions, selectInput, setHtml, setNotice, settingsWindowMode, showError, table, tabs, textInput, textareaInput, toast, toastTimer, umrAlert, umrConfirm, umrDialog, umrPrompt, view };
